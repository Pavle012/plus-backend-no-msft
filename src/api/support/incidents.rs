use aide::axum::{ApiRouter, routing::get_with};
use axum::{
	Json,
	extract::{Query, State}
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportChannel,
		SupportChoiceOutcome,
		SupportIncidentStatus,
		SupportTicketStatus
	},
	support_alerts,
	support_contacts,
	support_events,
	support_incidents,
	support_messages,
	support_needs_you,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportResult,
			agent::tracked,
			alerts::{self, INCIDENT_FIX_UNREACHED},
			contacts,
			copy,
			deliveries::{self, PRIMARY, SECONDARY},
			discord::{self, Say},
			events,
			messages::{self, NewMessage},
			ownership,
			player::{SupportPlayer, announce_messages, announce_ticket},
			releases::{self, fix_sent_filter, lock_ticket},
			rules::{self, Facts, Mods, RuleMatch},
			snooze,
			solve_check,
			staff::views::open_json,
			tickets::{self, Release},
			tracker::{attach_later, touch_incident_issues}
		}
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) const EVENT_KIND: &str = "incident";
pub(in crate::api) const JOIN: &str = "join";
pub(in crate::api) const DETACH: &str = "detach";
pub(in crate::api) const INCIDENT_FIX: &str = "incident_fix";
const CHOSEN: &str = "chosen";
const NOT_THIS: &str = "not_this_incident";
const BANNER: &str = "banner";
const MINE_PREFIX: &str = "mine";
const NOT_MINE_PREFIX: &str = "notmine";

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(in crate::api) struct IncidentChoice {
	pub(in crate::api) incident_id: Uuid,
	pub(in crate::api) mine: bool
}

pub(in crate::api) async fn record_choice(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	choice: &IncidentChoice
) -> Result<(), DbErr> {
	events::write(
		db,
		ticket_id,
		None,
		EVENT_KIND,
		json!({
			"action": if choice.mine { CHOSEN } else { NOT_THIS },
			"incident_id": choice.incident_id,
		})
	)
	.await?;
	Ok(())
}

pub(in crate::api) fn mine_id(ticket_id: Uuid, incident_id: Uuid) -> String {
	format!(
		"{MINE_PREFIX}:{}:{}",
		ticket_id.simple(),
		incident_id.simple()
	)
}

pub(in crate::api) fn not_mine_id(ticket_id: Uuid, incident_id: Uuid) -> String {
	format!(
		"{NOT_MINE_PREFIX}:{}:{}",
		ticket_id.simple(),
		incident_id.simple()
	)
}

pub(in crate::api) fn parse_button(
	kind: &str,
	first: &str,
	rest: Option<&str>
) -> Option<(Uuid, Uuid, bool)> {
	let mine = match kind {
		MINE_PREFIX => true,
		NOT_MINE_PREFIX => false,
		_ => return None
	};
	Some((
		Uuid::parse_str(first).ok()?,
		Uuid::parse_str(rest?).ok()?,
		mine
	))
}

fn banner_components(ticket_id: Uuid, incident_id: Uuid) -> Value {
	deliveries::rows(vec![
		deliveries::button(
			PRIMARY,
			copy::INCIDENT_MINE,
			&mine_id(ticket_id, incident_id)
		),
		deliveries::button(
			SECONDARY,
			copy::INCIDENT_NOT_MINE,
			&not_mine_id(ticket_id, incident_id)
		),
	])
}

fn banner_text(incident: &support_incidents::Model) -> String {
	copy::incident_banner(
		&incident.title,
		&incident.public_message,
		incident.status_url.as_deref()
	)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum DiscordNote {
	Message,
	Banner,
	Quiet
}

pub(in crate::api) struct Joined {
	pub(in crate::api) ticket: support_tickets::Model,
	pub(in crate::api) incident_id: Uuid,
	pub(in crate::api) message: Option<support_messages::Model>,
	pub(in crate::api) released: Vec<support_messages::Model>,
	pub(in crate::api) user: Option<user::Model>,
	pub(in crate::api) discord: bool
}

pub(in crate::api) async fn join(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	incident: &support_incidents::Model,
	actor: Option<i32>,
	by: &str,
	note: DiscordNote
) -> SupportResult<Option<Joined>> {
	join_with(db, cipher, None, ticket, incident, actor, by, note).await
}

pub(in crate::api) async fn join_releasing(
	db: &impl ConnectionTrait,
	release: Release<'_>,
	ticket: support_tickets::Model,
	incident: &support_incidents::Model,
	actor: Option<i32>,
	by: &str,
	note: DiscordNote
) -> SupportResult<Option<Joined>> {
	join_with(
		db,
		release.cipher,
		Some(release),
		ticket,
		incident,
		actor,
		by,
		note
	)
	.await
}

#[allow(clippy::too_many_arguments)]
async fn join_with(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	release: Option<Release<'_>>,
	ticket: support_tickets::Model,
	incident: &support_incidents::Model,
	actor: Option<i32>,
	by: &str,
	note: DiscordNote
) -> SupportResult<Option<Joined>> {
	if ticket.incident_id == Some(incident.id)
		|| ticket.status == SupportTicketStatus::Closed
	{
		return Ok(None);
	}
	let Some(contact) = contacts::by_id(db, ticket.contact_id).await? else {
		return Ok(None);
	};
	let previous = ticket.status;
	let hold = previous != SupportTicketStatus::OnHold;
	let was_resolved = previous == SupportTicketStatus::Resolved;
	let mut released = Vec::new();
	if was_resolved && let Some(release) = release {
		for choice in tickets::waiting_choices(db, ticket.id).await? {
			let decided = tickets::decide_choice(
				db,
				release,
				choice,
				SupportChoiceOutcome::ReopenedElsewhere,
				Some(ticket.id),
				None
			)
			.await?;
			released.extend(tickets::released_messages(db, decided.id).await?);
		}
	}
	let now = Utc::now().fixed_offset();
	let unowned = ticket.assignment.is_none();
	let checking = ticket.solve_check.is_some();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.incident_id = Set(Some(incident.id));
	if checking {
		active.solve_check = Set(None);
	}
	if hold {
		active.status = Set(SupportTicketStatus::OnHold);
		active.pending_since = Set(None);
		active.reminded_at = Set(None);
		active.greeting_hold_at = Set(None);
	}
	if was_resolved {
		active.resolution = Set(None);
		active.resolution_detail = Set(None);
		active.resolved_at = Set(None);
	}
	if unowned {
		active.up_for_grabs_since = Set(None);
	}
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket.id,
		actor,
		EVENT_KIND,
		json!({ "action": JOIN, "incident_id": incident.id, "by": by })
	)
	.await?;
	if checking {
		solve_check::write_ended(db, ticket.id, actor, EVENT_KIND).await?;
	}
	if hold {
		events::write(
			db,
			ticket.id,
			actor,
			"status",
			json!({ "from": previous, "to": SupportTicketStatus::OnHold, "reason": "incident" })
		)
		.await?;
	}
	let message = messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::Auto),
		channel: Some(SupportChannel::Panel),
		content: &incident.public_message,
		..Default::default()
	})
	.await?;
	let mut sent = false;
	if note != DiscordNote::Quiet
		&& let Some(route) = discord::route(db, &ticket, &contact).await?
	{
		let (content, components) = match note {
			DiscordNote::Banner => (
				banner_text(incident),
				banner_components(ticket.id, incident.id)
			),
			_ => (incident.public_message.clone(), json!([]))
		};
		discord::say(db, cipher, &route.discord_user_id, Say {
			message_id: Some(message.id),
			components,
			..Say::text(Some(ticket.id), &content)
		})
		.await?;
		if note == DiscordNote::Banner {
			write_banner(db, ticket.id, incident.id).await?;
		}
		sent = true;
	}
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	Ok(Some(Joined {
		ticket,
		incident_id: incident.id,
		message: Some(message),
		released,
		user,
		discord: sent
	}))
}

pub(in crate::api) async fn detach(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	by: &str
) -> SupportResult<tracked::Reconciled> {
	let person_owned = matches!(
		ticket.assignment,
		Some(SupportAssignment::Claimed | SupportAssignment::Assigned)
	);
	let had_incident = ticket.incident_id.is_some();
	let mut left = leave(db, ticket, actor, by).await?;
	if had_incident && person_owned {
		left.ticket = ownership::release(
			db,
			left.ticket,
			actor,
			"release",
			Some("incident_detach")
		)
		.await?;
	}
	Ok(left)
}

/// Takes the ticket out of its incident. `tracked::reconcile` reopens and wakes
/// it for an `open` tracked issue; otherwise it reopens and wakes the agent
/// unless it still waits on a snooze or a tracked release. Who owns it doesn't
/// change.
pub(in crate::api) async fn leave(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	by: &str
) -> SupportResult<tracked::Reconciled> {
	let Some(incident_id) = ticket.incident_id else {
		return Ok(tracked::Reconciled::unchanged(ticket));
	};
	let now = Utc::now().fixed_offset();
	let unowned = ticket.assignment.is_none();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.incident_id = Set(None);
	if unowned {
		active.up_for_grabs_since = Set(Some(now));
	}
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket.id,
		actor,
		EVENT_KIND,
		json!({ "action": DETACH, "incident_id": incident_id, "by": by })
	)
	.await?;
	let left = tracked::reconcile(db, ticket, actor, Some(tracked::WAKE_OPEN)).await?;
	Ok(snooze::end_hold(db, left, actor, "incident_detach").await?)
}

pub(in crate::api) fn touch_tracker(url: Option<&str>) {
	if let Some((repo, number)) = url.and_then(issue_ref) {
		attach_later(&repo, i32::try_from(number).ok());
	}
}

pub(in crate::api) async fn touch_incident(state: &ApiState, incident_id: Uuid) {
	touch_incident_issues(state, incident_id).await;
	match SupportIncidents::find_by_id(incident_id)
		.one(&state.database)
		.await
	{
		Ok(incident) => touch_tracker(
			incident
				.and_then(|incident| incident.github_issue_url)
				.as_deref()
		),
		Err(error) =>
			tracing::warn!(error = %error, "couldn't load an incident for the issue tracker"),
	}
}

pub(in crate::api) async fn after_join(state: &ApiState, joined: &Joined) {
	touch_incident(state, joined.incident_id).await;
	let runtime = &state.support_runtime;
	if joined.discord {
		runtime.stream().wake();
	}
	runtime.staff_events().ticket_updated(&joined.ticket);
	runtime
		.staff_events()
		.messages(&joined.ticket, joined.released.iter().chain(&joined.message));
	rules::spawn_for_rows(state, joined.ticket.id, &joined.released);
	runtime
		.agent_events()
		.incident_updated(&joined.ticket, joined.incident_id, JOIN);
	if let Some(user) = &joined.user {
		let rows: Vec<support_messages::Model> = joined
			.released
			.iter()
			.chain(&joined.message)
			.cloned()
			.collect();
		if !rows.is_empty() {
			announce_messages(state, user, &joined.ticket, rows).await;
		}
		announce_ticket(state, user, &joined.ticket).await;
	}
}

pub(in crate::api) async fn after_detach(
	state: &ApiState,
	detached: &tracked::Reconciled,
	incident_id: Uuid
) {
	touch_incident(state, incident_id).await;
	let ticket = &detached.ticket;
	snooze::wake_after(state, ticket, detached.wake, false).await;
	let runtime = &state.support_runtime;
	runtime.staff_events().ticket_updated(ticket);
	runtime
		.agent_events()
		.incident_updated(ticket, incident_id, DETACH);
	if let Ok(Some(contact)) = contacts::by_id(&state.database, ticket.contact_id).await
		&& let Some(user_id) = contact.user_id
		&& let Ok(Some(user)) = User::find_by_id(user_id).one(&state.database).await
	{
		announce_ticket(state, &user, ticket).await;
	}
}

pub(in crate::api) fn rule_of(incident: &support_incidents::Model) -> Option<RuleMatch> {
	from_value::<RuleMatch>(incident.r#match.clone())
		.ok()
		.filter(|rule| *rule != RuleMatch::default())
}

struct Choices {
	chosen: Option<Uuid>,
	declined: Vec<Uuid>,
	bannered: Vec<Uuid>
}

impl Choices {
	fn note(&self, incident: &support_incidents::Model, discord: bool) -> DiscordNote {
		if !discord || self.bannered.contains(&incident.id) {
			DiscordNote::Quiet
		} else if incident.show_banner || incident.outage {
			DiscordNote::Banner
		} else {
			DiscordNote::Message
		}
	}
}

async fn choices_of(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Choices, DbErr> {
	let rows = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(EVENT_KIND))
		.order_by_asc(support_events::Column::Id)
		.all(db)
		.await?;
	let mut choices = Choices {
		chosen: None,
		declined: Vec::new(),
		bannered: Vec::new()
	};
	for row in rows {
		let id = row
			.data
			.get("incident_id")
			.and_then(Value::as_str)
			.and_then(|id| Uuid::parse_str(id).ok());
		match (row.data.get("action").and_then(Value::as_str), id) {
			(Some(CHOSEN), Some(id)) => choices.chosen = Some(id),
			(Some(NOT_THIS), Some(id)) => choices.declined.push(id),
			(Some(BANNER), Some(id)) => choices.bannered.push(id),
			_ => {}
		}
	}
	Ok(choices)
}

async fn matching(
	state: &ApiState,
	ticket: &support_tickets::Model,
	incidents: &[support_incidents::Model],
	declined: &[Uuid],
	arrived: Option<Vec<String>>
) -> SupportResult<Option<support_incidents::Model>> {
	let cipher = state.support_runtime.cipher()?;
	let candidates: Vec<(&support_incidents::Model, RuleMatch)> = incidents
		.iter()
		.filter(|incident| !declined.contains(&incident.id))
		.filter_map(|incident| rule_of(incident).map(|rule| (incident, rule)))
		.collect();
	if candidates.is_empty() {
		return Ok(None);
	}
	let Some(first) = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.order_by_asc(support_messages::Column::Id)
		.one(&state.database)
		.await?
	else {
		return Ok(None);
	};
	let text = cipher.decrypt(&first.content)?;
	let summary = open_json(cipher, ticket.log_summary.clone())?;
	let mods = Mods::from_summary(summary.as_ref());
	let mut logs = arrived;
	for (incident, rule) in candidates {
		let Ok(matcher) = rules::compile_matcher(rule, None).await? else {
			continue;
		};
		if matcher.needs_logs() && logs.is_none() {
			logs = Some(rules::read_logs(state, first.id).await?);
		}
		let empty = Vec::new();
		let facts = Facts {
			category: ticket.category.as_deref(),
			text: &text,
			first_message: true,
			logs: logs.as_ref().unwrap_or(&empty),
			mods: &mods
		};
		if matcher.matches(&facts) {
			return Ok(Some(incident.clone()));
		}
	}
	Ok(None)
}

async fn active_incidents(
	db: &impl ConnectionTrait
) -> Result<Vec<support_incidents::Model>, DbErr> {
	SupportIncidents::find()
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Active))
		.order_by_desc(support_incidents::Column::CreatedAt)
		.all(db)
		.await
}

async fn write_banner(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	incident_id: Uuid
) -> Result<(), DbErr> {
	events::write(
		db,
		ticket_id,
		None,
		EVENT_KIND,
		json!({ "action": BANNER, "incident_id": incident_id })
	)
	.await?;
	Ok(())
}

async fn text_fits(
	incident: &support_incidents::Model,
	category: Option<&str>,
	text: &str
) -> SupportResult<bool> {
	let Some(rule) = rule_of(incident) else {
		return Ok(false);
	};
	let Ok(matcher) = rules::compile_matcher(rule, None).await? else {
		return Ok(false);
	};
	if matcher.needs_logs() {
		return Ok(false);
	}
	let mods = Mods::default();
	Ok(matcher.matches_without_logs(&Facts {
		category,
		text,
		first_message: true,
		logs: &[],
		mods: &mods
	}))
}

async fn banner_for(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	text: Option<&str>
) -> SupportResult<Option<support_incidents::Model>> {
	if ticket.source != SupportChannel::Discord
		|| ticket.incident_id.is_some()
		|| ticket.status == SupportTicketStatus::Closed
	{
		return Ok(None);
	}
	let mut incidents = active_incidents(db).await?;
	if incidents.is_empty() {
		return Ok(None);
	}
	let choices = choices_of(db, ticket.id).await?;
	if choices.chosen.is_some() {
		return Ok(None);
	}
	incidents.retain(|incident| {
		(incident.outage || incident.show_banner)
			&& !choices.declined.contains(&incident.id)
			&& !choices.bannered.contains(&incident.id)
	});
	incidents.sort_by_key(|incident| !incident.outage);
	let category = ticket.category.as_deref();
	for incident in incidents {
		let fits = banner_fits(&incident, category, None)
			|| ticket
				.project_ids
				.iter()
				.any(|project| banner_fits(&incident, category, Some(*project)));
		let fits = match text {
			Some(text) if !fits => text_fits(&incident, category, text).await?,
			_ => fits
		};
		if fits {
			return Ok(Some(incident));
		}
	}
	Ok(None)
}

pub(in crate::api) async fn offer_banner(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model,
	ticket: &support_tickets::Model,
	text: Option<&str>
) -> SupportResult<bool> {
	let Some(route) = discord::route(db, ticket, contact).await? else {
		return Ok(false);
	};
	let Some(incident) = banner_for(db, ticket, text).await? else {
		return Ok(false);
	};
	discord::say(db, cipher, &route.discord_user_id, Say {
		components: banner_components(ticket.id, incident.id),
		..Say::text(Some(ticket.id), &banner_text(&incident))
	})
	.await?;
	write_banner(db, ticket.id, incident.id).await?;
	Ok(true)
}

async fn on_created(state: &ApiState, ticket_id: Uuid) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let release = Release::new(cipher, &settings.support);
	let incidents = active_incidents(&state.database).await?;
	if incidents.is_empty() {
		return Ok(());
	}
	let Some(ticket) = tickets::by_id(&state.database, ticket_id).await? else {
		return Ok(());
	};
	if ticket.incident_id.is_some() || ticket.status == SupportTicketStatus::Closed {
		return Ok(());
	}
	let choices = choices_of(&state.database, ticket.id).await?;
	let picked = match choices.chosen {
		Some(id) => incidents.iter().find(|incident| incident.id == id).cloned(),
		None => matching(state, &ticket, &incidents, &choices.declined, None).await?
	};
	let on_discord = ticket.source == SupportChannel::Discord;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(());
	};
	if ticket.incident_id.is_some() || ticket.status == SupportTicketStatus::Closed {
		return Ok(());
	}
	let joined = match &picked {
		Some(incident) => {
			let note = choices.note(incident, on_discord);
			let by = if choices.chosen.is_some() {
				"player"
			} else {
				"rule"
			};
			join_releasing(&txn, release, ticket, incident, None, by, note).await?
		}
		None => {
			if on_discord
				&& let Some(contact) = contacts::by_id(&txn, ticket.contact_id).await?
				&& offer_banner(&txn, cipher, &contact, &ticket, None).await?
			{
				txn.commit().await?;
				state.support_runtime.stream().wake();
				return Ok(());
			}
			None
		}
	};
	txn.commit().await?;
	if let Some(joined) = &joined {
		after_join(state, joined).await;
	}
	Ok(())
}

async fn detached_before(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(EVENT_KIND))
		.all(db)
		.await?
		.iter()
		.any(|event| event.data.get("action").and_then(Value::as_str) == Some(DETACH)))
}

async fn join_by_summary(
	state: &ApiState,
	ticket_id: Uuid,
	logs: Option<Vec<String>>
) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let release = Release::new(cipher, &settings.support);
	let incidents = active_incidents(&state.database).await?;
	if incidents.is_empty() {
		return Ok(());
	}
	let Some(ticket) = tickets::by_id(&state.database, ticket_id).await? else {
		return Ok(());
	};
	if ticket.incident_id.is_some()
		|| ticket.status == SupportTicketStatus::Closed
		|| detached_before(&state.database, ticket.id).await?
	{
		return Ok(());
	}
	let choices = choices_of(&state.database, ticket.id).await?;
	if choices.chosen.is_some() {
		return Ok(());
	}
	let picked = matching(state, &ticket, &incidents, &choices.declined, logs).await?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(());
	};
	if ticket.incident_id.is_some() || ticket.status == SupportTicketStatus::Closed {
		return Ok(());
	}
	let Some(incident) = picked else {
		if let Some(contact) = contacts::by_id(&txn, ticket.contact_id).await?
			&& offer_banner(&txn, cipher, &contact, &ticket, None).await?
		{
			txn.commit().await?;
			state.support_runtime.stream().wake();
		}
		return Ok(());
	};
	let note = choices.note(&incident, discord::routes_to_discord(&txn, ticket.id).await?);
	let joined =
		join_releasing(&txn, release, ticket, &incident, None, "rule", note).await?;
	txn.commit().await?;
	if let Some(joined) = &joined {
		after_join(state, joined).await;
	}
	Ok(())
}

pub(in crate::api) async fn recheck(
	state: &ApiState,
	ticket_id: Uuid,
	logs: Option<Vec<String>>
) {
	if let Err(error) = join_by_summary(state, ticket_id, logs).await {
		tracing::warn!(
			ticket = %ticket_id,
			error = %error,
			"an incident auto-join from a log failed"
		);
	}
}

pub(in crate::api) fn spawn_incident_worker(state: ApiState) {
	let Some(mut opened) = state.support_runtime.staff_events().take_opened() else {
		return;
	};
	tokio::spawn(async move {
		while let Some(ticket) = opened.recv().await {
			let state = state.clone();
			tokio::spawn(async move {
				if let Err(error) = on_created(&state, ticket.id).await {
					tracing::warn!(
						ticket = %ticket.id,
						error = %error,
						"an incident auto-join failed"
					);
				}
				state.support_runtime.agent_events().ticket_created(&ticket);
			});
		}
	});
}

pub(in crate::api) enum Pressed {
	Older,
	Reply(&'static str)
}

pub(in crate::api) async fn press(
	state: &ApiState,
	contact_id: Uuid,
	ticket_id: Uuid,
	incident_id: Uuid,
	mine: bool
) -> SupportResult<Pressed> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let release = Release::new(cipher, &settings.support);
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(Pressed::Older);
	};
	if ticket.contact_id != contact_id || ticket.status == SupportTicketStatus::Closed
	{
		return Ok(Pressed::Older);
	}
	let Some(incident) = SupportIncidents::find_by_id(incident_id).one(&txn).await?
	else {
		return Ok(Pressed::Older);
	};
	let choice = IncidentChoice { incident_id, mine };
	if mine {
		if ticket.incident_id == Some(incident.id) {
			return Ok(Pressed::Reply(copy::INCIDENT_JOINED));
		}
		if incident.status != SupportIncidentStatus::Active
			|| ticket.incident_id.is_some()
		{
			return Ok(Pressed::Reply(copy::INCIDENT_JOINED));
		}
		record_choice(&txn, ticket.id, &choice).await?;
		let joined = join_releasing(
			&txn,
			release,
			ticket,
			&incident,
			None,
			"player",
			DiscordNote::Quiet
		)
		.await?;
		txn.commit().await?;
		if let Some(joined) = &joined {
			after_join(state, joined).await;
		}
		return Ok(Pressed::Reply(copy::INCIDENT_JOINED));
	}
	record_choice(&txn, ticket.id, &choice).await?;
	if ticket.incident_id == Some(incident.id) {
		let detached = detach(&txn, ticket, None, "player").await?;
		txn.commit().await?;
		after_detach(state, &detached, incident.id).await;
	} else {
		txn.commit().await?;
	}
	Ok(Pressed::Reply(copy::INCIDENT_LEFT))
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BannerQuery {
	category: Option<String>,
	project: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct BannerIncident {
	id: Uuid,
	title: String,
	public_message: String,
	status_url: Option<String>,
	outage: bool
}

fn banner_fits(
	incident: &support_incidents::Model,
	category: Option<&str>,
	project: Option<Uuid>
) -> bool {
	if incident.outage {
		return true;
	}
	if !incident.show_banner {
		return false;
	}
	let by_project = project.is_some() && incident.project_id == project;
	let by_category = category.is_some_and(|category| {
		rule_of(incident)
			.is_some_and(|rule| rule.categories.iter().any(|known| known == category))
	});
	by_project || by_category
}

async fn banner(
	State(state): State<ApiState>,
	_player: SupportPlayer,
	Query(query): Query<BannerQuery>
) -> SupportResult<Json<Vec<BannerIncident>>> {
	let category = query
		.category
		.as_deref()
		.map(str::trim)
		.filter(|category| !category.is_empty());
	let incidents = active_incidents(&state.database).await?;
	Ok(Json(
		incidents
			.into_iter()
			.filter(|incident| banner_fits(incident, category, query.project))
			.map(|incident| BannerIncident {
				id: incident.id,
				title: incident.title,
				public_message: incident.public_message,
				status_url: incident.status_url,
				outage: incident.outage
			})
			.collect()
	))
}

pub(in crate::api) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/support/incidents/banner",
		get_with(banner, |op| {
			op.id("getSupportIncidentBanner")
				.summary("Known issues for the New ticket form")
				.description(
					"Active incidents to show before a ticket is sent: outages always, \
					 and incidents with `show_banner` on whose project is `project` or \
					 whose match rule lists `category`. Send the player's pick as \
					 `incident_choice` on create: **This is my problem** (`mine: true`) \
					 opens the ticket in the incident, **It's something else** (`mine: \
					 false`) keeps it out."
				)
				.tag("support")
		})
	)
}

async fn alert_exists(
	db: &impl ConnectionTrait,
	kind: &str,
	incident_id: Uuid
) -> Result<bool, DbErr> {
	Ok(SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(kind))
		.filter(Expr::cust_with_values(
			"support_alerts.data->>'incident_id' = $1",
			[incident_id.to_string()]
		))
		.count(db)
		.await?
		> 0)
}

async fn raise_once(
	state: &ApiState,
	kind: &str,
	incident_id: Uuid,
	data: Value
) -> SupportResult<()> {
	if alert_exists(&state.database, kind, incident_id).await? {
		return Ok(());
	}
	let alert = alerts::raise(&state.database, kind, data).await?;
	alerts::announce(&state.support_runtime, &alert);
	Ok(())
}

pub(in crate::api) fn issue_ref(url: &str) -> Option<(String, u64)> {
	let rest = url.trim().strip_prefix("https://github.com/")?;
	let mut parts = rest.trim_end_matches('/').split('/');
	let owner = parts.next().filter(|part| !part.is_empty())?;
	let repo = parts.next().filter(|part| !part.is_empty())?;
	if parts.next()? != "issues" {
		return None;
	}
	let number = parts.next()?.parse().ok()?;
	parts
		.next()
		.is_none()
		.then(|| (format!("{owner}/{repo}"), number))
}

pub(in crate::api) async fn covers_issue(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	issue_id: Option<Uuid>
) -> Result<bool, DbErr> {
	let Some(incident_id) = ticket.incident_id else {
		return Ok(false);
	};
	let Some(issue_id) = issue_id else {
		return Ok(true);
	};
	let Some(url) = SupportIncidents::find_by_id(incident_id)
		.one(db)
		.await?
		.and_then(|incident| incident.github_issue_url)
	else {
		return Ok(false);
	};
	let Some(issue) = SupportIssues::find_by_id(issue_id).one(db).await? else {
		return Ok(false);
	};
	if issue.url.as_deref().is_some_and(|own| own.trim() == url.trim()) {
		return Ok(true);
	}
	Ok(issue_ref(&url).is_some_and(|(repo, number)| {
		repo.eq_ignore_ascii_case(&issue.repo)
			&& issue
				.number
				.and_then(|own| u64::try_from(own).ok())
				.is_some_and(|own| own == number)
	}))
}

async fn asked_to_fix(db: &impl ConnectionTrait, incident_id: Uuid) -> Result<bool, DbErr> {
	Ok(SupportNeedsYou::find()
		.filter(support_needs_you::Column::IncidentId.eq(incident_id))
		.filter(support_needs_you::Column::Kind.eq(INCIDENT_FIX))
		.count(db)
		.await?
		> 0)
}

async fn ask_to_fix(
	state: &ApiState,
	incident: &support_incidents::Model
) -> SupportResult<()> {
	support_needs_you::ActiveModel {
		id: Set(Uuid::now_v7()),
		kind: Set(INCIDENT_FIX.to_owned()),
		issue_id: Set(None),
		ticket_id: Set(None),
		project_id: Set(incident.project_id),
		incident_id: Set(Some(incident.id)),
		asked_at: Set(Utc::now().fixed_offset()),
		reasked_at: Set(None),
		done_at: Set(None),
		data: Set(None)
	}
	.insert(&state.database)
	.await?;
	if let Some(user_id) = incident.created_by {
		state.support_runtime.push().notice(
			user_id,
			copy::INCIDENT_FIX_ASK_TITLE,
			copy::incident_fix_ask(&incident.title),
			format!("/support/incidents/{}", incident.id)
		);
	}
	Ok(())
}

pub(in crate::api) async fn settle_fix_ask(
	db: &impl ConnectionTrait,
	incident_id: Uuid
) -> Result<(), DbErr> {
	SupportNeedsYou::update_many()
		.col_expr(
			support_needs_you::Column::DoneAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(support_needs_you::Column::IncidentId.eq(incident_id))
		.filter(support_needs_you::Column::Kind.eq(INCIDENT_FIX))
		.filter(support_needs_you::Column::DoneAt.is_null())
		.exec(db)
		.await?;
	Ok(())
}

pub(in crate::api) fn normalize_issue_url(url: &str) -> Option<String> {
	issue_ref(url)
		.map(|(repo, number)| format!("https://github.com/{repo}/issues/{number}"))
}

#[derive(Debug, Deserialize)]
struct IssueState {
	state: String
}

async fn check_issues(state: &ApiState) -> SupportResult<()> {
	let github = state.support_runtime.github();
	if !github.configured() {
		return Ok(());
	}
	let incidents = SupportIncidents::find()
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Active))
		.filter(support_incidents::Column::GithubIssueUrl.is_not_null())
		.all(&state.database)
		.await?;
	for incident in incidents {
		let Some((repo, number)) =
			incident.github_issue_url.as_deref().and_then(issue_ref)
		else {
			continue;
		};
		if asked_to_fix(&state.database, incident.id).await? {
			continue;
		}
		let issue: IssueState = match github
			.read_public(&state.client, &repo, &format!("issues/{number}"))
			.await
		{
			Ok(issue) => issue,
			Err(error) => {
				tracing::warn!(incident = %incident.id, error = %error, "couldn't read an incident's GitHub issue");
				continue;
			}
		};
		if issue.state == "closed" {
			ask_to_fix(state, &incident).await?;
		}
	}
	Ok(())
}

async fn check_unreached(state: &ApiState) -> SupportResult<()> {
	let days = state
		.settings
		.get()
		.support
		.releases
		.incident_unreached_days;
	let cutoff = (Utc::now() - TimeDelta::days(i64::from(days))).fixed_offset();
	let incidents = SupportIncidents::find()
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Fixed))
		.filter(support_incidents::Column::FixedAt.lte(cutoff))
		.all(&state.database)
		.await?;
	for incident in incidents {
		let waiting: Vec<support_tickets::Model> = SupportTickets::find()
			.filter(support_tickets::Column::IncidentId.eq(incident.id))
			.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
			.filter(fix_sent_filter(incident.id))
			.all(&state.database)
			.await?;
		if waiting.is_empty() {
			continue;
		}
		raise_once(
			state,
			INCIDENT_FIX_UNREACHED,
			incident.id,
			json!({
				"incident_id": incident.id,
				"title": incident.title,
				"version": incident.fixed_in_version,
				"ticket_ids": waiting.iter().map(|ticket| ticket.id).collect::<Vec<_>>(),
				"numbers": waiting.iter().map(|ticket| ticket.number).collect::<Vec<_>>(),
			})
		)
		.await?;
	}
	Ok(())
}

async fn awaiting_fix(
	db: &impl ConnectionTrait,
	incident_id: Uuid
) -> Result<Vec<Uuid>, DbErr> {
	SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(support_tickets::Column::IncidentId.eq(incident_id))
		.filter(fix_sent_filter(incident_id))
		.into_tuple()
		.all(db)
		.await
}

async fn send_fix_to_all(state: &ApiState, incident: &support_incidents::Model) {
	let attached = match awaiting_fix(&state.database, incident.id).await {
		Ok(attached) => attached,
		Err(error) => {
			tracing::warn!(error = %error, "couldn't load an incident's tickets");
			return;
		}
	};
	for ticket_id in attached {
		if let Err(error) =
			releases::send_incident_fix(state, incident, ticket_id).await
		{
			tracing::warn!(ticket = %ticket_id, error = %error, "an incident fix message failed");
		}
	}
}

async fn finish_unversioned(state: &ApiState) -> Result<(), DbErr> {
	let fixed = SupportIncidents::find()
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Fixed))
		.filter(support_incidents::Column::FixedInVersion.is_null())
		.all(&state.database)
		.await?;
	for incident in &fixed {
		send_fix_to_all(state, incident).await;
	}
	Ok(())
}

pub(in crate::api) async fn sweep(state: &ApiState) {
	if let Err(error) = check_issues(state).await {
		tracing::warn!(error = %error, "the incident issue check failed");
	}
	if let Err(error) = finish_unversioned(state).await {
		tracing::warn!(error = %error, "the unversioned incident fix check failed");
	}
	if let Err(error) = check_unreached(state).await {
		tracing::warn!(error = %error, "the incident fix check failed");
	}
}

pub(in crate::api) fn spawn_fix_all(
	state: &ApiState,
	incident: support_incidents::Model
) {
	let state = state.clone();
	tokio::spawn(async move { send_fix_to_all(&state, &incident).await });
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{issue_ref, mine_id, not_mine_id, parse_button};

	#[test]
	fn issue_links_parse_to_repo_and_number() {
		assert_eq!(
			issue_ref("https://github.com/Polyfrost/Polydium/issues/42"),
			Some(("Polyfrost/Polydium".to_owned(), 42))
		);
		assert_eq!(
			issue_ref("https://github.com/Polyfrost/Polydium/pull/42"),
			None
		);
		assert_eq!(
			issue_ref("https://example.com/Polyfrost/Polydium/issues/42"),
			None
		);
	}

	#[test]
	fn banner_buttons_round_trip() {
		let ticket = Uuid::now_v7();
		let incident = Uuid::now_v7();
		let parse = |id: String| {
			let mut parts = id.splitn(3, ':');
			let kind = parts.next().unwrap_or_default().to_owned();
			let first = parts.next().unwrap_or_default().to_owned();
			let rest = parts.next().map(str::to_owned);
			parse_button(&kind, &first, rest.as_deref())
		};
		assert_eq!(
			parse(mine_id(ticket, incident)),
			Some((ticket, incident, true))
		);
		assert_eq!(
			parse(not_mine_id(ticket, incident)),
			Some((ticket, incident, false))
		);
	}
}
