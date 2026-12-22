use std::collections::{HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{Json, extract::State};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::SupportEvents,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportIssueState,
		SupportResolution,
		SupportTicketStatus
	},
	support_events,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveEnum,
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	Set,
	Statement,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::{
				AgentCaller,
				turns::{gathering_only, hold_turn},
				update::{check_issue_resolution, release_target}
			},
			events,
			guardrails::{self, Problem},
			redaction,
			settings::SupportAgentSettings,
			snooze::{self, SnoozeRelease},
			staff::tickets::{
				check_staff_resolution,
				detail_for,
				has_filed_issue,
				validate_resolution
			}
		}
	},
	utils::encryption::MessageCipher
};

const MAX_KEY_CHARS: usize = 80;
const MAX_TITLE_CHARS: usize = 200;
const MAX_PER_TICKET: usize = 20;
const EVENT_KIND: &str = "tracked_issue";
pub(in crate::api) const WAKE_OPEN: &str = "tracked_open";
const SELECT: &str =
	"SELECT t.id, t.key, t.title, t.state, t.resolution::text AS resolution, \
	 t.resolution_detail, t.issue_id, t.snooze_release, t.created_at, t.updated_at, \
	 t.done_at, i.repo, i.number, i.url, i.state::text AS issue_state FROM \
	 support_tracked_issues t LEFT JOIN support_ticket_issues l ON l.ticket_id = \
	 t.ticket_id AND l.issue_id = t.issue_id LEFT JOIN support_issues i ON i.id = \
	 l.issue_id AND i.gone_at IS NULL WHERE t.ticket_id = $1 ORDER BY t.id";
const UPSERT: &str =
	"INSERT INTO support_tracked_issues (ticket_id, key, title, state, resolution, \
	 resolution_detail, issue_id, snooze_release, done_at) VALUES ($1, $2, $3, $4, \
	 CAST($5 AS support_resolution), $6, $7, $8, $9) ON CONFLICT (ticket_id, key) DO \
	 UPDATE SET title = COALESCE(EXCLUDED.title, support_tracked_issues.title), state = \
	 EXCLUDED.state, resolution = EXCLUDED.resolution, resolution_detail = \
	 EXCLUDED.resolution_detail, issue_id = EXCLUDED.issue_id, snooze_release = \
	 EXCLUDED.snooze_release, done_at = EXCLUDED.done_at, updated_at = now()";
const ATTACH: &str = "INSERT INTO support_tracked_issues (ticket_id, key, issue_id) \
                      SELECT $1, $2, $3 WHERE EXISTS (SELECT 1 FROM \
                      support_tracked_issues WHERE ticket_id = $1 AND key = $2) OR \
                      (SELECT count(*) FROM support_tracked_issues WHERE ticket_id = \
                      $1) < $4 ON CONFLICT (ticket_id, key) DO UPDATE SET issue_id = \
                      EXCLUDED.issue_id, updated_at = now()";
const UNFINISHED: &str = "SELECT key, state, snooze_release IS NOT NULL AS release FROM \
                          support_tracked_issues WHERE ticket_id = $1 AND state <> \
                          'done' ORDER BY id";
const LINKED: &str = "SELECT i.id FROM support_ticket_issues l JOIN support_issues i ON \
                      i.id = l.issue_id WHERE l.ticket_id = $1 AND lower(i.repo) = \
                      lower($2) AND i.number = $3";
const FINISH_ALL: &str = "UPDATE support_tracked_issues SET state = 'done', resolution \
                          = CAST($2 AS support_resolution), resolution_detail = $3, \
                          snooze_release = NULL, done_at = now(), updated_at = now() \
                          WHERE ticket_id = $1 AND state <> 'done' RETURNING key";
const REPLY_WAITING: &str = "SELECT ticket_id AS id FROM support_messages WHERE \
                             ticket_id = $1 AND author_kind = 'agent' AND deleted_at IS \
                             NULL AND (delivery = 'held' OR (draft_state = 'pending' \
                             AND delivery <> 'dropped')) LIMIT 1";
const RELEASE_WAITS: &str =
	"SELECT t.id, t.ticket_id, t.snooze_release FROM support_tracked_issues t JOIN \
	 support_tickets k ON k.id = t.ticket_id WHERE t.state = 'waiting_release' AND \
	 t.snooze_release->>'project_id' = $1 AND k.status NOT IN ('resolved', 'closed') \
	 AND ($2::uuid IS NULL OR EXISTS (SELECT 1 FROM support_ticket_issues l WHERE \
	 l.ticket_id = t.ticket_id AND l.issue_id = t.issue_id AND l.issue_id = $2))";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum TrackedState {
	Open,
	WaitingPlayer,
	WaitingRelease,
	Done
}

impl TrackedState {
	fn as_str(self) -> &'static str {
		match self {
			Self::Open => "open",
			Self::WaitingPlayer => "waiting_player",
			Self::WaitingRelease => "waiting_release",
			Self::Done => "done"
		}
	}

	fn parse(text: &str) -> Self {
		match text {
			"waiting_player" => Self::WaitingPlayer,
			"waiting_release" => Self::WaitingRelease,
			"done" => Self::Done,
			_ => Self::Open
		}
	}
}

#[derive(Debug, FromQueryResult)]
struct Row {
	id: i64,
	key: String,
	title: Option<String>,
	state: String,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	issue_id: Option<Uuid>,
	snooze_release: Option<Value>,
	created_at: DateTime<FixedOffset>,
	updated_at: DateTime<FixedOffset>,
	done_at: Option<DateTime<FixedOffset>>,
	repo: Option<String>,
	number: Option<i32>,
	url: Option<String>,
	issue_state: Option<String>
}

impl Row {
	fn state(&self) -> TrackedState { TrackedState::parse(&self.state) }

	fn release(&self) -> Option<SnoozeRelease> {
		self.snooze_release
			.clone()
			.and_then(|value| from_value(value).ok())
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct TrackedLink {
	issue_id: Uuid,
	repo: String,
	number: Option<i32>,
	url: Option<String>,
	state: Option<SupportIssueState>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct TrackedIssue {
	key: String,
	title: Option<String>,
	state: TrackedState,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	issue: Option<TrackedLink>,
	snooze_release: Option<SnoozeRelease>,
	created_at: DateTime<FixedOffset>,
	updated_at: DateTime<FixedOffset>,
	done_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::api) struct IssueRef {
	repo: String,
	number: i32
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(in crate::api) struct TrackedFields {
	title: Option<String>,
	state: Option<TrackedState>,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	snooze_release: Option<SnoozeRelease>,
	issue_ref: Option<IssueRef>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TrackedChange {
	key: String,
	#[serde(flatten)]
	fields: TrackedFields
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TrackedUpsert {
	ticket_id: Uuid,
	turn_id: Uuid,
	issues: Vec<TrackedChange>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct TrackedList {
	pub(in crate::api) tracked_issues: Vec<TrackedIssue>
}

#[derive(Debug, Clone, Copy)]
pub(in crate::api) enum Actor {
	Agent(Uuid),
	Staff(i32)
}

impl Actor {
	fn user(self) -> Option<i32> {
		match self {
			Self::Agent(_) => None,
			Self::Staff(id) => Some(id)
		}
	}

	fn stamp(self, mut data: Value) -> Value {
		match self {
			Self::Agent(run_id) => {
				data["by"] = json!("agent");
				data["run_id"] = json!(run_id);
			}
			Self::Staff(_) => data["by"] = json!("staff")
		}
		data
	}
}

pub(in crate::api) struct Cleaned<'a> {
	key: String,
	title: Option<String>,
	detail: Option<String>,
	fields: &'a TrackedFields
}

#[derive(Debug, FromQueryResult)]
struct Unfinished {
	key: String,
	state: String,
	release: bool
}

pub(in crate::api) struct Open {
	pub(in crate::api) open: Vec<String>,
	pub(in crate::api) not_done: Vec<String>,
	pub(in crate::api) release_wait: bool,
	pub(in crate::api) release_only: bool
}

impl Open {
	/// An issue is `open` or every unfinished one waits on a release, so the
	/// ticket isn't waiting on the player and can't go `pending`.
	pub(in crate::api) fn owes_work(&self) -> bool {
		!self.open.is_empty() || self.release_only
	}
}

#[derive(Debug, FromQueryResult)]
struct IdRow {
	id: Uuid
}

#[derive(Debug, FromQueryResult)]
struct WaitRow {
	id: i64,
	ticket_id: Uuid,
	snooze_release: Value
}

pub(in crate::api) fn clean_key(raw: &str) -> SupportResult<String> {
	let key = raw
		.split_whitespace()
		.collect::<Vec<_>>()
		.join("-")
		.to_lowercase();
	if key.is_empty() {
		return Err(SupportError::invalid("key can't be empty"));
	}
	// Some secrets only match in their original case.
	if redaction::redact(raw) != raw {
		return Err(SupportError::invalid(
			"key can't hold personal data such as an IP address or a token"
		));
	}
	if key.chars().count() > MAX_KEY_CHARS {
		return Err(SupportError::unprocessable(
			"too_long",
			"key can be at most 80 characters"
		));
	}
	if !key
		.chars()
		.all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
	{
		return Err(SupportError::invalid(
			"key is a short slug of letters, digits, '-', '_' and '.'"
		));
	}
	Ok(key)
}

fn clean_text(raw: Option<&str>, name: &str) -> SupportResult<Option<String>> {
	let Some(raw) = raw else {
		return Ok(None);
	};
	let text = redaction::redact(raw.trim()).trim().to_owned();
	if text.chars().count() > MAX_TITLE_CHARS {
		return Err(SupportError::unprocessable(
			"too_long",
			format!("{name} can be at most 200 characters")
		));
	}
	Ok(Some(text).filter(|text| !text.is_empty()))
}

pub(in crate::api) fn clean<'a>(
	key: &str,
	fields: &'a TrackedFields,
	agent: Option<&SupportAgentSettings>
) -> SupportResult<Cleaned<'a>> {
	let key = clean_key(key)?;
	let title = clean_text(fields.title.as_deref(), "title")?;
	let detail = clean_text(fields.resolution_detail.as_deref(), "resolution_detail")?;
	if let Some(agent) = agent {
		if let Some(resolution) = fields.resolution {
			check_issue_resolution(resolution)?;
		}
		for text in title.iter().chain(&detail) {
			match guardrails::check_agent_text(text, agent) {
				Ok(()) | Err(Problem::Money) => {}
				Err(problem) =>
					return Err(SupportError::unprocessable(
						problem.code(),
						"Tracked issues can't hold mentions, invites or requests for \
						 secrets"
					)),
			}
		}
	}
	Ok(Cleaned {
		key,
		title,
		detail,
		fields
	})
}

async fn rows(db: &impl ConnectionTrait, ticket_id: Uuid) -> Result<Vec<Row>, DbErr> {
	Row::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		SELECT,
		[ticket_id.into()]
	))
	.all(db)
	.await
}

fn view(cipher: &MessageCipher, row: Row) -> SupportResult<TrackedIssue> {
	let issue = match (row.issue_id, row.repo) {
		(Some(issue_id), Some(repo)) => Some(TrackedLink {
			issue_id,
			repo,
			number: row.number,
			url: row.url,
			state: row.issue_state.as_deref().and_then(|state| {
				SupportIssueState::try_from_value(&state.to_owned()).ok()
			})
		}),
		_ => None
	};
	Ok(TrackedIssue {
		title: row
			.title
			.as_deref()
			.map(|title| cipher.decrypt(title))
			.transpose()?,
		key: row.key,
		state: TrackedState::parse(&row.state),
		resolution: row.resolution,
		resolution_detail: row.resolution_detail,
		issue,
		snooze_release: row.snooze_release.and_then(|value| from_value(value).ok()),
		created_at: row.created_at,
		updated_at: row.updated_at,
		done_at: row.done_at
	})
}

pub(in crate::api) async fn of_ticket(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid
) -> SupportResult<Vec<TrackedIssue>> {
	rows(db, ticket_id)
		.await?
		.into_iter()
		.map(|row| view(cipher, row))
		.collect()
}

/// One line per tracked issue for the audit prompt.
pub(super) async fn summary(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid
) -> SupportResult<String> {
	Ok(of_ticket(db, cipher, ticket_id)
		.await?
		.iter()
		.map(|issue| {
			format!(
				"- {}: {} {}\n",
				issue.key,
				issue.state.as_str(),
				issue.title.as_deref().unwrap_or_default()
			)
		})
		.collect())
}

pub(in crate::api) async fn unfinished(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Open, DbErr> {
	let found = Unfinished::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		UNFINISHED,
		[ticket_id.into()]
	))
	.all(db)
	.await?;
	Ok(Open {
		open: found
			.iter()
			.filter(|row| TrackedState::parse(&row.state) == TrackedState::Open)
			.map(|row| row.key.clone())
			.collect(),
		release_wait: found.iter().any(|row| row.release),
		release_only: !found.is_empty() && found.iter().all(|row| row.release),
		not_done: found.into_iter().map(|row| row.key).collect()
	})
}

fn must_be_done(key: &str) -> SupportError {
	SupportError::conflict(
		"resolved",
		format!("The ticket is resolved, so tracked issue {key} must be done")
	)
}

#[derive(Debug)]
pub(in crate::api) struct Reconciled {
	pub(in crate::api) ticket: support_tickets::Model,
	/// The ticket reopened, so the player has to be told.
	pub(in crate::api) moved: bool,
	pub(in crate::api) wake: Option<&'static str>
}

impl Reconciled {
	pub(in crate::api) fn unchanged(ticket: support_tickets::Model) -> Self {
		Self {
			ticket,
			moved: false,
			wake: None
		}
	}
}

/// Reopens and wakes a ticket whose tracked issues need work, after one of them
/// changed. Nothing here moves a ticket to `pending` or `on_hold`. Run it under
/// the ticket lock before commit, then pass the result to `snooze::wake_after`.
///
/// A resolved or closed ticket refuses unfinished issues, since resolving
/// finishes them all. An `open` issue wakes an agent-owned ticket with `wake`
/// whatever its status, and reopens a `pending` or `on_hold` ticket, ending
/// any ticket-level snooze; a ticket in an incident stays on hold, and one in a
/// Solved check stays `pending`. The wake is
/// stored as an event so the work queue sees it after a reconnect. Pass `None`
/// while the agent is mid-turn on the ticket, so its own change doesn't wake it
/// again.
pub(in crate::api) async fn reconcile(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	wake: Option<&'static str>
) -> SupportResult<Reconciled> {
	let left = unfinished(db, ticket.id).await?;
	if matches!(
		ticket.status,
		SupportTicketStatus::Resolved | SupportTicketStatus::Closed
	) && let Some(key) = left.not_done.first()
	{
		return Err(must_be_done(key));
	}
	let checking = ticket.solve_check.is_some();
	Ok(reopen(db, ticket, actor, &left.open, checking, wake).await?)
}

async fn reopen(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	open: &[String],
	checking: bool,
	wake: Option<&'static str>
) -> Result<Reconciled, DbErr> {
	if open.is_empty() {
		return Ok(Reconciled::unchanged(ticket));
	}
	let wake = wake.filter(|_| ticket.assignment == Some(SupportAssignment::Agent));
	let moved = match ticket.status {
		SupportTicketStatus::OnHold => ticket.incident_id.is_none(),
		SupportTicketStatus::Pending => !checking,
		_ => false
	};
	let ticket = if moved {
		let previous = ticket.status;
		let snoozed = ticket.snoozed_until.is_some() || ticket.snooze_release.is_some();
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.status = Set(SupportTicketStatus::Open);
		active.pending_since = Set(None);
		active.reminded_at = Set(None);
		active.greeting_hold_at = Set(None);
		active.snoozed_until = Set(None);
		active.snooze_release = Set(None);
		active.updated_at = Set(Utc::now().fixed_offset());
		let ticket = active.update(db).await?;
		if snoozed {
			events::write(
				db,
				ticket.id,
				actor,
				snooze::EVENT_KIND,
				json!({ "action": "ended", "reason": WAKE_OPEN })
			)
			.await?;
		}
		events::write(
			db,
			ticket.id,
			actor,
			"status",
			json!({
				"from": previous,
				"to": SupportTicketStatus::Open,
				"reason": WAKE_OPEN,
				"keys": open,
			})
		)
		.await?;
		ticket
	} else {
		ticket
	};
	if let Some(wake) = wake {
		events::write(
			db,
			ticket.id,
			actor,
			EVENT_KIND,
			json!({ "action": "woke", "keys": open, "wake": wake })
		)
		.await?;
	}
	Ok(Reconciled {
		ticket,
		moved,
		wake
	})
}

#[derive(Debug, FromQueryResult)]
struct KeyRow {
	key: String
}

/// Marks every unfinished tracked issue done with the ticket's resolution. Runs
/// whenever a ticket is resolved or closed, so neither holds open work.
pub(in crate::api) async fn finish_all(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	resolution: SupportResolution,
	detail: Option<String>,
	actor: Option<i32>,
	reason: &str
) -> Result<(), DbErr> {
	let keys: Vec<String> = KeyRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		FINISH_ALL,
		[
			ticket_id.into(),
			resolution.to_value().into(),
			detail.into()
		]
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| row.key)
	.collect();
	if keys.is_empty() {
		return Ok(());
	}
	events::write(
		db,
		ticket_id,
		actor,
		EVENT_KIND,
		json!({
			"action": "finished",
			"keys": keys,
			"resolution": resolution,
			"reason": reason,
		})
	)
	.await?;
	Ok(())
}

/// Attaches `issue_id` to the tracked issue `key`, creating it `open` when new,
/// then reconciles the ticket. The agent is mid-turn, so nothing wakes.
pub(in crate::api) async fn attach(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	key: &str,
	issue_id: Uuid
) -> SupportResult<Reconciled> {
	let attached = db
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			ATTACH,
			[
				ticket.id.into(),
				key.into(),
				issue_id.into(),
				(MAX_PER_TICKET as i64).into()
			]
		))
		.await?
		.rows_affected();
	if attached == 0 {
		return Err(too_many());
	}
	reconcile(db, ticket, None, None).await
}

/// Keeps a ticket from resolving by itself while work is owed, and gives the
/// ticket back when none is. Owed are the `open` and `waiting_release` issues,
/// and an agent reply that hasn't gone out: the player can't have answered it,
/// and the issues it covers can already be `done`. A `waiting_player` issue is
/// owed too, unless the player's own `silence` is what resolves the ticket.
///
/// The kept ticket reopens for an `open` issue unless it's snoozed, and stays
/// as it is otherwise.
pub(in crate::api::support) async fn keep_owed(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	silence: bool
) -> Result<Result<Reconciled, support_tickets::Model>, DbErr> {
	let left = unfinished(db, ticket.id).await?;
	let owed = if silence {
		!left.open.is_empty() || left.release_wait
	} else {
		!left.not_done.is_empty()
	};
	let reply_waits = ticket.assignment == Some(SupportAssignment::Agent)
		&& reply_waits(db, ticket.id).await?;
	if !owed && !reply_waits {
		return Ok(Err(ticket));
	}
	if ticket.snoozed_until.is_some() || ticket.snooze_release.is_some() {
		return Ok(Ok(Reconciled::unchanged(ticket)));
	}
	// A Solved check that ran out no longer holds the ticket.
	let checking = !silence && ticket.solve_check.is_some();
	reopen(db, ticket, actor, &left.open, checking, Some(WAKE_OPEN))
		.await
		.map(Ok)
}

pub(super) async fn reply_waits(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(IdRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		REPLY_WAITING,
		[ticket_id.into()]
	))
	.one(db)
	.await?
	.is_some())
}

/// Whether the ticket ever had a tracked issue, also when they are all deleted.
pub(super) async fn ever_tracked(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(EVENT_KIND))
		.count(db)
		.await?
		> 0)
}

/// Takes `issue_id` off the ticket's tracked issues when the two are unlinked.
/// Run it under the ticket lock.
pub(in crate::api) async fn clear_issue(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	issue_id: Uuid
) -> Result<(), DbErr> {
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"UPDATE support_tracked_issues SET issue_id = NULL, updated_at = now() WHERE \
		 ticket_id = $1 AND issue_id = $2",
		[ticket_id.into(), issue_id.into()]
	))
	.await?;
	Ok(())
}

fn too_many() -> SupportError {
	SupportError::unprocessable("too_many", "A ticket tracks at most 20 issues")
}

pub(in crate::api) async fn release_waits(
	db: &impl ConnectionTrait,
	project_id: Uuid,
	issue_id: Option<Uuid>
) -> Result<Vec<(i64, Uuid, SnoozeRelease)>, DbErr> {
	Ok(WaitRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		RELEASE_WAITS,
		[project_id.to_string().into(), issue_id.into()]
	))
	.all(db)
	.await?
	.into_iter()
	.filter_map(|row| {
		from_value(row.snooze_release)
			.ok()
			.map(|release| (row.id, row.ticket_id, release))
	})
	.collect())
}

#[derive(Debug, FromQueryResult)]
struct Locked {
	key: String,
	snooze_release: Option<Value>
}

/// `issue_id` limits it to a wait that is still for that linked issue.
pub(in crate::api) async fn reopen_on_release(
	db: &impl ConnectionTrait,
	id: i64,
	ticket_id: Uuid,
	expected: &SnoozeRelease,
	issue_id: Option<Uuid>
) -> Result<Option<(String, SnoozeRelease)>, DbErr> {
	let Some(locked) = Locked::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT t.key, t.snooze_release FROM support_tracked_issues t WHERE t.id = $1 \
		 AND t.ticket_id = $2 AND t.state = 'waiting_release' AND ($3::uuid IS NULL OR \
		 EXISTS (SELECT 1 FROM support_ticket_issues l WHERE l.ticket_id = t.ticket_id \
		 AND l.issue_id = t.issue_id AND l.issue_id = $3)) FOR UPDATE OF t",
		[id.into(), ticket_id.into(), issue_id.into()]
	))
	.one(db)
	.await?
	else {
		return Ok(None);
	};
	let current: Option<SnoozeRelease> = locked
		.snooze_release
		.and_then(|value| from_value(value).ok());
	let Some(release) = current.filter(|current| current == expected) else {
		return Ok(None);
	};
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"UPDATE support_tracked_issues SET state = 'open', snooze_release = NULL, \
		 updated_at = now() WHERE id = $1",
		[id.into()]
	))
	.await?;
	Ok(Some((locked.key, release)))
}

async fn linked_issue(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	issue: &IssueRef
) -> SupportResult<Uuid> {
	IdRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		LINKED,
		[
			ticket_id.into(),
			issue.repo.trim().into(),
			issue.number.into()
		]
	))
	.one(db)
	.await?
	.map(|row| row.id)
	.ok_or_else(|| {
		SupportError::unprocessable(
			"not_linked",
			format!(
				"{}#{} isn't linked to this ticket. Link it to the ticket first",
				issue.repo, issue.number
			)
		)
	})
}

struct Merged {
	key: String,
	title: Option<String>,
	state: TrackedState,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	issue_id: Option<Uuid>,
	snooze_release: Option<SnoozeRelease>,
	done_at: Option<DateTime<FixedOffset>>
}

fn merge(existing: Option<&Row>, change: Cleaned<'_>) -> SupportResult<Merged> {
	let Cleaned {
		key,
		title,
		detail,
		fields
	} = change;
	let before = existing.map_or(TrackedState::Open, Row::state);
	let state = fields.state.unwrap_or(
		if fields.snooze_release.is_some() {
			TrackedState::WaitingRelease
		} else {
			before
		}
	);
	if (fields.resolution.is_some() || detail.is_some()) && state != TrackedState::Done {
		return Err(SupportError::invalid(format!(
			"{key}: a resolution needs state done"
		)));
	}
	if fields.snooze_release.is_some() && state != TrackedState::WaitingRelease {
		return Err(SupportError::invalid(format!(
			"{key}: snooze_release needs state waiting_release"
		)));
	}
	let (resolution, resolution_detail) = match state {
		TrackedState::Done => {
			let resolution = fields
				.resolution
				.or(existing.and_then(|row| row.resolution))
				.ok_or_else(|| {
					SupportError::invalid(format!("{key}: done needs a resolution"))
				})?;
			let detail = detail.or_else(|| {
				existing
					.filter(|row| row.resolution == Some(resolution))
					.and_then(|row| row.resolution_detail.clone())
			});
			validate_resolution(resolution, detail.as_deref())?;
			(Some(resolution), detail_for(resolution, detail))
		}
		_ => (None, None)
	};
	let snooze_release = match state {
		TrackedState::WaitingRelease => fields
			.snooze_release
			.clone()
			.or_else(|| existing.and_then(Row::release)),
		_ => None
	};
	if state == TrackedState::WaitingRelease && snooze_release.is_none() {
		return Err(SupportError::invalid(format!(
			"{key}: waiting_release needs a snooze_release"
		)));
	}
	let done_at = match state {
		TrackedState::Done => existing
			.and_then(|row| row.done_at)
			.filter(|_| before == TrackedState::Done)
			.or_else(|| Some(Utc::now().fixed_offset())),
		_ => None
	};
	Ok(Merged {
		issue_id: existing.and_then(|row| row.issue_id),
		title,
		key,
		state,
		resolution,
		resolution_detail,
		snooze_release,
		done_at
	})
}

async fn store(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	merged: &Merged
) -> Result<(), DbErr> {
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		UPSERT,
		[
			ticket_id.into(),
			merged.key.clone().into(),
			merged
				.title
				.as_deref()
				.map(|title| cipher.encrypt(title))
				.into(),
			merged.state.as_str().into(),
			merged
				.resolution
				.map(|resolution| resolution.to_value())
				.into(),
			merged.resolution_detail.clone().into(),
			merged.issue_id.into(),
			merged
				.snooze_release
				.as_ref()
				.map(SnoozeRelease::stored)
				.into(),
			merged.done_at.into()
		]
	))
	.await?;
	Ok(())
}

pub(in crate::api) struct Written {
	pub(in crate::api) tracked_issues: Vec<TrackedIssue>,
	pub(in crate::api) reconciled: Reconciled
}

/// Applies `changes` to the locked `ticket`, then [`reconcile`]s it.
pub(in crate::api) async fn write(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	changes: Vec<Cleaned<'_>>,
	actor: Actor
) -> SupportResult<Written> {
	let ticket_id = ticket.id;
	let mut keys = HashSet::new();
	for change in &changes {
		if !keys.insert(change.key.clone()) {
			return Err(SupportError::invalid(format!(
				"{} is listed twice",
				change.key
			)));
		}
	}
	let existing: HashMap<String, Row> = rows(db, ticket_id)
		.await?
		.into_iter()
		.map(|row| (row.key.clone(), row))
		.collect();
	let added = keys
		.iter()
		.filter(|key| !existing.contains_key(*key))
		.count();
	// A merge can leave more than the cap; edits to those issues still go through.
	if added > 0 && existing.len() + added > MAX_PER_TICKET {
		return Err(too_many());
	}
	for change in changes {
		let before = existing.get(&change.key);
		let issue_ref = change.fields.issue_ref.as_ref();
		let mut merged = merge(before, change)?;
		if let Some(resolution) = merged.resolution {
			if let Actor::Staff(_) = actor {
				check_staff_resolution(
					resolution,
					before.and_then(|row| row.resolution)
				)?;
			}
			if resolution == SupportResolution::BugFiled
				&& !has_filed_issue(db, ticket_id).await?
			{
				return Err(SupportError::unprocessable(
					"no_issue",
					"bug_filed needs a filed issue linked to the ticket"
				));
			}
		}
		if let Some(release) = merged.snooze_release.take() {
			merged.snooze_release = Some(release_target(db, &release).await?);
		}
		if let Some(issue) = issue_ref {
			merged.issue_id = Some(linked_issue(db, ticket_id, issue).await?);
		}
		store(db, cipher, ticket_id, &merged).await?;
		events::write(
			db,
			ticket_id,
			actor.user(),
			EVENT_KIND,
			actor.stamp(json!({
				"key": merged.key,
				"state": merged.state,
				"resolution": merged.resolution,
			}))
		)
		.await?;
	}
	let wake = matches!(actor, Actor::Staff(_)).then_some(WAKE_OPEN);
	Ok(Written {
		tracked_issues: of_ticket(db, cipher, ticket_id).await?,
		reconciled: reconcile(db, ticket, actor.user(), wake).await?
	})
}

/// Deletes `key` from the locked `ticket`, then [`reconcile`]s it.
pub(in crate::api) async fn remove(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	key: &str,
	actor: i32
) -> SupportResult<Reconciled> {
	let ticket_id = ticket.id;
	let removed = db
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"DELETE FROM support_tracked_issues WHERE ticket_id = $1 AND key = $2",
			[ticket_id.into(), key.into()]
		))
		.await?
		.rows_affected();
	if removed == 0 {
		return Err(SupportError::NotFound);
	}
	events::write(
		db,
		ticket_id,
		Some(actor),
		EVENT_KIND,
		Actor::Staff(actor).stamp(json!({ "action": "deleted", "key": key }))
	)
	.await?;
	reconcile(db, ticket, Some(actor), Some(WAKE_OPEN)).await
}

fn rank(state: TrackedState) -> u8 {
	match state {
		TrackedState::Open => 0,
		TrackedState::WaitingPlayer | TrackedState::WaitingRelease => 1,
		TrackedState::Done => 2
	}
}

fn joined_title(into: Option<String>, from: Option<String>) -> Option<String> {
	match (into, from) {
		(Some(into), Some(from)) if into != from => Some(
			format!("{into}; {from}")
				.chars()
				.take(MAX_TITLE_CHARS)
				.collect()
		),
		(into, from) => into.or(from)
	}
}

fn combined(cipher: &MessageCipher, into: &Row, from: &Row) -> SupportResult<Merged> {
	let open = |row: &Row| {
		row.title
			.as_deref()
			.map(|title| cipher.decrypt(title))
			.transpose()
	};
	let (kept, other) = if rank(from.state()) < rank(into.state()) {
		(from, into)
	} else {
		(into, from)
	};
	// Two different waits can't both be kept on one row, so the issue goes back
	// to open for someone to look at.
	let clash = rank(from.state()) == 1
		&& rank(into.state()) == 1
		&& (from.state() != into.state() || from.release() != into.release());
	let state = if clash {
		TrackedState::Open
	} else {
		kept.state()
	};
	Ok(Merged {
		key: into.key.clone(),
		title: joined_title(open(into)?, open(from)?),
		state,
		resolution: kept.resolution,
		resolution_detail: kept.resolution_detail.clone(),
		issue_id: kept.issue_id.or(other.issue_id),
		snooze_release: (state == TrackedState::WaitingRelease)
			.then(|| kept.release())
			.flatten(),
		done_at: kept.done_at
	})
}

fn free_key(key: &str, taken: &HashSet<String>) -> String {
	let mut number = 2;
	loop {
		let suffix = format!("-{number}");
		let stem: String = key.chars().take(MAX_KEY_CHARS - suffix.len()).collect();
		let free = stem + &suffix;
		if !taken.contains(&free) {
			return free;
		}
		number += 1;
	}
}

pub(in crate::api) async fn move_on_merge(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	from: Uuid,
	into: Uuid,
	actor: i32
) -> SupportResult<()> {
	let moving = rows(db, from).await?;
	if moving.is_empty() {
		return Ok(());
	}
	let existing: HashMap<String, Row> = rows(db, into)
		.await?
		.into_iter()
		.map(|row| (row.key.clone(), row))
		.collect();
	let mut taken: HashSet<String> = existing
		.keys()
		.cloned()
		.chain(moving.iter().map(|row| row.key.clone()))
		.collect();
	let mut keys = Vec::new();
	for row in moving {
		let same = existing.get(&row.key);
		// One row holds one issue, so two filed problems both stay.
		let apart = same.is_some_and(|kept| {
			kept.issue_id.is_some()
				&& row.issue_id.is_some()
				&& kept.issue_id != row.issue_id
		});
		let key = if apart {
			free_key(&row.key, &taken)
		} else {
			row.key.clone()
		};
		taken.insert(key.clone());
		keys.push(key.clone());
		match same.filter(|_| !apart) {
			Some(kept) => {
				store(db, cipher, into, &combined(cipher, kept, &row)?).await?;
				db.execute(Statement::from_sql_and_values(
					DbBackend::Postgres,
					"DELETE FROM support_tracked_issues WHERE id = $1",
					[row.id.into()]
				))
				.await?;
			}
			None => {
				db.execute(Statement::from_sql_and_values(
					DbBackend::Postgres,
					"UPDATE support_tracked_issues SET ticket_id = $1, key = $3, \
					 updated_at = now() WHERE id = $2",
					[into.into(), row.id.into(), key.into()]
				))
				.await?;
			}
		}
	}
	events::write(
		db,
		into,
		Some(actor),
		EVENT_KIND,
		json!({ "action": "merged_from", "ticket_id": from, "keys": keys })
	)
	.await?;
	events::write(
		db,
		from,
		Some(actor),
		EVENT_KIND,
		json!({ "action": "merged_into", "ticket_id": into, "keys": keys })
	)
	.await?;
	Ok(())
}

pub(in crate::api) async fn keep_on_split(
	db: &impl ConnectionTrait,
	original: Uuid,
	split: Uuid,
	actor: i32
) -> Result<(), DbErr> {
	let keys: Vec<String> = rows(db, original)
		.await?
		.into_iter()
		.map(|row| row.key)
		.collect();
	if keys.is_empty() {
		return Ok(());
	}
	events::write(
		db,
		original,
		Some(actor),
		EVENT_KIND,
		json!({ "action": "split_kept", "ticket_id": split, "keys": keys })
	)
	.await?;
	Ok(())
}

pub(super) fn upsert_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentIssues")
		.summary("Track the separate problems in a ticket")
		.description(
			"Creates or updates the ticket's tracked issues by `key` (a short slug, \
			 lowercased, spaces become `-`, letters, digits, `-`, `_` and `.`, up to 80 \
			 characters) and answers the ticket's full list. Use one per separate \
			 problem the player raised. Fields left out keep their value; a new key \
			 starts `open`. `state` is `open` (your move), `waiting_player`, \
			 `waiting_release` or `done`. `done` needs a `resolution` (the ticket \
			 resolutions the agent may use; `bug_filed` needs a filed issue linked to \
			 the ticket, `422 no_issue`) and `resolution_detail` with \
			 `third_party_mod`. `snooze_release` (`{project_id, mod_id?, version}`) \
			 implies `waiting_release`, which needs one; when that version reaches the \
			 player the issue goes back to `open`, the ticket reopens from `on_hold` \
			 and you're woken with `release`. `issue_ref` (`{repo, number}`) attaches a \
			 GitHub issue already linked to the ticket (`422 not_linked`). A `key` with \
			 personal data is refused. `title` and `resolution_detail` are redacted, at \
			 most 200 characters each. The ticket can't be resolved while any tracked \
			 issue isn't `done`, nor put `on_hold` or `pending` while one is `open`, \
			 nor set `pending` while every unfinished one is `waiting_release` (use \
			 `on_hold`). Your replies leave the ticket `open` in those cases. Tracked \
			 issues never set the ticket `pending` or `on_hold`: once none is `open`, \
			 do that with the ticket update. Setting one `open` on a `pending` or \
			 `on_hold` ticket reopens it, unless it's in an incident. When staff \
			 resolve or close the ticket, or the player presses Solved, its unfinished \
			 issues become `done` with the ticket's resolution. Nothing automatic \
			 resolves the ticket while one is `open` or `waiting_release` or your reply \
			 is still held or drafted. At most 20 per ticket (`422 too_many`). Same \
			 ownership rules as the ticket update: `409 gathering_only`, `409 \
			 not_agent_owned`, `409 turn_stale`. On a resolved or closed ticket every \
			 issue must stay `done` (`409 resolved`)."
		)
		.tag("support-agent")
}

pub(super) async fn upsert(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Json(body): Json<TrackedUpsert>
) -> SupportResult<Json<TrackedList>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	if body.issues.is_empty() {
		return Err(SupportError::invalid("issues can't be empty"));
	}
	let changes = body
		.issues
		.iter()
		.map(|change| clean(&change.key, &change.fields, Some(&settings.support_agent)))
		.collect::<SupportResult<Vec<_>>>()?;
	let txn = state.database.begin().await?;
	let ticket = hold_turn(&txn, &settings, body.ticket_id, body.turn_id)
		.await?
		.ticket;
	let checking = ticket.solve_check.is_some() && ticket.info_gathering_since.is_none();
	if ticket.assignment != Some(SupportAssignment::Agent) && !checking {
		return Err(if ticket.info_gathering_since.is_some() {
			gathering_only()
		} else {
			SupportError::conflict("not_agent_owned", "The agent doesn't own this ticket")
		});
	}
	let written =
		write(&txn, cipher, ticket, changes, Actor::Agent(caller.run_id)).await?;
	txn.commit().await?;
	let done = &written.reconciled;
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&done.ticket);
	// The agent is mid-turn on this ticket, so its own change doesn't wake it.
	snooze::wake_after(&state, &done.ticket, None, done.moved).await;
	Ok(Json(TrackedList {
		tracked_issues: written.tracked_issues
	}))
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, Utc};
	use entities::{
		prelude::*,
		sea_orm_active_enums::{
			SupportAuthorKind,
			SupportResolution,
			SupportTicketStatus
		},
		support_messages,
		support_tickets
	};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{
		Condition,
		ConnectionTrait,
		Database,
		DatabaseConnection,
		DbBackend,
		EntityTrait,
		FromQueryResult,
		QueryFilter,
		Statement,
		sea_query::Expr
	};
	use tokio::sync::OnceCell;
	use uuid::Uuid;

	use super::{
		Actor,
		Reconciled,
		TrackedFields,
		TrackedState,
		WAKE_OPEN,
		clean,
		clean_key,
		clear_issue,
		keep_on_split,
		keep_owed,
		merge,
		move_on_merge,
		of_ticket,
		reconcile,
		release_waits,
		remove,
		reopen_on_release,
		rows,
		unfinished,
		write
	};
	use crate::{
		api::support::{
			SupportError,
			agent::turns::{Stop, Stopped, apply_stop, back_to_pending},
			incidents,
			issue_sync,
			macros::{self, Changes},
			messages::{self, NewMessage},
			releases,
			settings::SupportSettings,
			snooze::{self, SnoozeRelease},
			solve_check::{self, By, Choice},
			staff::{
				issues::resolve_filed,
				replies::{Reply, deliver_held}
			},
			sweepers::{RESOLVABLE_SQL, pending_due},
			tickets
		},
		utils::encryption::MessageCipher
	};

	fn fields(state: Option<TrackedState>) -> TrackedFields {
		TrackedFields {
			state,
			..TrackedFields::default()
		}
	}

	fn done(resolution: SupportResolution) -> TrackedFields {
		TrackedFields {
			resolution: Some(resolution),
			..fields(Some(TrackedState::Done))
		}
	}

	fn release(project_id: Uuid) -> SnoozeRelease {
		SnoozeRelease {
			project_id,
			mod_id: None,
			version: "1.2.0".to_owned()
		}
	}

	fn cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("test step")
			.expect("test step")
	}

	fn code(error: SupportError) -> &'static str {
		match error {
			SupportError::Unprocessable { code, .. }
			| SupportError::Conflict { code, .. } => code,
			SupportError::Invalid(_) => "invalid",
			SupportError::NotFound => "not_found",
			_ => "other"
		}
	}

	async fn scratch() -> Option<DatabaseConnection> {
		let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
		static MIGRATED: OnceCell<()> = OnceCell::const_new();
		let db = Database::connect(url).await.expect("test step");
		MIGRATED
			.get_or_init(|| async { Migrator::up(&db, None).await.expect("test step") })
			.await;
		Some(db)
	}

	async fn project(db: &DatabaseConnection) -> Uuid {
		let id = Uuid::new_v4();
		run(
			db,
			&format!(
				"INSERT INTO support_projects (id, slug, name) VALUES ('{id}', '{id}', \
				 'Test')"
			)
		)
		.await;
		id
	}

	async fn run(db: &DatabaseConnection, sql: &str) {
		db.execute_unprepared(sql).await.expect("test step");
	}

	async fn contact(db: &DatabaseConnection) -> Uuid {
		let id = Uuid::new_v4();
		run(
			db,
			&format!(
				"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
				 '{id}')"
			)
		)
		.await;
		id
	}

	async fn ticket(
		db: &DatabaseConnection,
		contact: Uuid,
		incident: Option<Uuid>
	) -> Uuid {
		let id = Uuid::new_v4();
		let incident = incident.map_or("NULL".to_owned(), |id| format!("'{id}'"));
		run(
			db,
			&format!(
				"INSERT INTO support_tickets (id, contact_id, source, status, \
				 assignment, incident_id) VALUES ('{id}', '{contact}', 'discord', \
				 'on_hold', 'agent', {incident})"
			)
		)
		.await;
		id
	}

	async fn staff(db: &DatabaseConnection) -> i32 {
		#[derive(FromQueryResult)]
		struct Id {
			id: i32
		}
		Id::find_by_statement(Statement::from_string(
			DbBackend::Postgres,
			format!(
				"INSERT INTO \"user\" (minecraft_uuid) VALUES ('{}') RETURNING id",
				Uuid::new_v4()
			)
		))
		.one(db)
		.await
		.expect("test step")
		.expect("test step")
		.id
	}

	async fn load(db: &DatabaseConnection, id: Uuid) -> support_tickets::Model {
		SupportTickets::find_by_id(id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step")
	}

	async fn status(db: &DatabaseConnection, id: Uuid) -> SupportTicketStatus {
		load(db, id).await.status
	}

	async fn incident(db: &DatabaseConnection) -> Uuid {
		let id = Uuid::new_v4();
		run(
			db,
			&format!(
				"INSERT INTO support_incidents (id, title, public_message) VALUES \
				 ('{id}', 'Outage', 'Known')"
			)
		)
		.await;
		id
	}

	#[derive(Debug, FromQueryResult)]
	struct EventRow {
		actor_user_id: Option<i32>,
		data: serde_json::Value
	}

	async fn tracked_events(db: &DatabaseConnection, ticket_id: Uuid) -> Vec<EventRow> {
		EventRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"SELECT actor_user_id, data FROM support_events WHERE ticket_id = $1 AND \
			 kind = 'tracked_issue' ORDER BY id",
			[ticket_id.into()]
		))
		.all(db)
		.await
		.expect("test step")
	}

	#[test]
	fn keys_are_normalised_slugs() {
		assert_eq!(
			clean_key("  Crash On Launch ").ok().as_deref(),
			Some("crash-on-launch")
		);
		assert_eq!(
			clean_key("HUD.scale_bug").ok().as_deref(),
			Some("hud.scale_bug")
		);
		assert!(clean_key("   ").is_err());
		assert!(clean_key("a/b#1").is_err());
		assert!(clean_key("server-203.0.113.42").is_err());
		assert!(clean_key("eyJhbGci.eyJzdWIi.SflKxwRJ").is_err());
		assert!(clean_key("crash-1.21.11").is_ok());
		assert!(clean_key(&"x".repeat(81)).is_err());
		assert!(clean_key(&"x".repeat(80)).is_ok());
	}

	#[test]
	fn done_needs_a_resolution_and_a_release_implies_waiting() {
		let merged = |fields: &TrackedFields| {
			merge(None, clean("crash", fields, None).expect("test step"))
		};
		assert!(merged(&fields(Some(TrackedState::Done))).is_err());
		let fixed = merged(&done(SupportResolution::Fixed)).expect("test step");
		assert!(fixed.done_at.is_some());
		assert!(merged(&done(SupportResolution::ThirdPartyMod)).is_err());
		let named = TrackedFields {
			resolution_detail: Some(" Sodium ".to_owned()),
			..done(SupportResolution::ThirdPartyMod)
		};
		assert_eq!(
			merged(&named)
				.expect("test step")
				.resolution_detail
				.as_deref(),
			Some("Sodium")
		);
		let early = TrackedFields {
			resolution: Some(SupportResolution::Fixed),
			..fields(None)
		};
		assert!(merged(&early).is_err());
		let waiting = TrackedFields {
			snooze_release: Some(release(Uuid::nil())),
			..fields(None)
		};
		let waiting = merged(&waiting).expect("test step");
		assert_eq!(waiting.state, TrackedState::WaitingRelease);
		assert!(waiting.snooze_release.is_some());
		assert_eq!(
			merged(&fields(None)).expect("test step").state,
			TrackedState::Open
		);
	}

	// The tests below run against a scratch database when SUPPORT_TEST_DATABASE_URL
	// is set.
	#[tokio::test]
	async fn a_reached_release_reopens_only_that_issue() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let project = Uuid::new_v4();
		let contact = contact(&db).await;
		let ticket_id = ticket(&db, contact, None).await;
		let release = release(project);
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key, state, \
				 snooze_release) VALUES ('{ticket_id}', 'crash', 'waiting_release', \
				 '{}'), ('{ticket_id}', 'hud', 'waiting_player', NULL); INSERT INTO \
				 support_tracked_issues (ticket_id, key, title, state, resolution, \
				 done_at) VALUES ('{ticket_id}', 'old', '{}', 'done', 'fixed', now())",
				release.stored(),
				cipher.encrypt("Old crash")
			)
		)
		.await;

		let waits = release_waits(&db, project, None).await.expect("test step");
		assert_eq!(waits.len(), 1);
		let (id, _, waited) = &waits[0];
		let [issue, unrelated] = [(); 2].map(|()| Uuid::new_v4());
		run(
			&db,
			&format!(
				"INSERT INTO support_issues (id, repo, title, state) VALUES ('{issue}', \
				 'test/{issue}', 'Crash', 'open'); INSERT INTO support_ticket_issues \
				 (ticket_id, issue_id) VALUES ('{ticket_id}', '{issue}'); UPDATE \
				 support_tracked_issues SET issue_id = '{issue}' WHERE id = {id}"
			)
		)
		.await;
		for (linked, found) in [(issue, 1), (unrelated, 0)] {
			let waits = release_waits(&db, project, Some(linked))
				.await
				.expect("test step");
			assert_eq!(waits.len(), found);
		}
		assert_eq!(waited, &release);
		let other = SnoozeRelease {
			version: "9.9.9".to_owned(),
			..release.clone()
		};
		assert_eq!(
			reopen_on_release(&db, *id, ticket_id, &other, None)
				.await
				.expect("test step"),
			None
		);
		assert_eq!(
			reopen_on_release(&db, *id, ticket_id, &release, Some(unrelated))
				.await
				.expect("test step"),
			None
		);
		let (key, reached) =
			reopen_on_release(&db, *id, ticket_id, &release, Some(issue))
				.await
				.expect("test step")
				.expect("test step");
		assert_eq!(key, "crash");
		assert_eq!(reached, release);
		let ticket = SupportTickets::find_by_id(ticket_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let ended = snooze::end_tracked(
			&db,
			&cipher,
			ticket,
			&key,
			&reached.version,
			snooze::ENDED_BY_RELEASE
		)
		.await
		.expect("test step");
		assert_eq!(ended.ticket.status, SupportTicketStatus::Open);
		assert!(ended.moved);
		assert_eq!(ended.wake, Some(snooze::WAKE_RELEASE));
		assert!(ended.note.internal && ended.note.to_agent);
		assert_eq!(
			cipher.decrypt(&ended.note.content).expect("test step"),
			"The release for crash (1.2.0) reached the player. The ticket is open again."
		);
		let left = unfinished(&db, ticket_id).await.expect("test step");
		assert_eq!(left.open, ["crash"]);
		assert_eq!(left.not_done, ["crash", "hud"]);
		assert!(!left.release_wait);
		let listed = of_ticket(&db, &cipher, ticket_id).await.expect("test step");
		assert_eq!(listed.len(), 3);
		assert_eq!(listed[2].title.as_deref(), Some("Old crash"));
		assert_eq!(listed[2].resolution, Some(SupportResolution::Fixed));
		assert_eq!(listed[0].state, TrackedState::Open);
		assert_eq!(
			reopen_on_release(&db, *id, ticket_id, &release, None)
				.await
				.expect("test step"),
			None
		);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
	}

	#[tokio::test]
	async fn staff_edit_and_delete_tracked_issues() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let ticket_id = ticket(&db, contact, None).await;
		let staff = staff(&db).await;
		let actor = Actor::Staff(staff);
		let edit = |key: &'static str, fields: TrackedFields| {
			let db = &db;
			let cipher = &cipher;
			async move {
				let change = clean(key, &fields, None)?;
				let ticket = load(db, ticket_id).await;
				Ok::<_, SupportError>(
					write(db, cipher, ticket, vec![change], actor)
						.await?
						.tracked_issues
				)
			}
		};

		let titled = TrackedFields {
			title: Some("Crash on launch".to_owned()),
			..fields(None)
		};
		edit("Crash", titled).await.expect("test step");
		let list = edit("crash", done(SupportResolution::Fixed))
			.await
			.expect("test step");
		assert_eq!(list.len(), 1);
		assert_eq!(list[0].state, TrackedState::Done);
		assert_eq!(list[0].title.as_deref(), Some("Crash on launch"));
		assert_eq!(
			code(
				edit("hud", done(SupportResolution::KnownIssue))
					.await
					.expect_err("refused")
			),
			"invalid"
		);
		assert_eq!(
			code(
				edit("hud", done(SupportResolution::BugFiled))
					.await
					.expect_err("refused")
			),
			"no_issue"
		);
		let named = TrackedFields {
			resolution_detail: Some("Sodium".to_owned()),
			..done(SupportResolution::ThirdPartyMod)
		};
		let list = edit("hud", named).await.expect("test step");
		assert_eq!(list[1].resolution_detail.as_deref(), Some("Sodium"));
		let events = tracked_events(&db, ticket_id).await;
		assert_eq!(events.len(), 4);
		assert!(
			events
				.iter()
				.all(|event| event.actor_user_id == Some(staff))
		);
		assert_eq!(events[0].data["by"], "staff");
		assert_eq!(events[1].data["wake"], WAKE_OPEN);

		remove(&db, load(&db, ticket_id).await, "hud", staff)
			.await
			.expect("test step");
		assert_eq!(
			code(
				remove(&db, load(&db, ticket_id).await, "hud", staff)
					.await
					.expect_err("gone")
			),
			"not_found"
		);
		assert_eq!(
			of_ticket(&db, &cipher, ticket_id)
				.await
				.expect("test step")
				.len(),
			1
		);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(&db, &format!("DELETE FROM \"user\" WHERE id = {staff}")).await;
	}

	#[tokio::test]
	async fn merge_keeps_the_target_row_and_the_less_finished_state() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let project = project(&db).await;
		let contact = contact(&db).await;
		let from = ticket(&db, contact, None).await;
		let into = ticket(&db, contact, None).await;
		let agent = Actor::Agent(Uuid::new_v4());
		let set = |ticket_id: Uuid, key: &'static str, fields: TrackedFields| {
			let db = &db;
			let cipher = &cipher;
			async move {
				let change = clean(key, &fields, None).expect("test step");
				let ticket = load(db, ticket_id).await;
				write(db, cipher, ticket, vec![change], agent)
					.await
					.expect("test step");
			}
		};
		set(from, "crash", TrackedFields {
			title: Some("Crash on launch".to_owned()),
			..fields(None)
		})
		.await;
		set(from, "hud", TrackedFields {
			snooze_release: Some(release(project)),
			..fields(None)
		})
		.await;
		set(from, "audio", done(SupportResolution::Answered)).await;
		set(into, "crash", TrackedFields {
			title: Some("Crashes in menu".to_owned()),
			..done(SupportResolution::Fixed)
		})
		.await;
		set(into, "audio", fields(Some(TrackedState::WaitingPlayer))).await;
		set(from, "net", TrackedFields {
			snooze_release: Some(release(project)),
			..fields(None)
		})
		.await;
		set(into, "net", fields(Some(TrackedState::WaitingPlayer))).await;

		let staff = staff(&db).await;
		move_on_merge(&db, &cipher, from, into, staff)
			.await
			.expect("test step");
		assert!(
			of_ticket(&db, &cipher, from)
				.await
				.expect("test step")
				.is_empty()
		);
		let merged = of_ticket(&db, &cipher, into).await.expect("test step");
		let by_key = |key: &str| {
			merged
				.iter()
				.find(|issue| issue.key == key)
				.expect("test step")
		};
		assert_eq!(merged.len(), 4);
		let crash = by_key("crash");
		assert_eq!(crash.state, TrackedState::Open);
		assert_eq!(crash.resolution, None);
		assert!(crash.done_at.is_none());
		assert_eq!(
			crash.title.as_deref(),
			Some("Crashes in menu; Crash on launch")
		);
		assert_eq!(by_key("audio").state, TrackedState::WaitingPlayer);
		let hud = by_key("hud");
		assert_eq!(hud.state, TrackedState::WaitingRelease);
		assert_eq!(hud.snooze_release, Some(release(project)));
		let net = by_key("net");
		assert_eq!(net.state, TrackedState::Open);
		assert_eq!(net.snooze_release, None);

		let moved = tracked_events(&db, into).await;
		assert_eq!(
			moved.last().expect("test step").data["action"],
			"merged_from"
		);
		assert_eq!(
			tracked_events(&db, from)
				.await
				.last()
				.expect("test step")
				.data["action"],
			"merged_into"
		);

		keep_on_split(&db, into, from, staff)
			.await
			.expect("test step");
		assert_eq!(
			of_ticket(&db, &cipher, into)
				.await
				.expect("test step")
				.len(),
			4
		);
		let kept = tracked_events(&db, into).await;
		assert_eq!(kept.last().expect("test step").data["action"], "split_kept");
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(&db, &format!("DELETE FROM \"user\" WHERE id = {staff}")).await;
	}

	#[tokio::test]
	async fn detach_keeps_a_ticket_waiting_on_a_tracked_release_on_hold() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let incident = incident(&db).await;
		let waiting = ticket(&db, contact, Some(incident)).await;
		let plain = ticket(&db, contact, Some(incident)).await;
		let mixed = ticket(&db, contact, Some(incident)).await;
		let asked = ticket(&db, contact, Some(incident)).await;
		let claimed = ticket(&db, contact, Some(incident)).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET assignment = 'claimed' WHERE id = \
				 '{claimed}'; INSERT INTO support_tracked_issues (ticket_id, key, \
				 state) VALUES ('{asked}', 'crash', 'waiting_player'); INSERT INTO \
				 support_tracked_issues (ticket_id, key, state, snooze_release) VALUES \
				 ('{mixed}', 'hud', 'waiting_release', '{}'), ('{mixed}', 'crash', \
				 'open', NULL)",
				release(project(&db).await).stored()
			)
		)
		.await;
		let change = TrackedFields {
			snooze_release: Some(release(project(&db).await)),
			..fields(None)
		};
		write(
			&db,
			&cipher,
			load(&db, waiting).await,
			vec![clean("hud", &change, None).expect("test step")],
			Actor::Agent(Uuid::new_v4())
		)
		.await
		.expect("test step");

		let mut wakes = Vec::new();
		for id in [waiting, claimed, plain, mixed, asked] {
			let left = incidents::detach(&db, load(&db, id).await, None, "staff")
				.await
				.expect("test step");
			wakes.push(left.wake);
			let stored = EventRow::find_by_statement(Statement::from_sql_and_values(
				DbBackend::Postgres,
				"SELECT actor_user_id, data FROM support_events WHERE ticket_id = $1 \
				 AND data->>'wake' IS NOT NULL",
				[id.into()]
			))
			.all(&db)
			.await
			.expect("test step");
			assert_eq!(stored.len(), usize::from(left.wake.is_some()));
		}
		let woken = Some(WAKE_OPEN);
		assert_eq!(wakes, [None, None, woken, woken, woken]);
		assert_eq!(status(&db, asked).await, SupportTicketStatus::Open);
		assert_eq!(status(&db, waiting).await, SupportTicketStatus::OnHold);
		assert_eq!(status(&db, plain).await, SupportTicketStatus::Open);
		assert_eq!(status(&db, mixed).await, SupportTicketStatus::Open);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(
			&db,
			&format!("DELETE FROM support_incidents WHERE id = '{incident}'")
		)
		.await;
	}

	#[tokio::test]
	async fn a_resolved_ticket_refuses_unfinished_tracked_issues() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let ticket_id = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'resolved' WHERE id = \
				 '{ticket_id}'; INSERT INTO support_tracked_issues (ticket_id, key, \
				 state) VALUES ('{ticket_id}', 'crash', 'waiting_player'); INSERT INTO \
				 support_tracked_issues (ticket_id, key, state, resolution, done_at) \
				 VALUES ('{ticket_id}', 'old', 'done', 'fixed', now())"
			)
		)
		.await;
		let refused = reconcile(&db, load(&db, ticket_id).await, None, None)
			.await
			.expect_err("test step");
		assert_eq!(code(refused), "resolved");
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'open' WHERE id = '{ticket_id}'"
			)
		)
		.await;
		reconcile(&db, load(&db, ticket_id).await, None, None)
			.await
			.expect("test step");
	}

	#[tokio::test]
	async fn resolving_finishes_every_unfinished_tracked_issue() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let ticket_id = ticket(&db, contact, None).await;
		let staff = staff(&db).await;
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key, state, \
				 snooze_release) VALUES ('{ticket_id}', 'crash', 'waiting_release', \
				 '{}'), ('{ticket_id}', 'hud', 'open', NULL); INSERT INTO \
				 support_tracked_issues (ticket_id, key, state, resolution, done_at) \
				 VALUES ('{ticket_id}', 'old', 'done', 'answered', now())",
				release(project(&db).await).stored()
			)
		)
		.await;

		let resolved = tickets::resolve(
			&db,
			load(&db, ticket_id).await,
			SupportResolution::Fixed,
			None,
			Some(staff),
			"staff"
		)
		.await
		.expect("test step");
		assert_eq!(resolved.status, SupportTicketStatus::Resolved);
		let listed = of_ticket(&db, &cipher, ticket_id).await.expect("test step");
		assert!(listed.iter().all(|issue| issue.state == TrackedState::Done));
		let crash = &listed[0];
		assert_eq!(crash.resolution, Some(SupportResolution::Fixed));
		assert_eq!(crash.snooze_release, None);
		assert!(crash.done_at.is_some());
		assert_eq!(listed[2].resolution, Some(SupportResolution::Answered));
		let events = tracked_events(&db, ticket_id).await;
		let finished = events.last().expect("test step");
		assert_eq!(finished.data["action"], "finished");
		assert_eq!(finished.actor_user_id, Some(staff));
		let mut keys: Vec<&str> = finished.data["keys"]
			.as_array()
			.expect("test step")
			.iter()
			.filter_map(|key| key.as_str())
			.collect();
		keys.sort_unstable();
		assert_eq!(keys, ["crash", "hud"]);

		let open = fields(Some(TrackedState::Open));
		let reopen = clean("hud", &open, None).expect("test step");
		let refused = write(&db, &cipher, resolved, vec![reopen], Actor::Staff(staff))
			.await
			.err()
			.expect("refused");
		assert_eq!(code(refused), "resolved");
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(&db, &format!("DELETE FROM \"user\" WHERE id = {staff}")).await;
	}

	#[tokio::test]
	async fn an_incident_fix_leaves_unfinished_work_unresolved() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let settings = SupportSettings::default();
		let contact = contact(&db).await;
		let incident_id = incident(&db).await;
		let incident = SupportIncidents::find_by_id(incident_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let working = ticket(&db, contact, Some(incident_id)).await;
		let finished = ticket(&db, contact, Some(incident_id)).await;
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key) VALUES \
				 ('{working}', 'crash')"
			)
		)
		.await;

		let sent = releases::fix_ticket(
			&db,
			&cipher,
			&settings,
			&incident,
			None,
			load(&db, working).await
		)
		.await
		.expect("test step")
		.expect("sent");
		assert!(sent.delivered.message.is_some());
		assert!(sent.moved);
		let after = load(&db, working).await;
		assert_eq!(after.status, SupportTicketStatus::Open);
		assert_eq!(after.resolution, None);
		assert_eq!(after.incident_id, None);
		assert_eq!(unfinished(&db, working).await.expect("test step").open, [
			"crash"
		]);
		assert!(
			releases::fix_ticket(
				&db,
				&cipher,
				&settings,
				&incident,
				None,
				load(&db, working).await
			)
			.await
			.expect("test step")
			.is_none()
		);

		let resolved = releases::fix_ticket(
			&db,
			&cipher,
			&settings,
			&incident,
			None,
			load(&db, finished).await
		)
		.await
		.expect("test step")
		.expect("sent");
		assert_eq!(
			resolved.delivered.ticket.status,
			SupportTicketStatus::Resolved
		);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(
			&db,
			&format!("DELETE FROM support_incidents WHERE id = '{incident_id}'")
		)
		.await;
	}

	#[tokio::test]
	async fn a_staff_open_issue_reopens_and_wakes_a_held_ticket() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let staff_id = staff(&db).await;
		let staff = Actor::Staff(staff_id);
		let incident = incident(&db).await;
		let put = |ticket_id: Uuid, state: TrackedState| {
			let db = &db;
			let cipher = &cipher;
			async move {
				let fields = fields(Some(state));
				let change = clean("crash", &fields, None).expect("test step");
				write(db, cipher, load(db, ticket_id).await, vec![change], staff)
					.await
					.expect("test step")
					.reconciled
			}
		};

		let held = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET snoozed_until = now() + interval '1 day' \
				 WHERE id = '{held}'"
			)
		)
		.await;
		let done = put(held, TrackedState::Open).await;
		assert!(done.moved);
		assert_eq!(done.wake, Some(WAKE_OPEN));
		assert_eq!(status(&db, held).await, SupportTicketStatus::Open);
		assert_eq!(load(&db, held).await.snoozed_until, None);
		let woke = tracked_events(&db, held).await;
		assert_eq!(woke.last().expect("test step").data["wake"], WAKE_OPEN);

		let waiting = ticket(&db, contact, None).await;
		let done = put(waiting, TrackedState::WaitingPlayer).await;
		assert!(!done.moved);
		assert_eq!(done.wake, None);
		assert_eq!(status(&db, waiting).await, SupportTicketStatus::OnHold);

		let in_incident = ticket(&db, contact, Some(incident)).await;
		let done = put(in_incident, TrackedState::Open).await;
		assert!(!done.moved);
		assert_eq!(done.wake, Some(WAKE_OPEN));
		assert_eq!(status(&db, in_incident).await, SupportTicketStatus::OnHold);
		let woke = tracked_events(&db, in_incident).await;
		assert_eq!(woke.last().expect("test step").data["wake"], WAKE_OPEN);

		let pending = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'pending' WHERE id = '{pending}'"
			)
		)
		.await;
		let done = put(pending, TrackedState::Open).await;
		assert!(done.moved);
		assert_eq!(done.wake, Some(WAKE_OPEN));
		assert_eq!(status(&db, pending).await, SupportTicketStatus::Open);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(&db, &format!("DELETE FROM \"user\" WHERE id = {staff_id}")).await;
		run(
			&db,
			&format!("DELETE FROM support_incidents WHERE id = '{incident}'")
		)
		.await;
	}

	#[tokio::test]
	async fn no_reply_keeps_a_ticket_that_still_owes_work() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let staff_id = staff(&db).await;
		for (owner, state, rests) in [
			(None, "waiting_release", SupportTicketStatus::Pending),
			(
				Some(staff_id),
				"waiting_release",
				SupportTicketStatus::Pending
			),
			(Some(staff_id), "open", SupportTicketStatus::Open)
		] {
			let id = ticket(&db, contact, None).await;
			if let Some(owner) = owner {
				run(
					&db,
					&format!(
						"UPDATE support_tickets SET assignment = 'claimed', assignee_id \
						 = {owner} WHERE id = '{id}'"
					)
				)
				.await;
			}
			let release = match state {
				"open" => "NULL".to_owned(),
				_ => format!("'{}'", release(Uuid::nil()).stored())
			};
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'pending' WHERE id = '{id}'; \
					 INSERT INTO support_tracked_issues (ticket_id, key, state, \
					 snooze_release) VALUES ('{id}', 'hud', '{state}', {release}), \
					 ('{id}', 'crash', 'waiting_player', NULL)"
				)
			)
			.await;
			no_reply(&db, id).await.expect_err("kept");
			assert_eq!(status(&db, id).await, rests);
			assert_eq!(unfinished(&db, id).await.expect("test step").not_done, [
				"hud", "crash"
			]);
		}
		let waiting = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'pending' WHERE id = '{waiting}'; \
				 INSERT INTO support_tracked_issues (ticket_id, key, state) VALUES \
				 ('{waiting}', 'crash', 'waiting_player')"
			)
		)
		.await;
		no_reply(&db, waiting).await.expect("resolved");
		assert_eq!(status(&db, waiting).await, SupportTicketStatus::Resolved);
	}

	async fn no_reply(
		db: &DatabaseConnection,
		id: Uuid
	) -> Result<support_tickets::Model, Reconciled> {
		tickets::auto_resolve(
			db,
			load(db, id).await,
			SupportResolution::NoReply,
			None,
			None,
			"no_reply",
			true
		)
		.await
		.expect("test step")
	}

	#[tokio::test]
	async fn a_filed_issue_or_rule_never_resolves_unfinished_issues() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		for (state, snooze, rests) in [
			("open", "NULL", SupportTicketStatus::Open),
			("waiting_player", "NULL", SupportTicketStatus::OnHold),
			(
				"open",
				"now() + interval '1 day'",
				SupportTicketStatus::OnHold
			)
		] {
			let id = ticket(&db, contact, None).await;
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET snoozed_until = {snooze} WHERE id = \
					 '{id}'; INSERT INTO support_tracked_issues (ticket_id, key, state) \
					 VALUES ('{id}', 'crash', '{state}')"
				)
			)
			.await;
			let before = load(&db, id).await;
			assert_eq!(before.status, SupportTicketStatus::OnHold);
			let kept = tickets::auto_resolve(
				&db,
				before.clone(),
				SupportResolution::BugFiled,
				None,
				None,
				"issue_filed",
				false
			)
			.await
			.expect("test step")
			.expect_err("kept");
			assert_eq!(kept.ticket.status, rests);
			assert_eq!(kept.ticket.snoozed_until, before.snoozed_until);
			assert_eq!(kept.wake.is_some(), rests == SupportTicketStatus::Open);
			assert_eq!(unfinished(&db, id).await.expect("test step").not_done, [
				"crash"
			]);
		}
	}

	#[tokio::test]
	async fn a_solved_press_ends_owed_work_but_a_quiet_player_does_not() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact_id = contact(&db).await;
		let contact = SupportContacts::find_by_id(contact_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let id = ticket(&db, contact_id, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'pending', solve_check = \
				 '{{\"choice\": \"fixed\"}}' WHERE id = '{id}'; INSERT INTO \
				 support_tracked_issues (ticket_id, key, state) VALUES ('{id}', \
				 'crash', 'open'), ('{id}', 'hud', 'waiting_player')"
			)
		)
		.await;
		let solve = async |by: By| {
			solve_check::resolve_with(
				&db,
				&cipher(),
				&contact,
				load(&db, id).await,
				None,
				Choice::Fixed,
				by,
				"solve_check"
			)
			.await
			.expect("test step")
		};
		let kept = solve(By::Silence).await;
		assert_eq!(kept.ticket.status, SupportTicketStatus::Open);
		assert_eq!(kept.ticket.solve_check, None);
		assert!(kept.lines.is_empty());
		assert_eq!(kept.wake, Some(WAKE_OPEN));
		assert_eq!(unfinished(&db, id).await.expect("test step").not_done, [
			"crash", "hud"
		]);
		let solved = solve(By::Player).await;
		assert_eq!(solved.ticket.status, SupportTicketStatus::Resolved);
		assert!(
			unfinished(&db, id)
				.await
				.expect("test step")
				.not_done
				.is_empty()
		);
	}

	#[tokio::test]
	async fn a_claimed_pending_ticket_reopens_for_an_open_issue() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let staff = staff(&db).await;
		let id = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'pending', assignment = 'claimed', \
				 assignee_id = {staff} WHERE id = '{id}'; INSERT INTO \
				 support_tracked_issues (ticket_id, key) VALUES ('{id}', 'crash')"
			)
		)
		.await;
		let done = reconcile(&db, load(&db, id).await, Some(staff), Some(WAKE_OPEN))
			.await
			.expect("test step");
		assert!(done.moved);
		assert_eq!(done.wake, None);
		assert_eq!(status(&db, id).await, SupportTicketStatus::Open);
	}

	#[tokio::test]
	async fn a_merge_keeps_two_filed_issues_with_the_same_key() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let staff = staff(&db).await;
		let [from, into] = [
			ticket(&db, contact, None).await,
			ticket(&db, contact, None).await
		];
		let release = release(Uuid::nil()).stored();
		let key = "x".repeat(80);
		for id in [from, into] {
			let issue = Uuid::new_v4();
			run(
				&db,
				&format!(
					"INSERT INTO support_issues (id, repo, title, state) VALUES \
					 ('{issue}', 'test/{issue}', 'Crash', 'open'); INSERT INTO \
					 support_tracked_issues (ticket_id, key, state, snooze_release, \
					 issue_id) VALUES ('{id}', '{key}', 'waiting_release', '{release}', \
					 '{issue}')"
				)
			)
			.await;
		}
		move_on_merge(&db, &cipher, from, into, staff)
			.await
			.expect("test step");
		let merged = rows(&db, into).await.expect("test step");
		assert_eq!(merged.len(), 2);
		assert_ne!(merged[0].issue_id, merged[1].issue_id);
		assert!(merged.iter().any(|row| row.key == key));
		assert!(
			merged
				.iter()
				.any(|row| row.key == format!("{}-2", "x".repeat(78)))
		);
		assert!(
			merged
				.iter()
				.all(|row| row.state() == TrackedState::WaitingRelease)
		);
	}

	async fn track(db: &DatabaseConnection, id: Uuid, key: &str, state: &str) {
		let release = match state {
			"waiting_release" => format!("'{}'", release(Uuid::nil()).stored()),
			_ => "NULL".to_owned()
		};
		let finished = match state {
			"done" => "'fixed', now()",
			_ => "NULL, NULL"
		};
		run(
			db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key, state, \
				 snooze_release, resolution, done_at) VALUES ('{id}', '{key}', \
				 '{state}', {release}, {finished})"
			)
		)
		.await;
	}

	async fn agent_message(
		db: &DatabaseConnection,
		id: Uuid,
		set: &str
	) -> support_messages::Model {
		let message = messages::insert(db, &cipher(), NewMessage {
			ticket_id: id,
			author_kind: Some(SupportAuthorKind::Agent),
			content: "Here is the fix",
			..Default::default()
		})
		.await
		.expect("test step");
		run(
			db,
			&format!(
				"UPDATE support_messages SET {set} WHERE id = {}",
				message.id
			)
		)
		.await;
		message
	}

	#[tokio::test]
	async fn only_an_open_issue_moves_a_ticket() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let staff = staff(&db).await;
		let waits = TrackedFields {
			snooze_release: Some(release(project(&db).await)),
			..fields(None)
		};
		let asks = fields(Some(TrackedState::WaitingPlayer));
		let fixed = done(SupportResolution::Fixed);
		for status in ["open", "pending", "on_hold"] {
			let id = ticket(&db, contact, None).await;
			agent_message(&db, id, "delivery = 'sent'").await;
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = '{status}', last_reply_at = \
					 now() WHERE id = '{id}'"
				)
			)
			.await;
			let before = load(&db, id).await;
			for actor in [Actor::Agent(Uuid::new_v4()), Actor::Staff(staff)] {
				for change in [&waits, &asks, &fixed, &waits] {
					let change = clean("hud", change, None).expect("test step");
					let written =
						write(&db, &cipher, load(&db, id).await, vec![change], actor)
							.await
							.expect("test step");
					assert!(!written.reconciled.moved);
					assert_eq!(written.reconciled.wake, None);
				}
			}
			let removed = remove(&db, load(&db, id).await, "hud", staff)
				.await
				.expect("test step");
			assert!(!removed.moved);
			assert_eq!(load(&db, id).await, before);
		}
	}

	#[tokio::test]
	async fn a_reply_or_ack_turn_leaves_a_ticket_that_owes_work_open() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		for (state, after) in [
			("open", SupportTicketStatus::Open),
			("waiting_release", SupportTicketStatus::Open),
			("waiting_player", SupportTicketStatus::Pending)
		] {
			let replied = ticket(&db, contact, None).await;
			let acked = ticket(&db, contact, None).await;
			for id in [replied, acked] {
				track(&db, id, "hud", state).await;
			}
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'open' WHERE id IN \
					 ('{replied}', '{acked}'); INSERT INTO support_events (ticket_id, \
					 kind, data) VALUES ('{acked}', 'status', '{{\"from\": \"pending\", \
					 \"to\": \"open\", \"reason\": \"contact_reply\"}}')"
				)
			)
			.await;
			let draft = agent_message(&db, replied, "draft_state = 'sent'").await;
			let sent =
				deliver_held(&db, &cipher(), load(&db, replied).await, draft, Reply {
					author_kind: SupportAuthorKind::Agent,
					author_user_id: None,
					card: None,
					content: "Here is the fix",
					macro_id: None,
					article_id: None,
					agent_run_id: None,
					keep_status: false,
					offers_fix: false,
					files_ask: None,
					split_lines: false
				})
				.await
				.expect("test step");
			assert_eq!(sent.ticket.status, after);
			assert_eq!(sent.ticket.pending_since, None);
			back_to_pending(
				&db,
				load(&db, acked).await,
				(Utc::now() + TimeDelta::minutes(1)).fixed_offset()
			)
			.await
			.expect("test step");
			assert_eq!(status(&db, acked).await, after);
		}
	}

	#[tokio::test]
	async fn nothing_automatic_resolves_a_ticket_that_owes_work() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let settings = SupportSettings::default();
		let contact_id = contact(&db).await;
		let contact = SupportContacts::find_by_id(contact_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let incident_id = incident(&db).await;
		let incident = SupportIncidents::find_by_id(incident_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let resolves = Changes {
			resolution: Some(SupportResolution::Answered),
			status: Some(SupportTicketStatus::Resolved),
			..Changes::default()
		};
		for owed in ["open", "waiting_release", "held", "draft", "none"] {
			for path in ["no_reply", "silence", "unanswered", "rule", "fix"] {
				let joined = (path == "fix").then_some(incident_id);
				let id = ticket(&db, contact_id, joined).await;
				match owed {
					"held" => {
						agent_message(&db, id, "delivery = 'held'").await;
					}
					"draft" => {
						agent_message(
							&db,
							id,
							"internal = true, draft_state = 'pending'"
						)
						.await;
					}
					"none" => {}
					state => track(&db, id, "crash", state).await
				}
				if path != "fix" {
					run(
						&db,
						&format!(
							"UPDATE support_tickets SET status = 'pending' WHERE id = \
							 '{id}'"
						)
					)
					.await;
				}
				let before = load(&db, id).await;
				let check = async |by: By| {
					solve_check::resolve_with(
						&db,
						&cipher,
						&contact,
						before.clone(),
						None,
						Choice::Fixed,
						by,
						"solve_check"
					)
					.await
					.expect("test step");
				};
				match path {
					"no_reply" => {
						let _ = no_reply(&db, id).await;
					}
					"silence" => check(By::Silence).await,
					"unanswered" => check(By::Unanswered).await,
					"rule" => {
						macros::apply(
							&db,
							&cipher,
							&contact,
							before.clone(),
							&resolves,
							None,
							"rule"
						)
						.await
						.expect("test step");
					}
					_ => {
						releases::fix_ticket(
							&db,
							&cipher,
							&settings,
							&incident,
							None,
							before.clone()
						)
						.await
						.expect("test step");
					}
				}
				let rests = match (owed, path) {
					("none", _) => SupportTicketStatus::Resolved,
					("open", _) => SupportTicketStatus::Open,
					("waiting_release", "fix") => SupportTicketStatus::OnHold,
					(_, "fix") => SupportTicketStatus::Open,
					_ => SupportTicketStatus::Pending
				};
				assert_eq!(status(&db, id).await, rests, "{owed} {path}");
			}
		}
	}

	async fn selected(db: &DatabaseConnection, id: Uuid, filter: Condition) -> bool {
		SupportTickets::find_by_id(id)
			.filter(filter)
			.one(db)
			.await
			.expect("test step")
			.is_some()
	}

	#[tokio::test]
	async fn the_sweeps_pick_what_the_guard_lets_resolve_or_reopens() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let replies = [
			None,
			Some("delivery = 'held'"),
			Some("internal = true, draft_state = 'pending'"),
			Some("draft_state = 'pending', delivery = 'dropped'"),
			Some("delivery = 'held', deleted_at = now()"),
			Some("author_kind = 'staff', delivery = 'held'")
		];
		for assignment in ["NULL", "'agent'", "'claimed'"] {
			for states in [
				&[][..],
				&["open"],
				&["waiting_player"],
				&["waiting_release"],
				&["done"],
				&["open", "waiting_release"]
			] {
				for reply in replies {
					for snoozed in ["NULL", "now()"] {
						let id = ticket(&db, contact, None).await;
						run(
							&db,
							&format!(
								"UPDATE support_tickets SET status = 'pending', \
								 assignment = {assignment}, snoozed_until = {snoozed} \
								 WHERE id = '{id}'"
							)
						)
						.await;
						for (n, state) in states.iter().enumerate() {
							track(&db, id, &format!("k{n}"), state).await;
						}
						if let Some(reply) = reply {
							agent_message(&db, id, reply).await;
						}
						let picked = selected(
							&db,
							id,
							Condition::all().add(Expr::cust(RESOLVABLE_SQL))
						)
						.await;
						let acts = match keep_owed(&db, load(&db, id).await, None, true)
							.await
							.expect("test step")
						{
							Ok(kept) => kept.moved,
							Err(_) => true
						};
						assert_eq!(
							picked, acts,
							"{assignment} {states:?} {reply:?} {snoozed}"
						);
					}
				}
			}
		}
	}

	#[tokio::test]
	async fn a_reminder_that_is_too_late_does_not_pick_a_ticket() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let clocks = SupportSettings::default().clocks;
		let between = (clocks.pending_reminder_secs + clocks.pending_resolve_secs) / 2;
		let late = clocks.pending_resolve_secs + 60;
		let over = clocks.pending_hard_limit_secs + 60;
		for (state, since, replied, due) in [
			("waiting_release", between, between, true),
			("waiting_release", late, late, false),
			("waiting_release", between, over, false),
			("waiting_player", late, late, true)
		] {
			let id = ticket(&db, contact, None).await;
			track(&db, id, "hud", state).await;
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'pending', pending_since = \
					 now() - interval '{since} seconds', last_reply_at = now() - \
					 interval '{replied} seconds' WHERE id = '{id}'"
				)
			)
			.await;
			let picked = selected(&db, id, pending_due(Utc::now(), &clocks)).await;
			assert_eq!(picked, due, "{state} {since} {replied}");
		}
	}

	#[tokio::test]
	async fn a_solved_check_nobody_answered_keeps_an_open_issue() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact_id = contact(&db).await;
		let contact = SupportContacts::find_by_id(contact_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		for (state, rests) in [
			("open", SupportTicketStatus::Open),
			("waiting_player", SupportTicketStatus::Resolved)
		] {
			let id = ticket(&db, contact_id, None).await;
			track(&db, id, "crash", state).await;
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'pending', solve_check = \
					 '{{\"choice\": \"fixed\"}}' WHERE id = '{id}'"
				)
			)
			.await;
			let ticket = load(&db, id).await;
			let stopped = apply_stop(&db, &cipher(), ticket, &contact, Stop::Paused)
				.await
				.expect("test step");
			let Stopped::Solved(solved) = stopped else {
				panic!("the check was handed off");
			};
			assert_eq!(solved.0.ticket.status, rests);
			assert_eq!(solved.0.ticket.solve_check, None);
			let left = unfinished(&db, id).await.expect("test step").not_done;
			assert_eq!(left.is_empty(), rests == SupportTicketStatus::Resolved);
		}
	}

	#[tokio::test]
	async fn filing_the_last_draft_ends_only_the_hold_it_caused() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact_id = contact(&db).await;
		let contact = SupportContacts::find_by_id(contact_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let staff = staff(&db).await;
		for (case, state, rests) in [
			("claimed", "waiting_player", SupportTicketStatus::Open),
			("agent", "waiting_player", SupportTicketStatus::Open),
			("agent", "waiting_release", SupportTicketStatus::OnHold),
			("snoozed", "waiting_player", SupportTicketStatus::OnHold),
			("by_hand", "waiting_player", SupportTicketStatus::OnHold),
			("draft", "waiting_player", SupportTicketStatus::OnHold)
		] {
			let id = ticket(&db, contact_id, None).await;
			track(&db, id, "crash", state).await;
			if case != "by_hand" {
				run(
					&db,
					&format!(
						"UPDATE support_tickets SET status = 'open' WHERE id = '{id}'"
					)
				)
				.await;
				issue_sync::hold(&db, load(&db, id).await, None)
					.await
					.expect("test step");
			}
			match case {
				"claimed" =>
					run(
						&db,
						&format!(
							"UPDATE support_tickets SET assignment = 'claimed', \
							 assignee_id = {staff} WHERE id = '{id}'"
						)
					)
					.await,
				"snoozed" =>
					run(
						&db,
						&format!(
							"UPDATE support_tickets SET snoozed_until = now() + \
							 interval '1 day' WHERE id = '{id}'"
						)
					)
					.await,
				"draft" => {
					let issue = Uuid::new_v4();
					run(
						&db,
						&format!(
							"INSERT INTO support_issues (id, repo, title, state) VALUES \
							 ('{issue}', 'test/{issue}', 'Crash', 'draft'); INSERT INTO \
							 support_ticket_issues (ticket_id, issue_id) VALUES \
							 ('{id}', '{issue}')"
						)
					)
					.await;
				}
				_ => {}
			}
			let (ticket, lines, wake) =
				resolve_filed(&db, &cipher(), None, &contact, load(&db, id).await)
					.await
					.expect("test step");
			assert_eq!(ticket.status, rests, "{case} {state}");
			assert!(lines.is_empty());
			let woken = case == "agent" && rests == SupportTicketStatus::Open;
			assert_eq!(wake, woken.then_some(WAKE_OPEN));
			assert_eq!(unfinished(&db, id).await.expect("test step").not_done, [
				"crash"
			]);
		}
	}

	#[tokio::test]
	async fn closing_finishes_tracked_issues_with_the_picked_resolution() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let id = ticket(&db, contact(&db).await, None).await;
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key) VALUES ('{id}', \
				 'crash')"
			)
		)
		.await;
		let picked = Some((SupportResolution::Fixed, None));
		let (closed, _) = tickets::close(&db, load(&db, id).await, picked, None, "staff")
			.await
			.expect("test step");
		assert_eq!(closed.status, SupportTicketStatus::Closed);
		assert_eq!(closed.resolution, Some(SupportResolution::Fixed));
		assert!(closed.resolved_at.is_some());
		let listed = of_ticket(&db, &cipher, id).await.expect("test step");
		assert_eq!(listed[0].state, TrackedState::Done);
		assert_eq!(listed[0].resolution, Some(SupportResolution::Fixed));
	}

	#[tokio::test]
	async fn relinking_an_issue_does_not_bring_back_its_tracked_wait() {
		let Some(db) = scratch().await else {
			return;
		};
		let id = ticket(&db, contact(&db).await, None).await;
		let project = project(&db).await;
		let issue = Uuid::new_v4();
		let link = format!(
			"INSERT INTO support_ticket_issues (ticket_id, issue_id) VALUES ('{id}', \
			 '{issue}')"
		);
		run(
			&db,
			&format!(
				"INSERT INTO support_issues (id, repo, title, state) VALUES ('{issue}', \
				 'test/{issue}', 'Crash', 'open'); {link}; INSERT INTO \
				 support_tracked_issues (ticket_id, key, state, snooze_release, \
				 issue_id) VALUES ('{id}', 'crash', 'waiting_release', '{}', '{issue}')",
				release(project).stored()
			)
		)
		.await;
		let waits = async |issue: Option<Uuid>| {
			release_waits(&db, project, issue)
				.await
				.expect("test step")
				.len()
		};
		assert_eq!(waits(Some(issue)).await, 1);
		clear_issue(&db, id, issue).await.expect("test step");
		run(
			&db,
			&format!(
				"DELETE FROM support_ticket_issues WHERE ticket_id = '{id}'; {link}"
			)
		)
		.await;
		assert_eq!(waits(Some(issue)).await, 0);
		assert_eq!(waits(None).await, 1);
	}
}
