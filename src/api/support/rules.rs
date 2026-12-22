use std::{
	collections::HashSet,
	time::{Duration, Instant}
};

use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentKind,
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportRequestKind,
		SupportResolution,
		SupportRuleMode,
		SupportTicketStatus
	},
	support_attachments,
	support_events,
	support_messages,
	support_rules,
	support_tickets
};
use regex::{
	Error as RegexError,
	Regex,
	RegexBuilder,
	RegexSet,
	RegexSetBuilder,
	escape
};
use s3::error::S3Error;
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Select,
	TransactionTrait,
	prelude::DateTimeWithTimeZone,
	sea_query::{Expr, extension::postgres::PgExpr}
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};
use tokio::{task::spawn_blocking, time::sleep};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::fanout,
			cards::Card,
			choices::Settled,
			contacts,
			copy,
			events,
			incidents,
			intake::Landing,
			logs,
			macros::{self, Changes, MacroActions},
			mclogs,
			player::{announce_messages, announce_ticket},
			projects,
			realtime,
			requests,
			staff::{
				access::owner_of,
				replies::{Reply, SentReply, after_reply, send_reply},
				views::open_json
			},
			tickets
		}
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) const LOG_BYTES: u64 = 2 * 1024 * 1024;
pub(in crate::api) const RULE_BUDGET: Duration = Duration::from_millis(50);
pub(in crate::api) const EVENT_KIND: &str = "rule";
const CHUNK: usize = 32 * 1024;
const OVERLAP: usize = 4 * 1024;
const REGEX_SIZE: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 100;
const MAX_ENTRY_CHARS: usize = 500;
const LOG_TRIES: u32 = 3;
const LOG_BACKOFF: Duration = Duration::from_millis(250);
const LOG_NAMES: [&str; 3] = ["%.log", "%.txt", "%.json"];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(in crate::api) struct RuleMatch {
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) categories: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) keywords: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) log_signatures: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) log_mods: Vec<String>,
	pub(in crate::api) first_message_only: bool
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(in crate::api) struct RuleSet {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(in crate::api) priority: Option<i16>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) tags: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) project_ids: Vec<Uuid>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) requests: Vec<SupportRequestKind>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(in crate::api) resolution: Option<SupportResolution>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(in crate::api) resolution_detail: Option<String>
}

impl RuleSet {
	pub(in crate::api) fn is_empty(&self) -> bool { *self == Self::default() }

	pub(in crate::api) fn check(&self) -> Result<(), String> {
		if self
			.priority
			.is_some_and(|priority| !(0..=1).contains(&priority))
		{
			return Err("priority is 0 (normal) or 1 (high)".to_owned());
		}
		macros::check_resolution(self.resolution, self.resolution_detail.as_deref())?;
		macros::check_tags(&self.tags)
	}

	fn routing(&self) -> Changes {
		Changes {
			priority: self.priority,
			tags: self.tags.clone(),
			project_ids: self.project_ids.clone(),
			requests: self.requests.clone(),
			..Changes::default()
		}
	}
}

#[derive(Debug, Default, Clone)]
pub(in crate::api) struct Mods {
	all: HashSet<String>,
	player_added: HashSet<String>
}

fn mod_ids(value: Option<&Value>) -> Vec<String> {
	value
		.and_then(Value::as_array)
		.map(|items| {
			items
				.iter()
				.filter_map(|item| match item {
					Value::String(id) => Some(id.as_str()),
					Value::Object(object) => object.get("id").and_then(Value::as_str),
					_ => None
				})
				.map(|id| id.trim().to_ascii_lowercase())
				.filter(|id| !id.is_empty())
				.collect()
		})
		.unwrap_or_default()
}

impl Mods {
	pub(in crate::api) fn from_summary(summary: Option<&Value>) -> Self {
		let Some(mods) = summary.and_then(|summary| summary.get("mods")) else {
			return Self::default();
		};
		if mods.is_array() {
			return Self {
				all: mod_ids(Some(mods)).into_iter().collect(),
				player_added: HashSet::new()
			};
		}
		let player_added: HashSet<String> =
			mod_ids(mods.get("player_added")).into_iter().collect();
		let mut all: HashSet<String> = ["polyfrost", "bundled"]
			.iter()
			.flat_map(|key| mod_ids(mods.get(*key)))
			.collect();
		all.extend(player_added.iter().cloned());
		Self { all, player_added }
	}
}

pub(in crate::api) struct Facts<'a> {
	pub(in crate::api) category: Option<&'a str>,
	pub(in crate::api) text: &'a str,
	pub(in crate::api) first_message: bool,
	pub(in crate::api) logs: &'a [String],
	pub(in crate::api) mods: &'a Mods
}

pub(in crate::api) struct Matcher {
	categories: Vec<String>,
	keywords: Option<Regex>,
	signatures: Option<RegexSet>,
	log_mods: Vec<String>,
	first_message_only: bool,
	player_added_only: bool
}

fn cleaned(entries: &[String], field: &str, lower: bool) -> Result<Vec<String>, String> {
	if entries.len() > MAX_ENTRIES {
		return Err(format!("{field} takes at most {MAX_ENTRIES} entries"));
	}
	let mut out: Vec<String> = Vec::with_capacity(entries.len());
	for entry in entries {
		let entry = entry.trim();
		if entry.is_empty() || entry.chars().count() > MAX_ENTRY_CHARS {
			return Err(format!(
				"{field} entries must be 1 to {MAX_ENTRY_CHARS} characters"
			));
		}
		let entry = if lower {
			entry.to_lowercase()
		} else {
			entry.to_owned()
		};
		if !out.contains(&entry) {
			out.push(entry);
		}
	}
	Ok(out)
}

fn build(pattern: &str) -> Result<Regex, RegexError> {
	RegexBuilder::new(pattern).size_limit(REGEX_SIZE).build()
}

fn signature_set(patterns: &[String]) -> Result<Option<RegexSet>, String> {
	if patterns.is_empty() {
		return Ok(None);
	}
	match RegexSetBuilder::new(patterns)
		.size_limit(REGEX_SIZE)
		.multi_line(true)
		.build()
	{
		Ok(set) => Ok(Some(set)),
		Err(error) => {
			for (index, pattern) in patterns.iter().enumerate() {
				if let Err(error) = build(pattern) {
					return Err(format!(
						"log_signatures[{index}] isn't a valid pattern: {error}"
					));
				}
			}
			Err(format!(
				"The log_signatures are too big to match together: {error}"
			))
		}
	}
}

fn keyword_regex(keywords: &[String]) -> Result<Option<Regex>, String> {
	if keywords.is_empty() {
		return Ok(None);
	}
	let words: Vec<String> = keywords.iter().map(|word| escape(word)).collect();
	let pattern = format!(
		r"(?i)(?:^|[^\p{{L}}\p{{N}}_])(?:{})(?:$|[^\p{{L}}\p{{N}}_])",
		words.join("|")
	);
	build(&pattern)
		.map(Some)
		.map_err(|_| "The keywords are too long to match".to_owned())
}

impl Matcher {
	pub(in crate::api) fn compile(
		rule: &RuleMatch,
		set: Option<&RuleSet>
	) -> Result<Self, String> {
		let categories = cleaned(&rule.categories, "categories", false)?;
		let keywords = cleaned(&rule.keywords, "keywords", false)?;
		let log_mods = cleaned(&rule.log_mods, "log_mods", true)?;
		let patterns = cleaned(&rule.log_signatures, "log_signatures", false)?;
		if categories.is_empty()
			&& keywords.is_empty()
			&& log_mods.is_empty()
			&& patterns.is_empty()
		{
			return Err(
				"A rule needs categories, keywords, log_signatures or log_mods"
					.to_owned()
			);
		}
		Ok(Self {
			categories,
			keywords: keyword_regex(&keywords)?,
			signatures: signature_set(&patterns)?,
			log_mods,
			first_message_only: rule.first_message_only,
			player_added_only: set.is_some_and(|set| {
				set.resolution == Some(SupportResolution::ThirdPartyMod)
			})
		})
	}

	pub(in crate::api) fn needs_logs(&self) -> bool { self.signatures.is_some() }

	pub(in crate::api) fn reads_log_mods(&self) -> bool { !self.log_mods.is_empty() }

	pub(in crate::api) fn category_only(&self) -> bool {
		!self.categories.is_empty()
			&& self.keywords.is_none()
			&& self.signatures.is_none()
			&& self.log_mods.is_empty()
	}

	pub(in crate::api) fn allows_category(&self, category: Option<&str>) -> bool {
		self.categories.is_empty()
			|| category.is_some_and(|category| {
				self.categories.iter().any(|known| known == category)
			})
	}

	pub(in crate::api) fn only_player_added(&self, mods: &Mods) -> bool {
		!self.log_mods.is_empty()
			&& self
				.log_mods
				.iter()
				.all(|id| mods.player_added.contains(id))
	}

	pub(in crate::api) fn matches(&self, facts: &Facts<'_>) -> bool {
		self.matches_without_logs(facts) && self.matches_logs(facts.logs)
	}

	pub(in crate::api) fn matches_without_logs(&self, facts: &Facts<'_>) -> bool {
		if self.first_message_only && !facts.first_message {
			return false;
		}
		if !self.allows_category(facts.category) {
			return false;
		}
		if let Some(keywords) = &self.keywords
			&& !keywords.is_match(facts.text)
		{
			return false;
		}
		if !self.log_mods.is_empty() {
			let pool = if self.player_added_only {
				&facts.mods.player_added
			} else {
				&facts.mods.all
			};
			if !self.log_mods.iter().all(|id| pool.contains(id)) {
				return false;
			}
		}
		true
	}

	pub(in crate::api) fn matches_logs(&self, logs: &[String]) -> bool {
		let Some(signatures) = &self.signatures else {
			return true;
		};
		let started = Instant::now();
		logs.iter()
			.any(|log| scan(signatures, log, started, RULE_BUDGET))
	}
}

fn boundary(text: &str, mut index: usize) -> usize {
	while !text.is_char_boundary(index) {
		index += 1;
	}
	index
}

pub(in crate::api) fn log_text(bytes: &[u8]) -> String {
	let end = bytes.len().min(LOG_BYTES as usize);
	String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn scan(set: &RegexSet, text: &str, started: Instant, budget: Duration) -> bool {
	let mut start = 0;
	while start < text.len() {
		if started.elapsed() > budget {
			return false;
		}
		let window = boundary(text, (start + CHUNK).min(text.len()));
		let end = if window < text.len() {
			text[start..window]
				.rfind('\n')
				.map(|at| start + at + 1)
				.filter(|&end| end > start)
				.unwrap_or(window)
		} else {
			window
		};
		if set.is_match_at(&text[..end], start) {
			return true;
		}
		if end >= text.len() {
			break;
		}
		let back = boundary(text, end.saturating_sub(OVERLAP).max(start + 1));
		let next = text[back..end]
			.find('\n')
			.map(|at| back + at + 1)
			.filter(|&next| next < end)
			.unwrap_or(back);
		start = next;
	}
	false
}

pub(in crate::api) struct Compiled {
	pub(in crate::api) rule: support_rules::Model,
	pub(in crate::api) set: RuleSet,
	pub(in crate::api) matcher: Matcher
}

pub(in crate::api) fn compile_rule(rule: support_rules::Model) -> Option<Compiled> {
	let matching: RuleMatch = from_value(rule.r#match.clone()).ok()?;
	let set: RuleSet = match &rule.set {
		Some(value) => from_value(value.clone()).ok()?,
		None => RuleSet::default()
	};
	let matcher = Matcher::compile(&matching, Some(&set)).ok()?;
	Some(Compiled { rule, set, matcher })
}

pub(in crate::api) fn check_mode(
	mode: SupportRuleMode,
	set: Option<&RuleSet>,
	macro_id: Option<Uuid>
) -> Result<(), String> {
	if mode == SupportRuleMode::Suggest
		&& macro_id.is_none()
		&& set.is_some_and(|set| set.resolution.is_some())
	{
		return Err("A suggest rule needs a macro to set a resolution".to_owned());
	}
	Ok(())
}

pub(in crate::api) async fn compile_matcher(
	matching: RuleMatch,
	set: Option<RuleSet>
) -> SupportResult<Result<Matcher, String>> {
	spawn_blocking(move || Matcher::compile(&matching, set.as_ref()))
		.await
		.map_err(|error| SupportError::internal(error.to_string()))
}

pub(in crate::api) fn scannable() -> Condition {
	let named = LOG_NAMES.iter().fold(Condition::any(), |any, name| {
		any.add(Expr::col(support_attachments::Column::FileName).ilike(*name))
	});
	Condition::any()
		.add(support_attachments::Column::Kind.is_in([
			SupportAttachmentKind::Log,
			SupportAttachmentKind::CrashReport
		]))
		.add(
			Condition::all()
				.add(support_attachments::Column::Kind.eq(SupportAttachmentKind::File))
				.add(named)
		)
}

pub(super) enum LogRead {
	Read(String),
	Missing,
	Failed
}

pub(super) async fn read_log(state: &ApiState, key: &str) -> LogRead {
	for attempt in 0..LOG_TRIES {
		if attempt > 0 {
			sleep(LOG_BACKOFF * attempt).await;
		}
		match state
			.s3_bucket
			.get_object_range(key, 0, Some(LOG_BYTES - 1))
			.await
		{
			Ok(object) if matches!(object.status_code(), 200 | 206) => {
				return LogRead::Read(log_text(object.as_slice()));
			}
			Err(S3Error::HttpFailWithBody(404, _)) => return LogRead::Missing,
			Ok(object) => {
				tracing::debug!(
					status = object.status_code(),
					attempt,
					"couldn't read a log for the rules"
				);
			}
			Err(error) => {
				tracing::debug!(error = %error, attempt, "couldn't read a log for the rules");
			}
		}
	}
	LogRead::Failed
}

async fn fetch_logs(
	state: &ApiState,
	message_id: i64
) -> Result<(Vec<String>, bool), DbErr> {
	let rows = SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.eq(message_id))
		.filter(scannable())
		.filter(support_attachments::Column::Storage.eq(SupportAttachmentStorage::Stored))
		.filter(support_attachments::Column::S3Key.is_not_null())
		.filter(support_attachments::Column::GoneAt.is_null())
		.all(&state.database)
		.await?;
	let mut logs = Vec::with_capacity(rows.len());
	let mut complete = true;
	for row in rows {
		let Some(key) = row.s3_key.as_deref() else {
			continue;
		};
		match read_log(state, key).await {
			LogRead::Read(text) => logs.push(text),
			LogRead::Missing => {}
			LogRead::Failed => complete = false
		}
	}
	Ok((logs, complete))
}

pub(in crate::api) async fn read_logs(
	state: &ApiState,
	message_id: i64
) -> Result<Vec<String>, DbErr> {
	Ok(fetch_logs(state, message_id).await?.0)
}

fn rule_events(ticket_id: Uuid) -> Select<SupportEvents> {
	SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(EVENT_KIND))
}

fn rule_id_of(event: &support_events::Model) -> Option<Uuid> {
	event
		.data
		.get("rule_id")
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok())
}

fn outcome_of(event: &support_events::Model) -> Option<&str> {
	event.data.get("outcome").and_then(Value::as_str)
}

const ACTED: [&str; 3] = ["sent", "set", "accepted"];

const CATEGORY_ONLY: &str = "category_only";

#[derive(Default)]
struct Fired {
	acted: HashSet<Uuid>,
	seen: HashSet<Uuid>,
	category_reply_sent: bool
}

impl Fired {
	fn blocks(&self, rule_id: Uuid, mode: SupportRuleMode, automatic: bool) -> bool {
		self.acted.contains(&rule_id)
			|| (!automatic || mode == SupportRuleMode::Suggest)
				&& self.seen.contains(&rule_id)
	}
}

async fn fired_rules(db: &impl ConnectionTrait, ticket_id: Uuid) -> Result<Fired, DbErr> {
	let mut fired = Fired::default();
	for event in rule_events(ticket_id).all(db).await? {
		let Some(rule_id) = rule_id_of(&event) else {
			continue;
		};
		fired.seen.insert(rule_id);
		if outcome_of(&event).is_some_and(|outcome| ACTED.contains(&outcome)) {
			fired.acted.insert(rule_id);
		}
		if outcome_of(&event) == Some("sent")
			&& event.data.get(CATEGORY_ONLY).and_then(Value::as_bool) == Some(true)
		{
			fired.category_reply_sent = true;
		}
	}
	Ok(fired)
}

async fn bump(
	db: &impl ConnectionTrait,
	rule_id: Uuid,
	column: support_rules::Column
) -> Result<(), DbErr> {
	SupportRules::update_many()
		.col_expr(column, Expr::col(column).add(1))
		.filter(support_rules::Column::Id.eq(rule_id))
		.exec(db)
		.await?;
	Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api) struct Pending {
	pub(in crate::api) rule_id: Uuid,
	pub(in crate::api) macro_id: Uuid,
	pub(in crate::api) event_id: i64,
	pub(in crate::api) created_at: DateTimeWithTimeZone
}

pub(in crate::api) async fn pending_suggestions(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Vec<Pending>, DbErr> {
	let events = rule_events(ticket_id)
		.order_by_asc(support_events::Column::Id)
		.all(db)
		.await?;
	let accepted: HashSet<Uuid> = events
		.iter()
		.filter(|event| outcome_of(event).is_some_and(|outcome| ACTED.contains(&outcome)))
		.filter_map(rule_id_of)
		.collect();
	Ok(events
		.iter()
		.filter(|event| outcome_of(event) == Some("suggested"))
		.filter_map(|event| {
			let rule_id = rule_id_of(event)?;
			let macro_id = event
				.data
				.get("macro_id")
				.and_then(Value::as_str)
				.and_then(|id| Uuid::parse_str(id).ok())?;
			(!accepted.contains(&rule_id)).then_some(Pending {
				rule_id,
				macro_id,
				event_id: event.id,
				created_at: event.created_at
			})
		})
		.collect())
}

pub(in crate::api) async fn accept(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	macro_id: Uuid
) -> Result<Option<(SupportResolution, Option<String>)>, DbErr> {
	let mut resolution = None;
	for pending in pending_suggestions(db, ticket_id).await? {
		if pending.macro_id != macro_id {
			continue;
		}
		if resolution.is_none()
			&& let Some(rule) = SupportRules::find_by_id(pending.rule_id).one(db).await?
		{
			resolution = accepted_resolution(&rule);
		}
		bump(db, pending.rule_id, support_rules::Column::Accepted).await?;
		events::write(
			db,
			ticket_id,
			None,
			EVENT_KIND,
			json!({
				"rule_id": pending.rule_id,
				"macro_id": macro_id,
				"outcome": "accepted",
			})
		)
		.await?;
	}
	Ok(resolution)
}

pub(in crate::api) fn accepted_resolution(
	rule: &support_rules::Model
) -> Option<(SupportResolution, Option<String>)> {
	let set = from_value::<RuleSet>(rule.set.clone()?).ok()?;
	let found = set.resolution?;
	(found != SupportResolution::ThirdPartyMod
		|| from_value::<RuleMatch>(rule.r#match.clone())
			.is_ok_and(|matching| !matching.log_mods.is_empty()))
	.then_some((found, set.resolution_detail))
}

async fn first_contact_message(
	db: &impl ConnectionTrait,
	message: &support_messages::Model
) -> Result<bool, DbErr> {
	let earlier = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(message.ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::Id.lt(message.id))
		.count(db)
		.await?;
	Ok(earlier == 0)
}

async fn run_each(state: &ApiState, ticket_id: Uuid, message_ids: Vec<i64>) {
	for message_id in message_ids {
		mclogs::attach(state, ticket_id, message_id).await;
		let intake = match logs::on_message(state, ticket_id, message_id).await {
			Ok(intake) => intake,
			Err(error) => {
				tracing::warn!(error = %error, "couldn't read a message's logs");
				None
			}
		};
		let preloaded = intake.as_ref().map(|intake| &intake.logs);
		requests::on_message(state, ticket_id, message_id, preloaded).await;
		let texts = preloaded.map(|logs| (logs.texts(), logs.complete));
		projects::prefill(
			state,
			ticket_id,
			message_id,
			texts.as_ref().map(|(texts, _)| texts.as_slice())
		)
		.await;
		if let Some(crash) = intake.as_ref().and_then(|intake| intake.crash.as_ref()) {
			logs::record_crash(state, ticket_id, crash).await;
		}
		let summarized = intake.as_ref().is_some_and(|intake| intake.summarized);
		let arrived = summarized
			.then(|| texts.as_ref().map(|(texts, _)| texts.clone()))
			.flatten();
		if let Err(error) = run_on_message(state, ticket_id, message_id, texts).await {
			tracing::warn!(error = %error, "couldn't run the support rules on a message");
		}
		if summarized {
			incidents::recheck(state, ticket_id, arrived).await;
		}
	}
}

pub(in crate::api) fn spawn_for_messages(
	state: &ApiState,
	ticket_id: Uuid,
	message_ids: Vec<i64>
) {
	if message_ids.is_empty() {
		return;
	}
	let state = state.clone();
	tokio::spawn(async move { run_each(&state, ticket_id, message_ids).await });
}

pub(in crate::api) fn spawn(state: &ApiState, message: &support_messages::Model) {
	spawn_for_messages(state, message.ticket_id, vec![message.id]);
}

pub(in crate::api) fn spawn_for_rows(
	state: &ApiState,
	ticket_id: Uuid,
	rows: &[support_messages::Model]
) {
	let ids = rows
		.iter()
		.filter(|row| {
			row.ticket_id == ticket_id
				&& row.author_kind == SupportAuthorKind::Contact
				&& !row.internal
		})
		.map(|row| row.id)
		.collect();
	spawn_for_messages(state, ticket_id, ids);
}

pub(super) fn spawn_for_settled(state: &ApiState, settled: &Settled) {
	for opened in &settled.opened {
		spawn_for_rows(state, opened.ticket.id, &opened.rows);
	}
}

async fn uncategorized_messages(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Vec<i64>, DbErr> {
	let categorized_at = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq("category"))
		.order_by_asc(support_events::Column::Id)
		.all(db)
		.await?
		.into_iter()
		.find(|event| event.data.get("from").is_none_or(Value::is_null))
		.map(|event| event.created_at);
	let Some(categorized_at) = categorized_at else {
		return Ok(Vec::new());
	};
	SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::CreatedAt.lt(categorized_at))
		.order_by_asc(support_messages::Column::Id)
		.into_tuple::<i64>()
		.all(db)
		.await
}

/// Only the rules depend on the category. The rest of a message's intake
/// already ran, and running it again would count its crash twice.
pub(in crate::api) async fn run_for_first_category(state: &ApiState, ticket_id: Uuid) {
	let ids = match uncategorized_messages(&state.database, ticket_id).await {
		Ok(ids) => ids,
		Err(error) => {
			tracing::warn!(error = %error, "couldn't find a ticket's messages for the rules");
			return;
		}
	};
	for id in ids {
		if let Err(error) = run_on_message(state, ticket_id, id, None).await {
			tracing::warn!(error = %error, "couldn't run the support rules on a message");
		}
	}
}

pub(in crate::api) fn spawn_for_first_message(state: &ApiState, ticket_id: Uuid) {
	let state = state.clone();
	tokio::spawn(async move {
		run_for_first_category(&state, ticket_id).await;
		incidents::recheck(&state, ticket_id, None).await;
	});
}

pub(super) fn spawn_for_landing(state: &ApiState, landing: &Landing) {
	if let Landing::Added(added) = landing {
		let mut rows = added.released.clone();
		rows.push(added.message.clone());
		rows.sort_by_key(|row| row.id);
		spawn_for_rows(state, added.ticket.id, &rows);
	} else if let Some(message) = landing.message() {
		spawn(state, message);
	}
}

pub(in crate::api) async fn run_on_message(
	state: &ApiState,
	ticket_id: Uuid,
	message_id: i64,
	preloaded: Option<(Vec<String>, bool)>
) -> SupportResult<usize> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let rules = SupportRules::find()
		.filter(support_rules::Column::Enabled.eq(true))
		.order_by_asc(support_rules::Column::Name)
		.all(db)
		.await?;
	if rules.is_empty() {
		return Ok(0);
	}
	let Some(message) = SupportMessages::find_by_id(message_id).one(db).await? else {
		return Ok(0);
	};
	if message.ticket_id != ticket_id
		|| message.author_kind != SupportAuthorKind::Contact
		|| message.internal
		|| message.awaiting_choice
		|| message.deleted_at.is_some()
	{
		return Ok(0);
	}
	let Some(ticket) = tickets::by_id(db, ticket_id).await? else {
		return Ok(0);
	};
	if !tickets::UNSOLVED.contains(&ticket.status) {
		return Ok(0);
	}
	let fired = fired_rules(db, ticket.id).await?;
	let unfired: Vec<support_rules::Model> = rules
		.into_iter()
		.filter(|rule| !fired.blocks(rule.id, rule.mode, true))
		.collect();
	if unfired.is_empty() {
		return Ok(0);
	}
	let mut compiled: Vec<Compiled> =
		spawn_blocking(move || unfired.into_iter().filter_map(compile_rule).collect())
			.await
			.map_err(|error| SupportError::internal(error.to_string()))?;
	if compiled.is_empty() {
		return Ok(0);
	}
	let text = cipher.decrypt(&message.content)?;
	let first_message = first_contact_message(db, &message).await?;
	let summary = open_json(cipher, ticket.log_summary.clone())?;
	let mods = Mods::from_summary(summary.as_ref());
	let found_mods = mods.clone();
	let logs = if compiled.iter().any(|rule| rule.matcher.needs_logs()) {
		let (logs, complete) = match preloaded {
			Some(preloaded) => preloaded,
			None => fetch_logs(state, message.id).await?
		};
		if !complete {
			tracing::warn!(
				message_id = message.id,
				"couldn't read a log for the support rules, so its log rules were \
				 skipped"
			);
			compiled.retain(|rule| !rule.matcher.needs_logs());
		}
		logs
	} else {
		Vec::new()
	};
	let category = ticket.category.clone();
	let (compiled, matched) = spawn_blocking(move || {
		let facts = Facts {
			category: category.as_deref(),
			text: &text,
			first_message,
			logs: &logs,
			mods: &mods
		};
		let matched: Vec<usize> = compiled
			.iter()
			.enumerate()
			.filter(|(_, rule)| rule.matcher.matches(&facts))
			.map(|(index, _)| index)
			.collect();
		(compiled, matched)
	})
	.await
	.map_err(|error| SupportError::internal(error.to_string()))?;
	let mut acted = 0;
	let mut left: Option<support_tickets::Model> = None;
	for index in matched {
		let Some(rule) = compiled.get(index) else {
			continue;
		};
		if let Some(ticket) = act(state, cipher, rule, &found_mods, Trigger {
			ticket_id,
			message_id: message.id,
			left: left.as_ref()
		})
		.await?
		{
			acted += 1;
			left = Some(ticket);
		}
	}
	Ok(acted)
}

struct Trigger<'a> {
	ticket_id: Uuid,
	message_id: i64,
	left: Option<&'a support_tickets::Model>
}

async fn act(
	state: &ApiState,
	cipher: &MessageCipher,
	compiled: &Compiled,
	mods: &Mods,
	trigger: Trigger<'_>
) -> SupportResult<Option<support_tickets::Model>> {
	let rule = &compiled.rule;
	let set = &compiled.set;
	let trigger_id = trigger.message_id;
	let txn = state.database.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(trigger.ticket_id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(None);
	};
	let current = SupportRules::find_by_id(rule.id).one(&txn).await?;
	if !current.is_some_and(|current| {
		current.enabled
			&& current.mode == rule.mode
			&& current.r#match == rule.r#match
			&& current.set == rule.set
			&& current.macro_id == rule.macro_id
	}) {
		return Ok(None);
	}
	let fired = fired_rules(&txn, ticket.id).await?;
	let category_only = compiled.matcher.category_only();
	let automatic = rule.mode == SupportRuleMode::AutoReply
		&& owner_of(&ticket).is_none()
		&& !(category_only && fired.category_reply_sent);
	let untouched = trigger.left.is_some_and(|left| {
		left.status == ticket.status && left.updated_at == ticket.updated_at
	});
	if !(tickets::UNSOLVED.contains(&ticket.status) || untouched)
		|| fired.blocks(rule.id, rule.mode, automatic)
	{
		return Ok(None);
	}
	let resolved_earlier = untouched && ticket.status == SupportTicketStatus::Resolved;
	let found = match rule.macro_id {
		Some(id) => SupportMacros::find_by_id(id).one(&txn).await?,
		None => None
	};
	let contact = contacts::by_id(&txn, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	if !fired.seen.contains(&rule.id) {
		bump(&txn, rule.id, support_rules::Column::Hits).await?;
	}
	let mut changes = set.routing();
	changes.replace_resolution = resolved_earlier;
	let mut ticket = ticket;
	let mut sent: Option<SentReply> = None;
	let outcome = if automatic {
		changes.resolution = set.resolution;
		changes.resolution_detail = set.resolution_detail.clone();
		if let Some(found) = &found {
			let actions = MacroActions::read(&found.actions);
			changes.tags.extend(actions.tags);
			changes.requests.extend(actions.requests);
		}
		if changes.resolution == Some(SupportResolution::ThirdPartyMod)
			&& !compiled.matcher.only_player_added(mods)
		{
			changes.resolution = None;
			changes.resolution_detail = None;
		}
		match &found {
			Some(found) => {
				let summary = open_json(cipher, ticket.log_summary.clone())?;
				let info = open_json(cipher, ticket.client_info.clone())?;
				let body = macros::render(
					&found.body,
					&macros::placeholders(&contact, &ticket, summary.as_ref(), info.as_ref())
				);
				let content =
					format!("{}\n\n{}", body.trim_end(), copy::AUTO_REPLY_FOOTER);
				let reply = send_reply(&txn, cipher, ticket, Reply {
					author_kind: SupportAuthorKind::Auto,
					author_user_id: None,
					card: Some(Card::auto()),
					content: &content,
					macro_id: Some(found.id),
					article_id: None,
					agent_run_id: None,
					keep_status: true,
					offers_fix: false,
					files_ask: None,
					split_lines: false
				})
				.await?;
				macros::count_use(&txn, found.id).await?;
				ticket = reply.ticket.clone();
				sent = Some(reply);
				"sent"
			}
			None => "set"
		}
	} else if found.is_some() {
		"suggested"
	} else {
		"set"
	};
	let before = (
		ticket.status,
		ticket.resolution,
		ticket.resolution_detail.clone()
	);
	let projects_before = ticket.project_ids.clone();
	let applied =
		macros::apply(&txn, cipher, &contact, ticket, &changes, None, "rule").await?;
	let routed = applied.ticket.project_ids != projects_before;
	let changed = before
		!= (
			applied.ticket.status,
			applied.ticket.resolution,
			applied.ticket.resolution_detail.clone()
		);
	let resolved = changed
		&& changes.resolution.is_some()
		&& applied.ticket.status == SupportTicketStatus::Resolved;
	events::write(
		&txn,
		applied.ticket.id,
		None,
		EVENT_KIND,
		json!({
			"rule_id": rule.id,
			"name": rule.name,
			"mode": rule.mode,
			"outcome": outcome,
			"macro_id": found.as_ref().map(|found| found.id),
			"message_id": trigger_id,
			"reply_id": sent.as_ref().map(|sent| sent.message.id),
			"resolved": resolved,
			"resolved_as": resolved.then_some(applied.ticket.resolution).flatten(),
			"resolved_detail": resolved
				.then(|| applied.ticket.resolution_detail.clone())
				.flatten(),
			CATEGORY_ONLY: category_only,
		})
	)
	.await?;
	txn.commit().await?;
	if let Some(sent) = &mut sent {
		sent.ticket = applied.ticket.clone();
	}

	let runtime = &state.support_runtime;
	if let Some(sent) = &sent {
		after_reply(state, sent).await;
		if applied.ticket.status == SupportTicketStatus::Pending
			&& sent.discord_delivery.is_none()
			&& let Some(user) = &sent.user
		{
			if realtime::client_connected(state, user.minecraft_uuid).await
				&& let Err(error) =
					tickets::start_pending_clock(&state.database, &applied.ticket).await
			{
				tracing::warn!(error = %error, "couldn't start a support reply clock");
			}
		}
	}
	runtime.stream().wake();
	runtime.staff_events().ticket_updated(&applied.ticket);
	if let Some(wake) = applied.wake {
		runtime.agent_events().wake(&applied.ticket, wake);
	}
	requests::announce(state, &applied.ticket, &applied.requests).await;
	runtime
		.staff_events()
		.messages(&applied.ticket, &applied.lines);
	let user = match &sent {
		Some(sent) => sent.user.clone(),
		None => match contact.user_id {
			Some(id) => User::find_by_id(id).one(&state.database).await?,
			None => None
		}
	};
	if let Some(user) = &user
		&& (!applied.lines.is_empty() || sent.is_some() || changed)
	{
		announce_messages(state, user, &applied.ticket, applied.lines.clone()).await;
		announce_ticket(state, user, &applied.ticket).await;
	}
	if routed {
		fanout::release_if_off(state, applied.ticket.id).await;
		if let Some(fresh) = tickets::by_id(&state.database, applied.ticket.id).await? {
			return Ok(Some(fresh));
		}
	}
	Ok(Some(applied.ticket))
}

pub(in crate::api) async fn sample_tickets(
	db: &impl ConnectionTrait,
	since: DateTimeWithTimeZone,
	limit: u64,
	scope: Condition
) -> Result<Vec<support_tickets::Model>, DbErr> {
	SupportTickets::find()
		.filter(support_tickets::Column::CreatedAt.gte(since))
		.filter(scope)
		.order_by_desc(support_tickets::Column::CreatedAt)
		.limit(limit)
		.all(db)
		.await
}

#[cfg(test)]
mod tests {
	use std::time::{Duration, Instant};

	use entities::sea_orm_active_enums::SupportResolution;
	use regex::{RegexSet, RegexSetBuilder};
	use serde_json::json;

	use super::{Facts, Matcher, Mods, RuleMatch, RuleSet, log_text, scan};

	fn facts<'a>(text: &'a str, logs: &'a [String], mods: &'a Mods) -> Facts<'a> {
		Facts {
			category: Some("crash"),
			text,
			first_message: true,
			logs,
			mods
		}
	}

	#[test]
	fn keywords_match_whole_words_without_case() {
		let matcher = Matcher::compile(
			&RuleMatch {
				keywords: vec!["refund".to_owned(), "c++".to_owned()],
				..RuleMatch::default()
			},
			None
		)
		.ok();
		let Some(matcher) = matcher else {
			panic!("the rule should compile");
		};
		let mods = Mods::default();
		assert!(matcher.matches(&facts("I want a REFUND now", &[], &mods)));
		assert!(matcher.matches(&facts("refund", &[], &mods)));
		assert!(matcher.matches(&facts("written in c++.", &[], &mods)));
		assert!(!matcher.matches(&facts("refunded already", &[], &mods)));
	}

	#[test]
	fn every_set_field_has_to_match() {
		let Ok(matcher) = Matcher::compile(
			&RuleMatch {
				categories: vec!["crash".to_owned()],
				keywords: vec!["sodium".to_owned()],
				first_message_only: true,
				..RuleMatch::default()
			},
			None
		) else {
			panic!("the rule should compile");
		};
		let mods = Mods::default();
		assert!(matcher.matches(&facts("sodium broke", &[], &mods)));
		let mut later = facts("sodium broke", &[], &mods);
		later.first_message = false;
		assert!(!matcher.matches(&later));
		let mut other = facts("sodium broke", &[], &mods);
		other.category = Some("bug");
		assert!(!matcher.matches(&other));
		assert!(!matcher.matches(&facts("iris broke", &[], &mods)));
	}

	#[test]
	fn rules_need_a_condition_and_valid_patterns() {
		assert!(Matcher::compile(&RuleMatch::default(), None).is_err());
		assert!(
			Matcher::compile(
				&RuleMatch {
					log_signatures: vec!["(unclosed".to_owned()],
					..RuleMatch::default()
				},
				None
			)
			.is_err()
		);
	}

	#[test]
	fn log_signatures_scan_attached_logs() {
		let Ok(matcher) = Matcher::compile(
			&RuleMatch {
				log_signatures: vec![r"requires sodium@[\d.]+ or later".to_owned()],
				..RuleMatch::default()
			},
			None
		) else {
			panic!("the rule should compile");
		};
		let mods = Mods::default();
		let logs =
			vec!["[main/ERROR]: Mod iris requires sodium@0.6.0 or later".to_owned()];
		assert!(matcher.matches(&facts("help", &logs, &mods)));
		assert!(!matcher.matches(&facts("help", &[], &mods)));
	}

	#[test]
	fn third_party_rules_only_see_player_added_mods() {
		let summary = json!({
			"mods": { "polyfrost": ["polyplus"], "bundled": ["hotwire"], "player_added": [{ "id": "Voxy" }] }
		});
		let mods = Mods::from_summary(Some(&summary));
		let third_party = RuleSet {
			resolution: Some(SupportResolution::ThirdPartyMod),
			resolution_detail: Some("Hotwire".to_owned()),
			..RuleSet::default()
		};
		let matching = |id: &str| RuleMatch {
			log_mods: vec![id.to_owned()],
			..RuleMatch::default()
		};
		let (Ok(bundled), Ok(added), Ok(plain)) = (
			Matcher::compile(&matching("hotwire"), Some(&third_party)),
			Matcher::compile(&matching("voxy"), Some(&third_party)),
			Matcher::compile(&matching("hotwire"), None)
		) else {
			panic!("the rules should compile");
		};
		assert!(!bundled.matches(&facts("", &[], &mods)));
		assert!(added.matches(&facts("", &[], &mods)));
		assert!(plain.matches(&facts("", &[], &mods)));
		assert!(added.only_player_added(&mods));
		let Ok(no_mods) = Matcher::compile(
			&RuleMatch {
				keywords: vec!["crash".to_owned()],
				..RuleMatch::default()
			},
			Some(&third_party)
		) else {
			panic!("the rule should compile");
		};
		assert!(!no_mods.only_player_added(&mods));
	}

	#[test]
	fn scanning_finds_matches_across_chunks_and_respects_the_budget() {
		let Ok(regex) = RegexSet::new(["needle at the end"]) else {
			panic!("the pattern should compile");
		};
		let mut text = "filler line\n".repeat(100_000);
		text.push_str("needle at the end\n");
		assert!(scan(&regex, &text, Instant::now(), Duration::from_secs(5)));
		let Ok(split) = RegexSet::new([r"alpha\nbeta"]) else {
			panic!("the pattern should compile");
		};
		let mut straddling = "filler line\n".repeat(2730);
		straddling.push_str("alpha\nbeta\n");
		straddling.push_str(&"filler line\n".repeat(10_000));
		assert!(scan(
			&split,
			&straddling,
			Instant::now(),
			Duration::from_secs(5)
		));
		let Some(started) = Instant::now().checked_sub(Duration::from_secs(1)) else {
			return;
		};
		assert!(!scan(&regex, &text, started, Duration::from_millis(50)));
	}

	#[test]
	fn line_anchors_keep_their_meaning_in_later_chunks() {
		let Ok(anchored) = RegexSetBuilder::new([r"^ERROR"]).multi_line(true).build()
		else {
			panic!("the pattern should compile");
		};
		let mut long_line = "a".repeat(28 * 1024);
		long_line.push_str("ERROR");
		long_line.push_str(&"a".repeat(16 * 1024));
		assert!(!scan(
			&anchored,
			&long_line,
			Instant::now(),
			Duration::from_secs(5)
		));
		long_line.push_str("\nERROR here\n");
		assert!(scan(
			&anchored,
			&long_line,
			Instant::now(),
			Duration::from_secs(5)
		));
	}

	#[test]
	fn logs_are_cut_at_two_megabytes() {
		let bytes = vec![b'a'; 3 * 1024 * 1024];
		assert_eq!(log_text(&bytes).len(), 2 * 1024 * 1024);
	}
}
