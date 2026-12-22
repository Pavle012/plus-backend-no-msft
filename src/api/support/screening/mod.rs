pub(in crate::api) mod classifier;
pub(in crate::api) mod filter;

use std::{
	collections::{HashMap, HashSet},
	sync::Arc,
	time::Duration
};

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportAuthorKind, SupportTicketStatus},
	support_attachments,
	support_contacts,
	support_messages,
	support_screenings,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Select,
	Set,
	Statement,
	TransactionTrait
};
use serde_json::{Value, json};
use tokio::{sync::Notify, time::timeout};
use uuid::Uuid;

use self::{
	classifier::{Unscreened, Verdict},
	filter::Hit
};
use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::{
				handoff::{self, Handoff, Outcome, hand_off},
				pacing
			},
			contacts,
			copy,
			events,
			messages,
			settings::AgentScreening,
			staff::views::open_json
		}
	},
	utils::{encryption::MessageCipher, hash::sha256_hex}
};

pub(in crate::api) const MESSAGE: &str = "message";
pub(in crate::api) const DISPLAY_NAME: &str = "display_name";
pub(in crate::api) const FILE_NAME: &str = "file_name";
pub(in crate::api) const DIGEST: &str = "digest";
pub(in crate::api) const LOG_SLICE: &str = "log_slice";
pub(in crate::api) const CLIENT_INFO: &str = "client_info";

const CLEAN: &str = "clean";
const FLAGGED: &str = "flagged";
pub(in crate::api) const REFUSED: &str = "refused";
pub(in crate::api) const CLEARED: &str = "cleared";
const PENDING: &str = "pending";

pub(in crate::api) const SCREEN_EVENT: &str = "screen";
pub(in crate::api) const CUTOFF_EVENT: &str = "agent_cutoff";
pub(in crate::api) const SCREENED: &str = "screened";

const WORKER_INTERVAL: Duration = Duration::from_secs(30);
const WORKER_BATCH: i64 = 50;
const LOCAL: i16 = 1;
const CLASSIFIER: i16 = 2;
const LOCAL_NAME: &str = "local";
const LOG_NAME: &str = "log";
const CLASSIFIER_NAME: &str = "classifier";

const DUE_SQL: &str =
	"SELECT t.id FROM support_tickets t WHERE t.status <> 'closed' AND (t.assignment = \
	 'agent' OR t.solve_check IS NOT NULL OR t.info_gathering_since IS NOT NULL) AND \
	 (EXISTS (SELECT 1 FROM support_messages m LEFT JOIN support_screenings s ON \
	 s.source = 'message' AND s.item_id = m.id::text WHERE m.ticket_id = t.id AND \
	 m.author_kind = 'contact' AND m.deleted_at IS NULL AND (s.id IS NULL OR (s.state = \
	 'pending' AND s.updated_at < now() - make_interval(secs => LEAST(600, 30 * \
	 s.attempts))))) OR EXISTS (SELECT 1 FROM support_screenings s WHERE s.state = \
	 'pending' AND s.updated_at < now() - make_interval(secs => LEAST(600, 30 * \
	 s.attempts)) AND ((s.source = 'display_name' AND s.item_id = t.contact_id::text) \
	 OR (s.source = 'file_name' AND s.item_id IN (SELECT a.id::text FROM \
	 support_attachments a JOIN support_messages m ON m.id = a.message_id WHERE \
	 m.ticket_id = t.id AND m.author_kind = 'contact' AND m.deleted_at IS NULL))))) \
	 LIMIT $1";

const UPSERT_SQL: &str =
	"INSERT INTO support_screenings (source, item_id, contact_id, ticket_id, text_hash, \
	 state, attempts, screened_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, \
	 now()) ON CONFLICT (source, item_id) DO UPDATE SET contact_id = \
	 EXCLUDED.contact_id, ticket_id = COALESCE(EXCLUDED.ticket_id, \
	 support_screenings.ticket_id), state = CASE WHEN support_screenings.state IN \
	 ('flagged', 'refused', 'cleared') AND support_screenings.text_hash = \
	 EXCLUDED.text_hash THEN support_screenings.state ELSE EXCLUDED.state END, attempts \
	 = CASE WHEN EXCLUDED.state = 'pending' THEN support_screenings.attempts + 1 ELSE 0 \
	 END, text_hash = EXCLUDED.text_hash, screened_at = EXCLUDED.screened_at, \
	 updated_at = now()";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api) struct Item {
	source: &'static str,
	key: String,
	field: &'static str,
	id: Value
}

impl Item {
	pub(in crate::api) fn message(id: i64) -> Self {
		Self {
			source: MESSAGE,
			key: id.to_string(),
			field: "message_id",
			id: json!(id)
		}
	}

	pub(in crate::api) fn display_name(contact_id: Uuid) -> Self {
		Self {
			source: DISPLAY_NAME,
			key: contact_id.to_string(),
			field: "contact_id",
			id: json!(contact_id)
		}
	}

	pub(in crate::api) fn file_name(attachment_id: Uuid) -> Self {
		Self {
			source: FILE_NAME,
			key: attachment_id.to_string(),
			field: "attachment_id",
			id: json!(attachment_id)
		}
	}

	pub(in crate::api) fn digest(attachment_id: Option<Uuid>, text: &str) -> Self {
		match attachment_id {
			Some(id) => Self {
				source: DIGEST,
				key: id.to_string(),
				field: "attachment_id",
				id: json!(id)
			},
			None => {
				let hash = sha256_hex(text.as_bytes());
				Self {
					source: DIGEST,
					key: format!("sha256:{hash}"),
					field: "digest_hash",
					id: json!(hash)
				}
			}
		}
	}

	pub(in crate::api) fn log_summary(attachment_id: Uuid) -> Self {
		Self {
			source: LOG_SLICE,
			key: format!("summary:{attachment_id}"),
			field: "attachment_id",
			id: json!(attachment_id)
		}
	}

	pub(in crate::api) fn log_slice(attachment_id: Uuid) -> Self {
		Self {
			source: LOG_SLICE,
			key: format!("slice:{attachment_id}"),
			field: "attachment_id",
			id: json!(attachment_id)
		}
	}

	pub(in crate::api) fn client_info(ticket_id: Uuid) -> Self {
		Self {
			source: CLIENT_INFO,
			key: ticket_id.to_string(),
			field: "ticket_id",
			id: json!(ticket_id)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum Mode {
	Full,
	Fields,
	LogFields,
	Log
}

#[derive(Debug, Clone)]
pub(in crate::api) struct Probe {
	item: Item,
	text: String,
	mode: Mode
}

impl Probe {
	pub(in crate::api) fn new(item: Item, text: impl Into<String>, mode: Mode) -> Self {
		Self {
			item,
			text: text.into(),
			mode
		}
	}

	fn local(&self, screening: &AgentScreening) -> Option<Hit> {
		let list = &screening.jailbreak_list;
		match self.mode {
			Mode::Full => filter::check(&self.text, list),
			Mode::Log => filter::check_log(&self.text, list),
			Mode::Fields | Mode::LogFields => serde_json::from_str::<Value>(&self.text)
				.ok()
				.and_then(|value| {
					filter::check_fields(&value, list, self.mode == Mode::LogFields)
				})
		}
	}
}

fn hash(text: &str) -> String { sha256_hex(text.as_bytes()) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum Seen {
	Clean,
	Withheld,
	Unscreened
}

pub(in crate::api) struct Known(HashMap<(String, String), support_screenings::Model>);

impl Known {
	pub(in crate::api) async fn load(
		db: &impl ConnectionTrait,
		items: &[&Item]
	) -> Result<Self, DbErr> {
		let mut by_source: HashMap<&str, Vec<String>> = HashMap::new();
		for item in items {
			by_source
				.entry(item.source)
				.or_default()
				.push(item.key.clone());
		}
		if by_source.is_empty() {
			return Ok(Self(HashMap::new()));
		}
		let mut any = Condition::any();
		for (source, keys) in by_source {
			any = any.add(
				Condition::all()
					.add(support_screenings::Column::Source.eq(source))
					.add(support_screenings::Column::ItemId.is_in(keys))
			);
		}
		let rows = SupportScreenings::find().filter(any).all(db).await?;
		Ok(Self(
			rows.into_iter()
				.map(|row| ((row.source.clone(), row.item_id.clone()), row))
				.collect()
		))
	}

	pub(in crate::api) fn seen(&self, item: &Item, text: &str) -> Seen {
		let Some(row) = self.0.get(&(item.source.to_owned(), item.key.clone())) else {
			return Seen::Unscreened;
		};
		if row.text_hash != hash(text) {
			return Seen::Unscreened;
		}
		match row.state.as_str() {
			FLAGGED | REFUSED => Seen::Withheld,
			CLEAN | CLEARED => Seen::Clean,
			_ => Seen::Unscreened
		}
	}
}

pub(in crate::api) async fn probes_for(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model
) -> SupportResult<Vec<Probe>> {
	let mut probes = vec![Probe::new(
		Item::display_name(contact.id),
		contact.display_name.clone(),
		Mode::Full
	)];
	let rows = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::DeletedAt.is_null())
		.all(db)
		.await?;
	let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
	for row in rows {
		let text = cipher.decrypt(&row.content)?;
		probes.push(Probe::new(Item::message(row.id), text, Mode::Full));
	}
	if !ids.is_empty() {
		for attachment in SupportAttachments::find()
			.filter(support_attachments::Column::MessageId.is_in(ids))
			.all(db)
			.await?
		{
			probes.push(Probe::new(
				Item::file_name(attachment.id),
				attachment.file_name,
				Mode::Full
			));
		}
	}
	if let Some(info) =
		open_json(cipher, ticket.client_info.clone())?.filter(|info| !info.is_null())
	{
		probes.push(Probe::new(
			Item::client_info(ticket.id),
			info.to_string(),
			Mode::Fields
		));
	}
	if let Some(summary) = open_json(cipher, ticket.log_summary.clone())?
		&& let Some(attachment_id) = summary_attachment(&summary)
	{
		probes.push(Probe::new(
			Item::log_summary(attachment_id),
			summary.to_string(),
			Mode::LogFields
		));
	}
	Ok(probes)
}

pub(in crate::api) fn summary_attachment(summary: &Value) -> Option<Uuid> {
	summary
		.get("attachment_id")
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok())
}

#[derive(Debug, Default)]
pub(in crate::api) struct Screened {
	pub(in crate::api) pending: usize,
	pub(in crate::api) flagged: usize,
	pub(in crate::api) handed: bool
}

struct Flag {
	item: Item,
	hash: String,
	layer: i16,
	layer_name: &'static str,
	reason: &'static str,
	refused: bool
}

fn layer_name(layer: i16, mode: Mode) -> &'static str {
	match (layer, mode) {
		(CLASSIFIER, _) => CLASSIFIER_NAME,
		(_, Mode::LogFields | Mode::Log) => LOG_NAME,
		_ => LOCAL_NAME
	}
}

pub(in crate::api) fn detail(reason: &str) -> &'static str {
	match reason {
		"jailbreak" => "Matches a known jailbreak phrase",
		"zero_width" => "Has hidden zero-width characters",
		"bidi" => "Has hidden characters that flip the text direction",
		"encoded" => "Looks like an encoded blob",
		"repeated" => "Has a huge block of repeated text",
		"oversized" => "Too long to screen",
		"usage_policy" => "Looks like it breaks the usage policy",
		"prompt_injection" => "Looks like an attempt to steer the agent",
		REFUSED => REFUSED,
		_ => "Held by screening"
	}
}

async fn upsert(
	db: &impl ConnectionTrait,
	item: &Item,
	contact_id: Uuid,
	ticket_id: Option<Uuid>,
	text_hash: &str,
	state: &str
) -> Result<(), DbErr> {
	let screened_at: Option<DateTime<FixedOffset>> =
		(state != PENDING).then(|| Utc::now().fixed_offset());
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		UPSERT_SQL,
		[
			item.source.into(),
			item.key.clone().into(),
			contact_id.into(),
			ticket_id.into(),
			text_hash.into(),
			state.into(),
			i32::from(state == PENDING).into(),
			screened_at.into()
		]
	))
	.await?;
	Ok(())
}

pub(in crate::api) async fn screen(
	state: &ApiState,
	ticket: &support_tickets::Model,
	probes: Vec<Probe>,
	classify: bool
) -> SupportResult<Screened> {
	let settings = state.settings.get();
	let screening = &settings.support_agent.screening;
	let db = &state.database;
	let items: Vec<&Item> = probes.iter().map(|probe| &probe.item).collect();
	let known = Known::load(db, &items).await?;
	let mut result = Screened::default();
	let mut flags = Vec::new();
	let mut paused = !classify;
	for probe in &probes {
		if known.seen(&probe.item, &probe.text) != Seen::Unscreened {
			continue;
		}
		let text_hash = hash(&probe.text);
		if let Some(found) = probe.local(screening) {
			flags.push(Flag {
				item: probe.item.clone(),
				hash: text_hash,
				layer: LOCAL,
				layer_name: layer_name(LOCAL, probe.mode),
				reason: found.reason,
				refused: false
			});
			continue;
		}
		if probe.mode != Mode::Full || probe.text.trim().is_empty() {
			upsert(
				db,
				&probe.item,
				ticket.contact_id,
				Some(ticket.id),
				&text_hash,
				CLEAN
			)
			.await?;
			continue;
		}
		let verdict = if paused {
			Err(Unscreened::Paused)
		} else {
			classifier::classify(state, probe.item.source, &probe.text).await
		};
		match verdict {
			Ok(Verdict::Clean) => {
				upsert(
					db,
					&probe.item,
					ticket.contact_id,
					Some(ticket.id),
					&text_hash,
					CLEAN
				)
				.await?;
			}
			Ok(Verdict::Flag(reason)) => flags.push(Flag {
				item: probe.item.clone(),
				hash: text_hash,
				layer: CLASSIFIER,
				layer_name: CLASSIFIER_NAME,
				reason,
				refused: false
			}),
			Ok(Verdict::Refused) => flags.push(Flag {
				item: probe.item.clone(),
				hash: text_hash,
				layer: CLASSIFIER,
				layer_name: CLASSIFIER_NAME,
				reason: REFUSED,
				refused: true
			}),
			Err(why) => {
				if why != Unscreened::Failed {
					paused = true;
				}
				upsert(
					db,
					&probe.item,
					ticket.contact_id,
					Some(ticket.id),
					&text_hash,
					PENDING
				)
				.await?;
				result.pending += 1;
			}
		}
	}
	if !flags.is_empty() {
		result.flagged = flags.len();
		result.handed = record_flags(state, ticket.id, flags).await?;
	}
	Ok(result)
}

async fn hide_flagged_subject(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	flags: &[Flag]
) -> SupportResult<support_tickets::Model> {
	let Some(first) = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.order_by_asc(support_messages::Column::Id)
		.one(db)
		.await?
	else {
		return Ok(ticket);
	};
	let flagged = flags.iter().any(|flag| {
		flag.item.source == MESSAGE && flag.item.key == first.id.to_string()
	});
	if !flagged
		|| ticket.subject == copy::NEW_TICKET_SUBJECT
		|| ticket.subject != messages::subject_from(&cipher.decrypt(&first.content)?)
	{
		return Ok(ticket);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.subject = Set(copy::NEW_TICKET_SUBJECT.to_owned());
	active.updated_at = Set(Utc::now().fixed_offset());
	Ok(active.update(db).await?)
}

async fn lock_ticket(
	db: &impl ConnectionTrait,
	id: Uuid
) -> SupportResult<Option<support_tickets::Model>> {
	Ok(SupportTickets::find_by_id(id)
		.lock_exclusive()
		.one(db)
		.await?)
}

fn counted_flags(contact_id: Uuid, window_days: u32) -> Select<SupportScreenings> {
	let since = (Utc::now() - TimeDelta::days(i64::from(window_days))).fixed_offset();
	SupportScreenings::find()
		.filter(support_screenings::Column::ContactId.eq(contact_id))
		.filter(support_screenings::Column::FlaggedAt.gt(since))
		.filter(support_screenings::Column::ClearedAt.is_null())
		.filter(
			Condition::any()
				.add(support_screenings::Column::Reason.is_null())
				.add(support_screenings::Column::Reason.ne(REFUSED))
		)
}

pub(in crate::api) async fn flag_count(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	window_days: u32
) -> Result<u64, DbErr> {
	counted_flags(contact_id, window_days).count(db).await
}

async fn flagged_times(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	window_days: u32
) -> Result<Vec<DateTime<FixedOffset>>, DbErr> {
	Ok(counted_flags(contact_id, window_days)
		.order_by_asc(support_screenings::Column::FlaggedAt)
		.all(db)
		.await?
		.into_iter()
		.filter_map(|row| row.flagged_at)
		.collect())
}

fn cut_off(contact: &support_contacts::Model, now: DateTime<Utc>) -> bool {
	contact
		.agent_cutoff_until
		.is_some_and(|until| until > now.fixed_offset())
}

async fn record_flags(
	state: &ApiState,
	ticket_id: Uuid,
	flags: Vec<Flag>
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let screening = &settings.support_agent.screening;
	let now = Utc::now();
	let txn = state.database.begin().await?;
	let Some(peek) = SupportTickets::find_by_id(ticket_id).one(&txn).await? else {
		return Ok(false);
	};
	let contact = contacts::lock(&txn, peek.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(false);
	};
	let ticket = hide_flagged_subject(&txn, cipher, ticket, &flags).await?;
	let mut first = None;
	for flag in &flags {
		let row = SupportScreenings::find()
			.filter(support_screenings::Column::Source.eq(flag.item.source))
			.filter(support_screenings::Column::ItemId.eq(flag.item.key.clone()))
			.lock_exclusive()
			.one(&txn)
			.await?;
		let before = row
			.as_ref()
			.filter(|row| row.cleared_at.is_none())
			.and_then(|row| row.flagged_at);
		let event_id = match (&row, before) {
			(Some(row), Some(_)) => row.event_id,
			_ => {
				let mut data = json!({
					"action": FLAGGED,
					"layer": flag.layer,
					"layer_name": flag.layer_name,
					"reason": flag.reason,
					"detail": detail(flag.reason),
					"source": flag.item.source,
				});
				data[flag.item.field] = flag.item.id.clone();
				Some(events::write(&txn, ticket.id, None, SCREEN_EVENT, data).await?)
			}
		};
		let at = now.fixed_offset();
		let state = if flag.refused { REFUSED } else { FLAGGED };
		match row {
			Some(row) => {
				let mut active: support_screenings::ActiveModel = row.into();
				active.text_hash = Set(flag.hash.clone());
				active.state = Set(state.to_owned());
				active.layer = Set(Some(flag.layer));
				active.reason = Set(Some(flag.reason.to_owned()));
				active.event_id = Set(event_id);
				active.flagged_at = Set(Some(before.unwrap_or(at)));
				active.cleared_at = Set(None);
				active.cleared_by = Set(None);
				active.screened_at = Set(Some(at));
				active.attempts = Set(0);
				active.updated_at = Set(at);
				active.update(&txn).await?;
			}
			None => {
				support_screenings::ActiveModel {
					source: Set(flag.item.source.to_owned()),
					item_id: Set(flag.item.key.clone()),
					contact_id: Set(contact.id),
					ticket_id: Set(Some(ticket.id)),
					text_hash: Set(flag.hash.clone()),
					state: Set(state.to_owned()),
					layer: Set(Some(flag.layer)),
					reason: Set(Some(flag.reason.to_owned())),
					event_id: Set(event_id),
					flagged_at: Set(Some(at)),
					cleared_at: Set(None),
					cleared_by: Set(None),
					attempts: Set(0),
					screened_at: Set(Some(at)),
					created_at: Set(at),
					updated_at: Set(at),
					..Default::default()
				}
				.insert(&txn)
				.await?;
			}
		}
		first.get_or_insert(flag);
	}
	let count = flag_count(&txn, contact.id, screening.cutoff_window_days).await?;
	let starts_cutoff =
		count >= u64::from(screening.cutoff_flags) && !cut_off(&contact, now);
	if starts_cutoff {
		let until =
			(now + TimeDelta::days(i64::from(screening.cutoff_days))).fixed_offset();
		let mut active: support_contacts::ActiveModel = contact.clone().into();
		active.agent_cutoff_until = Set(Some(until));
		active.update(&txn).await?;
		let flagged_at =
			flagged_times(&txn, contact.id, screening.cutoff_window_days).await?;
		events::write(
			&txn,
			ticket.id,
			None,
			CUTOFF_EVENT,
			json!({ "action": "started", "until": until, "flags": count, "flagged_at": flagged_at })
		)
		.await?;
	}
	let mut outcomes = Vec::new();
	if let Some(flag) = first {
		outcomes.push(
			hand_off(&txn, cipher, ticket.clone(), Handoff {
				reason: SCREENED,
				note: None,
				run_id: None,
				turn_id: None,
				extra: json!({
					"by": "backend",
					"layer": flag.layer,
					"layer_name": flag.layer_name,
					"screen_reason": flag.reason,
					"detail": detail(flag.reason),
					"source": flag.item.source,
				})
			})
			.await?
		);
	}
	if starts_cutoff {
		let others = SupportTickets::find()
			.filter(support_tickets::Column::ContactId.eq(contact.id))
			.filter(support_tickets::Column::Id.ne(ticket.id))
			.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
			.filter(
				Condition::any()
					.add(support_tickets::Column::Assignment.eq(SupportAssignment::Agent))
					.add(support_tickets::Column::InfoGatheringSince.is_not_null())
			)
			.lock_exclusive()
			.all(&txn)
			.await?;
		for other in others {
			outcomes.push(
				hand_off(&txn, cipher, other, Handoff {
					reason: SCREENED,
					note: None,
					run_id: None,
					turn_id: None,
					extra: json!({ "by": "backend", "cutoff": true })
				})
				.await?
			);
		}
	}
	txn.commit().await?;
	let mut handed = false;
	for outcome in &outcomes {
		if outcome.ticket().id == ticket_id && !matches!(outcome, Outcome::Skipped(_)) {
			handed = true;
		}
		handoff::after(state, outcome).await;
	}
	if outcomes.is_empty() || !handed {
		state.support_runtime.staff_events().ticket_updated(&ticket);
	}
	Ok(handed)
}

pub(in crate::api) async fn catch_up(
	state: &ApiState,
	ticket_id: Uuid
) -> SupportResult<Screened> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let Some(ticket) = SupportTickets::find_by_id(ticket_id).one(db).await? else {
		return Err(SupportError::NotFound);
	};
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let probes = probes_for(db, cipher, &ticket, &contact).await?;
	screen(state, &ticket, probes, true).await
}

#[derive(Debug, FromQueryResult)]
struct Due {
	id: Uuid
}

async fn sweep(state: &ApiState) -> SupportResult<()> {
	let due = Due::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		DUE_SQL,
		[WORKER_BATCH.into()]
	))
	.all(&state.database)
	.await?;
	let mut seen = HashSet::new();
	for row in due {
		if !seen.insert(row.id) {
			continue;
		}
		if let Err(error) = catch_up(state, row.id).await {
			tracing::warn!(%error, ticket_id = %row.id, "couldn't screen a support ticket");
		}
		if pacing::step() >= 3 || pacing::exhausted() {
			break;
		}
	}
	Ok(())
}

pub(in crate::api) fn spawn_screening_worker(state: ApiState, wake: Arc<Notify>) {
	tokio::spawn(async move {
		loop {
			let _ = timeout(WORKER_INTERVAL, wake.notified()).await;
			if state.support_runtime.cipher().is_err() {
				continue;
			}
			if let Err(error) = sweep(&state).await {
				tracing::warn!(%error, "the support screening sweep failed");
			}
		}
	});
}
