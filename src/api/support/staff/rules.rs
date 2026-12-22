use std::{
	collections::{HashMap, HashSet},
	sync::Arc,
	time::{Duration, Instant}
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportResolution,
		SupportRuleMode
	},
	support_attachments,
	support_macros,
	support_messages,
	support_projects,
	support_rules
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	prelude::DateTimeWithTimeZone
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};
use tokio::{task::spawn_blocking, time::timeout};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		logs,
		macros::MacroActions,
		rules::{self, Facts, Mods, RuleMatch, RuleSet},
		settings::SupportSettings,
		staff::{
			TicketPath,
			access::{ManageGate, Need, ReadGate, StaffGate, SupportStaff},
			macros::{IdPath, LibraryGate, rendered_for},
			views::{open_json, user_names}
		}
	}
};

const MAX_NAME_CHARS: usize = 100;
const TEST_DAYS: i64 = 30;
const TEST_TICKETS: u64 = 2000;
const TEST_LISTED: usize = 100;
const TEST_LOG_MESSAGES: usize = 200;
const TEST_LOG_ATTEMPTS: usize = TEST_LOG_MESSAGES * 3;
const TEST_TIME: Duration = Duration::from_secs(20);
const LOG_BUDGET_MS: u64 = 50;
const LOW_ACCEPT_RATE: f64 = 0.25;

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RuleView {
	id: Uuid,
	name: String,
	enabled: bool,
	r#match: RuleMatch,
	set: Option<RuleSet>,
	macro_id: Option<Uuid>,
	mode: SupportRuleMode,
	hits: i32,
	accepted: i32,
	low_accept_rate: bool,
	known_conflict: bool,
	resolves: bool,
	resolves_as: Option<SupportResolution>,
	updated_at: DateTimeWithTimeZone,
	updated_by: Option<i32>,
	updated_by_name: Option<String>
}

fn known_conflict(
	mode: SupportRuleMode,
	matching: &RuleMatch,
	set: Option<&RuleSet>
) -> bool {
	mode == SupportRuleMode::AutoReply
		&& !matching.log_mods.is_empty()
		&& set.and_then(|set| set.resolution) == Some(SupportResolution::ThirdPartyMod)
}

fn low_accept_rate(rule: &support_rules::Model) -> bool {
	rule.mode == SupportRuleMode::Suggest
		&& rule.macro_id.is_some()
		&& rule.hits > 0
		&& f64::from(rule.accepted) / f64::from(rule.hits) < LOW_ACCEPT_RATE
}

fn view(rule: support_rules::Model, names: &HashMap<i32, String>) -> RuleView {
	let matching: RuleMatch = from_value(rule.r#match.clone()).unwrap_or_default();
	let set: Option<RuleSet> = rule
		.set
		.as_ref()
		.and_then(|set| from_value(set.clone()).ok());
	let resolves_as = set.as_ref().and_then(|set| set.resolution);
	RuleView {
		low_accept_rate: low_accept_rate(&rule),
		known_conflict: known_conflict(rule.mode, &matching, set.as_ref()),
		resolves: resolves_as.is_some(),
		resolves_as,
		r#match: matching,
		set,
		id: rule.id,
		name: rule.name,
		enabled: rule.enabled,
		macro_id: rule.macro_id,
		mode: rule.mode,
		hits: rule.hits,
		accepted: rule.accepted,
		updated_at: rule.updated_at,
		updated_by_name: rule.updated_by.and_then(|id| names.get(&id).cloned()),
		updated_by: rule.updated_by
	}
}

fn default_enabled() -> bool { true }

fn default_mode() -> SupportRuleMode { SupportRuleMode::Suggest }

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct NewRule {
	name: String,
	#[serde(default = "default_enabled")]
	enabled: bool,
	r#match: RuleMatch,
	set: Option<RuleSet>,
	macro_id: Option<Uuid>,
	#[serde(default = "default_mode")]
	mode: SupportRuleMode
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RuleUpdate {
	name: Option<String>,
	enabled: Option<bool>,
	r#match: Option<RuleMatch>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	set: Option<Option<RuleSet>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	macro_id: Option<Option<Uuid>>,
	mode: Option<SupportRuleMode>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TestBody {
	r#match: RuleMatch,
	set: Option<RuleSet>,
	days: Option<i64>,
	macro_id: Option<Uuid>
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum TestOutcome {
	Matched,
	OtherMacro,
	Missed
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TestTicket {
	id: Uuid,
	number: i64,
	subject: String,
	category: Option<String>,
	created_at: DateTimeWithTimeZone,
	#[serde(skip_serializing_if = "Option::is_none")]
	outcome: Option<TestOutcome>,
	#[serde(skip_serializing_if = "Option::is_none")]
	staff_macro_name: Option<String>
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct TestResult {
	checked: usize,
	with_log: Option<usize>,
	matched: usize,
	staff_sent: Option<usize>,
	missed: Option<usize>,
	inconclusive: usize,
	tickets: Vec<TestTicket>,
	logs_read: usize,
	logs_skipped: usize,
	logs_unread: usize,
	slow_logs: usize,
	slowest_log_ms: Option<u64>,
	slowest_ticket_number: Option<i64>,
	timed_out: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Suggestion {
	rule_id: Uuid,
	rule_name: String,
	macro_id: Uuid,
	macro_name: String,
	content: String,
	resolves: bool,
	resolves_as: Option<SupportResolution>,
	suggested_at: DateTimeWithTimeZone
}

pub(super) fn may_auto(staff: &SupportStaff) -> bool {
	staff.holds(perm::MANAGE_SUPPORT_RULES) || staff.holds(perm::ADMINISTRATOR)
}

fn refuse_auto(staff: &SupportStaff) -> SupportResult<()> {
	if may_auto(staff) {
		Ok(())
	} else {
		Err(SupportError::Forbidden(
			"Only MANAGE_SUPPORT_RULES can change automatic rules"
		))
	}
}

fn check_name(name: &str) -> SupportResult<String> {
	let name = name.trim();
	if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
		return Err(SupportError::invalid(format!(
			"name must be 1 to {MAX_NAME_CHARS} characters"
		)));
	}
	Ok(name.to_owned())
}

async fn validate(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	matching: &RuleMatch,
	set: Option<&RuleSet>,
	macro_id: Option<Uuid>,
	mode: SupportRuleMode
) -> SupportResult<()> {
	rules::compile_matcher(matching.clone(), set.cloned())
		.await?
		.map_err(SupportError::invalid)?;
	rules::check_mode(mode, set, macro_id).map_err(SupportError::invalid)?;
	if let Some(unknown) = matching
		.categories
		.iter()
		.find(|category| !settings.has_category(category.trim()))
	{
		return Err(SupportError::invalid(format!("Unknown category {unknown}")));
	}
	if let Some(set) = set {
		set.check().map_err(SupportError::invalid)?;
		if !set.project_ids.is_empty() {
			let found = SupportProjects::find()
				.filter(support_projects::Column::Id.is_in(set.project_ids.clone()))
				.count(db)
				.await?;
			let unique: HashSet<&Uuid> = set.project_ids.iter().collect();
			if found != unique.len() as u64 {
				return Err(SupportError::invalid("Unknown project in set.project_ids"));
			}
		}
	}
	match macro_id {
		Some(id) =>
			if SupportMacros::find_by_id(id).one(db).await?.is_none() {
				return Err(SupportError::invalid("That macro doesn't exist"));
			},
		None if set.is_none_or(RuleSet::is_empty) => {
			return Err(SupportError::invalid(
				"A rule needs a macro, fields to set, or both"
			));
		}
		None => {}
	}
	Ok(())
}

fn stored_set(set: Option<RuleSet>) -> Option<Value> {
	set.filter(|set| !set.is_empty()).map(|set| json!(set))
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportRules")
		.summary("Rules, with hit and accept counts")
		.description(
			"`low_accept_rate` marks `suggest` rules with under 25% of their \
			 suggestions accepted. `resolves` is true when the rule's `set` carries a \
			 resolution, and `resolves_as` names it: an `auto_reply` rule resolves the \
			 ticket as that when it fires on its own, unless the ticket has unfinished \
			 tracked issues, and a suggestion resolves it when staff send the macro \
			 with its actions. `third_party_mod` only applies when the log shows \
			 player-added mods. Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	_staff: LibraryGate
) -> SupportResult<Json<Vec<RuleView>>> {
	let rules = SupportRules::find()
		.order_by_asc(support_rules::Column::Name)
		.all(&state.database)
		.await?;
	let names = user_names(
		&state.database,
		rules.iter().filter_map(|rule| rule.updated_by)
	)
	.await?;
	Ok(Json(
		rules.into_iter().map(|rule| view(rule, &names)).collect()
	))
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportRule")
		.summary("One rule")
		.description(
			"`resolves` and `resolves_as` say whether firing the rule resolves the \
			 ticket and as what, the same as in the list. Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	_staff: LibraryGate,
	Path(path): Path<IdPath>
) -> SupportResult<Json<RuleView>> {
	let rule = SupportRules::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let names = user_names(&state.database, rule.updated_by).await?;
	Ok(Json(view(rule, &names)))
}

pub(super) fn post_doc(op: TransformOperation) -> TransformOperation {
	op.id("createSupportRule")
		.summary("Add a rule")
		.description(
			"Every field set in `match` must match: `categories` (any), `keywords` \
			 (any, whole word, any case), `log_signatures` (any, regex over the first 2 \
			 MB of each attached log, 50 ms per rule), `log_mods` (all, from the log \
			 summary; only player-added mods when `set.resolution` is \
			 `third_party_mod`) and `first_message_only`. `suggest` shows the macro to \
			 staff; `auto_reply` sends it once per ticket, or suggests it when a person \
			 owns the ticket. `set` takes `priority`, `tags`, `project_ids`, \
			 `requests`, `resolution` and `resolution_detail`; a rule with a \
			 `resolution` answers `resolves: true` with the resolution in \
			 `resolves_as`. Requires `MANAGE_SUPPORT`; `auto_reply` needs \
			 `MANAGE_SUPPORT_RULES`."
		)
		.tag("support")
}

pub(super) async fn post(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Json(body): Json<NewRule>
) -> SupportResult<(StatusCode, Json<RuleView>)> {
	if body.mode == SupportRuleMode::AutoReply {
		refuse_auto(&staff)?;
	}
	let settings = state.settings.get();
	let name = check_name(&body.name)?;
	validate(
		&state.database,
		&settings.support,
		&body.r#match,
		body.set.as_ref(),
		body.macro_id,
		body.mode
	)
	.await?;
	let created = SupportRules::insert(support_rules::ActiveModel {
		id: Set(Uuid::now_v7()),
		name: Set(name),
		enabled: Set(body.enabled),
		r#match: Set(json!(body.r#match)),
		set: Set(stored_set(body.set)),
		macro_id: Set(body.macro_id),
		mode: Set(body.mode),
		hits: Set(0),
		accepted: Set(0),
		updated_at: Set(Utc::now().fixed_offset()),
		updated_by: Set(Some(staff.user.id))
	})
	.exec_with_returning(&state.database)
	.await?;
	let names = user_names(&state.database, created.updated_by).await?;
	Ok((StatusCode::CREATED, Json(view(created, &names))))
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportRule")
		.summary("Change a rule")
		.description(
			"Send only the fields that change; `set` and `macro_id` take null to clear. \
			 Changing a rule that is or becomes `auto_reply` needs \
			 `MANAGE_SUPPORT_RULES`. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>,
	Json(body): Json<RuleUpdate>
) -> SupportResult<Json<RuleView>> {
	let settings = state.settings.get();
	let rule = SupportRules::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let mode = body.mode.unwrap_or(rule.mode);
	if rule.mode == SupportRuleMode::AutoReply || mode == SupportRuleMode::AutoReply {
		refuse_auto(&staff)?;
	}
	let matching = match body.r#match {
		Some(matching) => matching,
		None => from_value(rule.r#match.clone()).unwrap_or_default()
	};
	let set = match body.set {
		Some(set) => set,
		None => rule
			.set
			.as_ref()
			.and_then(|set| from_value(set.clone()).ok())
	};
	let macro_id = body.macro_id.unwrap_or(rule.macro_id);
	validate(
		&state.database,
		&settings.support,
		&matching,
		set.as_ref(),
		macro_id,
		mode
	)
	.await?;
	let mut active: support_rules::ActiveModel = rule.into();
	if let Some(name) = &body.name {
		active.name = Set(check_name(name)?);
	}
	if let Some(enabled) = body.enabled {
		active.enabled = Set(enabled);
	}
	active.r#match = Set(json!(matching));
	active.set = Set(stored_set(set));
	active.macro_id = Set(macro_id);
	active.mode = Set(mode);
	active.updated_at = Set(Utc::now().fixed_offset());
	active.updated_by = Set(Some(staff.user.id));
	let updated = active.update(&state.database).await?;
	let names = user_names(&state.database, updated.updated_by).await?;
	Ok(Json(view(updated, &names)))
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportRule")
		.summary("Delete a rule")
		.description(
			"Deleting an `auto_reply` rule needs `MANAGE_SUPPORT_RULES`. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>
) -> SupportResult<StatusCode> {
	let rule = SupportRules::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	if rule.mode == SupportRuleMode::AutoReply {
		refuse_auto(&staff)?;
	}
	SupportRules::delete_by_id(rule.id)
		.exec(&state.database)
		.await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn test_doc(op: TransformOperation) -> TransformOperation {
	op.id("testSupportRule")
		.summary("Run a rule over recent tickets")
		.description(
			"Checks the contact messages of up to 2,000 tickets from the last `days` \
			 days (1 to 30, 30 by default), newest first. `checked` counts the tickets \
			 checked. When the rule reads logs, `with_log` counts the checked tickets \
			 in the rule's categories that have a log to check (a stored log or a \
			 Discord file on a contact message for `log_signatures`, otherwise a log \
			 summary for `log_mods`); it's null otherwise. With an optional `macro_id`, \
			 `staff_sent` counts matched tickets where staff sent that macro in a \
			 public reply and `missed` counts checked tickets the rule didn't match \
			 where staff sent it; both are null without `macro_id`. `tickets` lists \
			 up to 100, newest first: matched ones and, with `macro_id`, missed ones, \
			 each with an `outcome` (`matched` when staff sent the macro, \
			 `other_macro` when they didn't, `missed`) and `staff_macro_name` (that \
			 macro, else the last macro staff sent, absent when none). Logs are only \
			 read for messages that meet the rule's other conditions, for at most \
			 200 messages (`logs_read`, the rest `logs_skipped`), from storage or, \
			 for files kept on Discord, from the file's current link. `inconclusive` \
			 counts checked tickets left undecided because a log was skipped or unreadable; \
			 they aren't counted in `matched`, `staff_sent` or `missed`. The test \
			 never refreshes a link, so `logs_unread` counts log files it couldn't \
			 read, such as Discord files whose link expired. The run stops after 20 \
			 seconds, log reads included (`timed_out`), and a ticket cut off \
			 partway isn't counted. `slow_logs` counts log checks over the 50 ms budget; \
			 `slowest_log_ms` and `slowest_ticket_number` name the slowest one. \
			 Nothing is changed and hit counts don't move. Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn test(
	State(state): State<ApiState>,
	StaffGate(staff): LibraryGate,
	Json(body): Json<TestBody>
) -> SupportResult<Json<TestResult>> {
	let days = body.days.unwrap_or(TEST_DAYS);
	if !(1..=TEST_DAYS).contains(&days) {
		return Err(SupportError::invalid(format!(
			"days must be between 1 and {TEST_DAYS}"
		)));
	}
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let matcher = Arc::new(
		rules::compile_matcher(body.r#match, body.set)
			.await?
			.map_err(SupportError::invalid)?
	);
	let scope = staff
		.list_scope(db)
		.await?
		.ok_or(SupportError::Forbidden("You can't see support tickets"))?;
	let since = (Utc::now() - TimeDelta::days(days)).fixed_offset();
	let tickets = rules::sample_tickets(db, since, TEST_TICKETS, scope).await?;
	let ids: Vec<Uuid> = tickets.iter().map(|ticket| ticket.id).collect();
	let mut by_ticket: HashMap<Uuid, Vec<support_messages::Model>> = HashMap::new();
	for message in SupportMessages::find()
		.filter(support_messages::Column::TicketId.is_in(ids.clone()))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null())
		.order_by_asc(support_messages::Column::Id)
		.all(db)
		.await?
	{
		by_ticket
			.entry(message.ticket_id)
			.or_default()
			.push(message);
	}
	let mut sent: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
	let mut macro_names: HashMap<Uuid, String> = HashMap::new();
	if body.macro_id.is_some() {
		for (ticket_id, macro_id) in SupportMessages::find()
			.select_only()
			.column(support_messages::Column::TicketId)
			.column(support_messages::Column::MacroId)
			.filter(support_messages::Column::TicketId.is_in(ids))
			.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Staff))
			.filter(support_messages::Column::Internal.eq(false))
			.filter(support_messages::Column::MacroId.is_not_null())
			.order_by_asc(support_messages::Column::Id)
			.into_tuple::<(Uuid, Uuid)>()
			.all(db)
			.await?
		{
			sent.entry(ticket_id).or_default().push(macro_id);
		}
		let used: HashSet<Uuid> = sent.values().flatten().copied().collect();
		if !used.is_empty() {
			macro_names = SupportMacros::find()
				.filter(support_macros::Column::Id.is_in(used))
				.all(db)
				.await?
				.into_iter()
				.map(|found| (found.id, found.name))
				.collect();
		}
	}
	let with_logs: HashSet<i64> = if matcher.needs_logs() {
		let message_ids: Vec<i64> = by_ticket
			.values()
			.flatten()
			.map(|message| message.id)
			.collect();
		SupportAttachments::find()
			.select_only()
			.column(support_attachments::Column::MessageId)
			.filter(support_attachments::Column::MessageId.is_in(message_ids))
			.filter(rules::scannable())
			.filter(support_attachments::Column::GoneAt.is_null())
			.filter(
				Condition::any()
					.add(
						Condition::all()
							.add(
								support_attachments::Column::Storage
									.eq(SupportAttachmentStorage::Stored)
							)
							.add(support_attachments::Column::S3Key.is_not_null())
					)
					.add(
						support_attachments::Column::Storage
							.eq(SupportAttachmentStorage::DiscordRef)
					)
			)
			.into_tuple::<i64>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	} else {
		HashSet::new()
	};

	let started = Instant::now();
	let mut result = TestResult::default();
	if matcher.needs_logs() || matcher.reads_log_mods() {
		result.with_log = Some(0);
	}
	if body.macro_id.is_some() {
		result.staff_sent = Some(0);
		result.missed = Some(0);
	}
	let deadline = started + TEST_TIME;
	let mut attempts = 0;
	'tickets: for ticket in tickets {
		if started.elapsed() > TEST_TIME {
			result.timed_out = true;
			break;
		}
		let messages = by_ticket.remove(&ticket.id).unwrap_or_default();
		let summary = open_json(cipher, ticket.log_summary.clone())?;
		let has_log = matcher.allows_category(ticket.category.as_deref())
			&& if matcher.needs_logs() {
				messages.iter().any(|message| with_logs.contains(&message.id))
			} else {
				summary.is_some()
			};
		let mods = Mods::from_summary(summary.as_ref());
		let mut hit = false;
		let mut skipped = false;
		for (index, message) in messages.iter().enumerate() {
			let text = cipher.decrypt(&message.content)?;
			let facts = Facts {
				category: ticket.category.as_deref(),
				text: &text,
				first_message: index == 0,
				logs: &[],
				mods: &mods
			};
			if !matcher.matches_without_logs(&facts) {
				continue;
			}
			if !matcher.needs_logs() {
				hit = true;
				break;
			}
			if !with_logs.contains(&message.id) {
				continue;
			}
			if result.logs_read >= TEST_LOG_MESSAGES || attempts >= TEST_LOG_ATTEMPTS {
				result.logs_skipped += 1;
				skipped = true;
				continue;
			}
			let Ok(peeked) = timeout(
				deadline.saturating_duration_since(Instant::now()),
				logs::peek(&state, message.id)
			)
			.await
			else {
				result.timed_out = true;
				break 'tickets;
			};
			let peeked = peeked?;
			attempts += 1;
			if !peeked.texts.is_empty() {
				result.logs_read += 1;
			}
			result.logs_unread += peeked.unread;
			if peeked.unread > 0 {
				skipped = true;
			}
			let matcher = matcher.clone();
			let timed = Instant::now();
			let matched = spawn_blocking(move || matcher.matches_logs(&peeked.texts))
				.await
				.map_err(|error| SupportError::internal(error.to_string()))?;
			let took = u64::try_from(timed.elapsed().as_millis()).unwrap_or(u64::MAX);
			if took > LOG_BUDGET_MS {
				result.slow_logs += 1;
			}
			if result.slowest_log_ms.is_none_or(|slowest| took > slowest) {
				result.slowest_log_ms = Some(took);
				result.slowest_ticket_number = Some(ticket.number);
			}
			if matched {
				hit = true;
				break;
			}
		}
		result.checked += 1;
		if has_log && let Some(count) = result.with_log.as_mut() {
			*count += 1;
		}
		if skipped && !hit {
			result.inconclusive += 1;
			continue;
		}
		let (outcome, staff_macro) = match body.macro_id {
			Some(tested) => {
				let ticket_sent = sent.get(&ticket.id);
				let sent_tested =
					ticket_sent.is_some_and(|ids| ids.contains(&tested));
				let staff_macro = if sent_tested {
					Some(tested)
				} else {
					ticket_sent.and_then(|ids| ids.last().copied())
				};
				let outcome = match (hit, sent_tested) {
					(true, true) => Some(TestOutcome::Matched),
					(true, false) => Some(TestOutcome::OtherMacro),
					(false, true) => Some(TestOutcome::Missed),
					(false, false) => None
				};
				(outcome, staff_macro)
			}
			None => (hit.then_some(TestOutcome::Matched), None)
		};
		let Some(outcome) = outcome else {
			continue;
		};
		match outcome {
			TestOutcome::Matched => {
				result.matched += 1;
				if let Some(count) = result.staff_sent.as_mut() {
					*count += 1;
				}
			}
			TestOutcome::OtherMacro => result.matched += 1,
			TestOutcome::Missed => {
				if let Some(count) = result.missed.as_mut() {
					*count += 1;
				}
			}
		}
		if result.tickets.len() < TEST_LISTED {
			result.tickets.push(TestTicket {
				id: ticket.id,
				number: ticket.number,
				subject: ticket.subject,
				category: ticket.category,
				created_at: ticket.created_at,
				outcome: body.macro_id.map(|_| outcome),
				staff_macro_name: staff_macro
					.and_then(|id| macro_names.get(&id).cloned())
			});
		}
	}
	if started.elapsed() > TEST_TIME {
		result.timed_out = true;
	}
	Ok(Json(result))
}

pub(super) fn suggestions_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportSuggestions")
		.summary("Macros the rules suggest for a ticket")
		.description(
			"Suggestions from `suggest` rules, and from `auto_reply` rules on a ticket \
			 a person owns, that haven't been sent yet. `content` is the macro filled \
			 in for this ticket. Sending a reply with the suggestion's `macro_id` \
			 counts it as accepted. `resolves` is true when sending it with its \
			 actions resolves the ticket, and `resolves_as` names the resolution: \
			 the rule's own when it has one, otherwise the macro's. Requires read \
			 access to the ticket."
		)
		.tag("support")
}

pub(super) async fn suggestions(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<Vec<Suggestion>>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let ticket = SupportTickets::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Read).await?;
	let mut out = Vec::new();
	for pending in rules::pending_suggestions(db, ticket.id).await? {
		let (Some(rule), Some(found)) = (
			SupportRules::find_by_id(pending.rule_id).one(db).await?,
			SupportMacros::find_by_id(pending.macro_id).one(db).await?
		) else {
			continue;
		};
		let resolves_as = rules::accepted_resolution(&rule)
			.map(|(resolution, _)| resolution)
			.or(MacroActions::read(&found.actions).resolution);
		out.push(Suggestion {
			resolves: resolves_as.is_some(),
			resolves_as,
			rule_id: rule.id,
			rule_name: rule.name,
			macro_id: found.id,
			macro_name: found.name.clone(),
			content: rendered_for(db, cipher, &found, &ticket).await?,
			suggested_at: pending.created_at
		});
	}
	Ok(Json(out))
}

#[cfg(test)]
mod tests {
	use chrono::Utc;
	use entities::{sea_orm_active_enums::SupportRuleMode, support_rules};
	use serde_json::json;
	use uuid::Uuid;

	use super::low_accept_rate;

	#[test]
	fn low_accept_rate_is_under_a_quarter_of_suggestions() {
		let mut rule = support_rules::Model {
			id: Uuid::now_v7(),
			name: "Sodium".to_owned(),
			enabled: true,
			r#match: json!({ "keywords": ["sodium"] }),
			set: None,
			macro_id: Some(Uuid::now_v7()),
			mode: SupportRuleMode::Suggest,
			hits: 8,
			accepted: 1,
			updated_at: Utc::now().fixed_offset(),
			updated_by: None
		};
		assert!(low_accept_rate(&rule));
		rule.accepted = 2;
		assert!(!low_accept_rate(&rule));
		rule.accepted = 0;
		rule.mode = SupportRuleMode::AutoReply;
		assert!(!low_accept_rate(&rule));
	}
}
