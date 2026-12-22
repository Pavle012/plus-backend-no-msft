use std::time::Duration;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportMessageDelivery,
		SupportTicketStatus,
		SupportTurnOutcome
	},
	support_agent_turns,
	support_contacts,
	support_events,
	support_messages,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	JoinType,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	RelationTrait,
	Set,
	Statement,
	TransactionTrait,
	Value,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		mcp::audit::action_via,
		settings::Settings,
		support::{
			SupportError,
			SupportResult,
			agent::{
				AgentCaller,
				AgentTicketPath,
				TurnPath,
				assign::{CATEGORY_PICK_VIA, INTAKE_VIA},
				canary,
				fanout,
				handoff::{self, Handoff, Outcome, hand_off},
				pacing::{self, Pick},
				requests,
				require_on,
				tracked,
				triage::{self, covered_since}
			},
			alerts,
			contacts,
			discord,
			escalation,
			events,
			guardrails::{self, HUMAN_ONLY, SELF_HARM},
			held,
			incidents,
			messages,
			player::{announce_solved, announce_ticket},
			realtime,
			requests as ticket_requests,
			screening::{self, SCREENED},
			settings::SupportAgentSettings,
			solve_check::{self, By, Choice, Solved},
			tickets
		},
		v0::websocket::structs::ClientBoundPacket
	},
	utils::encryption::MessageCipher
};

const MAX_LABEL: usize = 100;
const DATA_LOSS: &str = "data_loss";
const REOPEN_LIMIT: i64 = 2;
const REPEAT_LIMIT: i64 = 3;
const REPEAT_DAYS: i64 = 7;
const HOURLY_RETRY: Duration = Duration::from_secs(60);
pub(super) const OWNERSHIP_EVENTS: [&str; 8] = [
	"claim",
	"release",
	"auto_release",
	"away_release",
	"assign",
	"takeover",
	"handoff",
	"hand_back"
];

pub(super) fn paused(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> bool {
	ticket.agent_paused_until.is_some_and(|until| until > now)
}

pub(super) fn may_act(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> bool {
	if ticket.status == SupportTicketStatus::Closed {
		return false;
	}
	if ticket.assignment == Some(SupportAssignment::Agent) {
		return !paused(ticket, now);
	}
	ticket.solve_check.is_some() || ticket.info_gathering_since.is_some()
}

pub(super) fn not_actionable(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> SupportError {
	if ticket.status == SupportTicketStatus::Closed {
		SupportError::conflict("closed", "This ticket is closed")
	} else if ticket.assignment == Some(SupportAssignment::Agent) && paused(ticket, now) {
		SupportError::conflict("paused", "Staff paused the agent on this ticket")
	} else {
		SupportError::conflict("not_agent_owned", "The agent doesn't own this ticket")
	}
}

fn startable(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> SupportResult<()> {
	if !may_act(ticket, now) {
		return Err(not_actionable(ticket, now));
	}
	if ticket.greeting_hold_at.is_some() {
		return Err(SupportError::conflict(
			"greeting_hold",
			"The player hasn't described the problem yet"
		));
	}
	Ok(())
}

pub(in crate::api) fn live(
	turn: &support_agent_turns::Model,
	now: DateTime<FixedOffset>,
	agent: &SupportAgentSettings
) -> bool {
	let lock =
		TimeDelta::seconds(i64::try_from(agent.turn_lock_secs).unwrap_or(i64::MAX));
	turn.ended_at.is_none() && turn.started_at + lock > now
}

pub(super) fn stale() -> SupportError {
	SupportError::conflict("turn_stale", "This turn no longer holds the ticket")
}

pub(super) fn gathering_only() -> SupportError {
	SupportError::conflict(
		"gathering_only",
		"Only replies, requests and notes are allowed while gathering info"
	)
}

pub(super) async fn lock_ticket(
	db: &impl ConnectionTrait,
	id: Uuid
) -> SupportResult<support_tickets::Model> {
	let peek = tickets::by_id(db, id)
		.await?
		.ok_or(SupportError::NotFound)?;
	contacts::lock(db, peek.contact_id).await?;
	SupportTickets::find_by_id(id)
		.filter(support_tickets::Column::ContactId.eq(peek.contact_id))
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::Unavailable)
}

pub(super) struct Held {
	pub(super) ticket: support_tickets::Model,
	pub(super) turn: support_agent_turns::Model
}

async fn owner_changed_since(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	since: DateTime<FixedOffset>
) -> Result<bool, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.is_in(OWNERSHIP_EVENTS))
		.filter(support_events::Column::CreatedAt.gt(since))
		.count(db)
		.await?
		> 0)
}

pub(super) async fn hold_turn(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket_id: Uuid,
	turn_id: Uuid
) -> SupportResult<Held> {
	let ticket = lock_ticket(db, ticket_id).await?;
	require_on(settings, &ticket)?;
	let now = Utc::now().fixed_offset();
	let turn = SupportAgentTurns::find_by_id(turn_id)
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.lock_exclusive()
		.one(db)
		.await?
		.filter(|turn| live(turn, now, &settings.support_agent))
		.ok_or_else(stale)?;
	if !may_act(&ticket, now)
		|| owner_changed_since(db, ticket.id, turn.started_at).await?
	{
		return Err(stale());
	}
	Ok(Held { ticket, turn })
}

pub(super) async fn hold(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket_id: Uuid,
	turn_id: Uuid
) -> SupportResult<support_tickets::Model> {
	Ok(hold_turn(db, settings, ticket_id, turn_id).await?.ticket)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TurnBudget {
	tokens: u64,
	log_bytes: u64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TurnStarted {
	turn_id: Uuid,
	key_ref: Option<String>,
	models: Vec<&'static str>,
	pacing_step: u8,
	budget: TurnBudget,
	link_approval_timeout_secs: u64,
	prompt_version: Option<String>,
	model: Option<String>,
	canary: bool
}

pub(super) fn start_doc(op: TransformOperation) -> TransformOperation {
	op.id("startSupportAgentTurn")
		.summary("Start a turn on a ticket")
		.description(
			"Takes the ticket's turn lock and answers what the turn may use: `key_ref` \
			 (the key pool entry to call with, null when no pool is set), `models` (no \
			 `opus` from pacing step 1), `pacing_step`, the token and log byte `budget` \
			 left, and `link_approval_timeout_secs` for the prompt (from \
			 `support_agent.link_approval_timeout_secs`). `prompt_version` and `model` \
			 are what the turn runs: the canary's for a contact in a running canary \
			 (`canary: true`), else `support_agent.live_prompt_version` and \
			 `live_model`, `null` meaning the agent's own default. Starting a turn \
			 drops a reply still held for link approval and supersedes a pending draft. \
			 One turn runs per ticket at a time: `409 turn_running` while another holds \
			 the lock, which expires after `support_agent.turn_lock_secs`. `503 \
			 agent_paused` at pacing's hard stop or with the key pool exhausted: the \
			 ticket goes to a person, or a Solved check resolves with the player's \
			 choice. `409 handed_off` when the backend handed the ticket to a person \
			 instead (a cap, the budget, a request for a person, human-only work, \
			 failed turns, a screening flag or cutoff). The backend screens the \
			 ticket's player text first: when the classifier can't answer, no turn \
			 starts and the start answers `503 screening_unavailable`; retry it later. \
			 The watchdog hands the ticket to a person if screening stays down. `429 hourly_cap` while the hourly turn cap is \
			 reached, and for Discord-only contacts past its linked-first share. `409 \
			 not_agent_owned`, `409 paused`, `409 closed`, `409 greeting_hold` while a \
			 greeting-only ticket waits for the player's next message, `403` when the \
			 ticket's mode is `off`."
		)
		.tag("support-agent")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
	Paused,
	Screened,
	HandOff(&'static str)
}

impl Stop {
	fn reason(self) -> &'static str {
		match self {
			Self::Paused => "agent_paused",
			Self::Screened => "screened",
			Self::HandOff(reason) => reason
		}
	}
}

async fn ticket_usage(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<(u64, u64), DbErr> {
	let used: Option<(i64, i64)> = SupportAgentTurns::find()
		.select_only()
		.column_as(Expr::cust("COALESCE(SUM(tokens_in), 0)::bigint"), "tokens")
		.column_as(Expr::cust("COALESCE(SUM(log_bytes), 0)::bigint"), "bytes")
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.into_tuple()
		.one(db)
		.await?;
	let (tokens, bytes) = used.unwrap_or((0, 0));
	Ok((
		u64::try_from(tokens).unwrap_or(0),
		u64::try_from(bytes).unwrap_or(0)
	))
}

struct AgentStint {
	since: DateTime<FixedOffset>,
	intake: bool
}

async fn agent_stint(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<AgentStint, DbErr> {
	let given = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.is_in(["hand_back", "assign"]))
		.filter(Expr::cust("support_events.data->>'to' = 'agent'"))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?;
	Ok(match given {
		Some(event) => AgentStint {
			since: event.created_at,
			intake: event.kind == "assign"
				&& matches!(
					action_via(&event.data),
					Some(INTAKE_VIA | CATEGORY_PICK_VIA)
				)
		},
		None => AgentStint {
			since: ticket.created_at,
			intake: true
		}
	})
}

async fn failed_twice(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	let stint = agent_stint(db, ticket).await?;
	fanout::failed_twice(db, ticket.id, (!stint.intake).then_some(stint.since)).await
}

async fn last_reopen(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq("status"))
		.filter(Expr::cust("support_events.data->>'from' = 'resolved'"))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
		.map(|event| event.created_at))
}

async fn paused_ownership(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	since: DateTime<FixedOffset>
) -> Result<TimeDelta, DbErr> {
	let rows = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(
			support_events::Column::Kind
				.is_in([escalation::EVENT_KIND, incidents::EVENT_KIND])
		)
		.order_by_asc(support_events::Column::Id)
		.all(db)
		.await?;
	let mut escalated = false;
	let mut in_incident = false;
	let mut paused_from: Option<DateTime<FixedOffset>> = None;
	let mut total = TimeDelta::zero();
	for event in rows {
		let action = event.data.get("action").and_then(|action| action.as_str());
		match (event.kind.as_str(), action) {
			(escalation::EVENT_KIND, Some("escalate")) => escalated = true,
			(escalation::EVENT_KIND, Some("cleared")) => escalated = false,
			(incidents::EVENT_KIND, Some(incidents::JOIN)) => in_incident = true,
			(incidents::EVENT_KIND, Some(incidents::DETACH)) => in_incident = false,
			_ => continue
		}
		match (escalated || in_incident, paused_from) {
			(true, None) => paused_from = Some(event.created_at),
			(false, Some(from)) => {
				let start = from.max(since);
				let end = event.created_at.max(since);
				total += end - start;
				paused_from = None;
			}
			_ => {}
		}
	}
	Ok(total)
}

async fn uncovered_contact_texts(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model
) -> SupportResult<Vec<String>> {
	let ticket_id = ticket.id;
	let mut select = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null());
	if let Some(since) = covered_since(db, ticket_id).await? {
		select = select.filter(support_messages::Column::CreatedAt.gt(since));
	}
	let stint = agent_stint(db, ticket).await?;
	if !stint.intake {
		select = select.filter(support_messages::Column::CreatedAt.gt(stint.since));
	}
	let mut texts = Vec::new();
	for row in select.all(db).await? {
		texts.push(cipher.decrypt(&row.content)?);
	}
	Ok(texts)
}

async fn asks_for_person(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> SupportResult<Option<&'static str>> {
	Ok(uncovered_contact_texts(db, cipher, ticket)
		.await?
		.iter()
		.find_map(|text| guardrails::person_reason(text, agent)))
}

async fn over_caps(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	now: DateTime<Utc>
) -> Result<Option<&'static str>, DbErr> {
	let caps = &agent.caps;
	let replies = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::Delivery.ne(SupportMessageDelivery::Dropped))
		.count(db)
		.await?;
	if replies >= u64::from(caps.replies_per_ticket) {
		return Ok(Some("cap"));
	}
	if ticket.assignment == Some(SupportAssignment::Agent)
		&& ticket.status != SupportTicketStatus::Resolved
		&& ticket.escalated_at.is_none()
		&& ticket.incident_id.is_none()
	{
		let given = agent_stint(db, ticket).await?.since;
		let since = last_reopen(db, ticket.id)
			.await?
			.map_or(given, |reopened| reopened.max(given));
		let paused = paused_ownership(db, ticket.id, since).await?;
		if now.fixed_offset() - since - paused
			> TimeDelta::days(i64::from(caps.ownership_days))
		{
			return Ok(Some("cap"));
		}
	}
	let contact_turns = SupportAgentTurns::find()
		.join(
			JoinType::InnerJoin,
			support_agent_turns::Relation::SupportTickets.def()
		)
		.filter(support_tickets::Column::ContactId.eq(ticket.contact_id))
		.filter(
			support_agent_turns::Column::StartedAt
				.gt((now - TimeDelta::days(1)).fixed_offset())
		)
		.count(db)
		.await?;
	if contact_turns >= u64::from(caps.turns_per_contact_per_day) {
		return Ok(Some("cap"));
	}
	let (tokens, bytes) = ticket_usage(db, ticket.id).await?;
	if tokens >= agent.budget.ticket_input_tokens
		|| bytes >= agent.budget.ticket_log_bytes
	{
		return Ok(Some("budget"));
	}
	Ok(None)
}

async fn stop_for(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model,
	pick: &Pick,
	now: DateTime<Utc>
) -> SupportResult<Option<Stop>> {
	if contact
		.agent_cutoff_until
		.is_some_and(|until| until > now.fixed_offset())
	{
		return Ok(Some(Stop::Screened));
	}
	if pacing::step() >= 3 || matches!(pick, Pick::Exhausted) {
		return Ok(Some(Stop::Paused));
	}
	let checking_only = ticket.assignment != Some(SupportAssignment::Agent)
		&& ticket.info_gathering_since.is_none();
	if checking_only {
		return Ok(None);
	}
	if let Some(reason) = asks_for_person(db, cipher, agent, ticket).await? {
		return Ok(Some(Stop::HandOff(reason)));
	}
	if guardrails::human_only_category(ticket.category.as_deref(), agent) {
		return Ok(Some(Stop::HandOff(HUMAN_ONLY)));
	}
	if ticket.assignment == Some(SupportAssignment::Agent) {
		if replied_after_not_support(db, ticket).await? {
			return Ok(Some(Stop::HandOff(HUMAN_ONLY)));
		}
		if let Some(reason) = repeat_contact(db, ticket).await? {
			return Ok(Some(Stop::HandOff(reason)));
		}
		if data_loss_answered(db, ticket.id).await? {
			return Ok(Some(Stop::HandOff(DATA_LOSS)));
		}
	}
	Ok(over_caps(db, agent, ticket, now).await?.map(Stop::HandOff))
}

#[derive(Debug, FromQueryResult)]
struct Count {
	count: i64
}

const REOPENS_SQL: &str =
	"SELECT count(*) AS count FROM support_events e WHERE e.ticket_id = $1 AND e.kind = \
	 'status' AND e.data->>'from' = 'resolved' AND e.data->>'to' = 'open' AND \
	 e.created_at > $2 AND (SELECT r.data->>'reason' FROM support_events r WHERE \
	 r.ticket_id = e.ticket_id AND r.kind = 'status' AND r.data->>'to' = 'resolved' AND \
	 r.id < e.id ORDER BY r.id DESC LIMIT 1) = 'agent'";

const NOT_SUPPORT_REPLIES_SQL: &str =
	"SELECT count(*) AS count FROM support_events WHERE ticket_id = $1 AND kind = \
	 'status' AND data->>'from' = 'resolved' AND data->>'to' = 'open' AND \
	 data->>'resolution' = 'not_support' AND data->>'reason' IN ('contact_reply', \
	 'same_problem', 'link') AND created_at > $2";

const REPEATS_SQL: &str = "SELECT count(*) AS count FROM support_tickets WHERE \
                           contact_id = $1 AND category = $2 AND created_at <= $3 AND \
                           created_at > $4 AND COALESCE(project_ids[1]::text, '') = $5";

async fn count(
	db: &impl ConnectionTrait,
	sql: &str,
	values: Vec<Value>
) -> Result<i64, DbErr> {
	Ok(Count::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		sql,
		values
	))
	.one(db)
	.await?
	.map_or(0, |row| row.count))
}

async fn replied_after_not_support(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	let stint = agent_stint(db, ticket).await?;
	Ok(count(db, NOT_SUPPORT_REPLIES_SQL, vec![
		ticket.id.into(),
		stint.since.into(),
	])
	.await? > 0)
}

async fn repeat_contact(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Option<&'static str>, DbErr> {
	let stint = agent_stint(db, ticket).await?;
	let reopens =
		count(db, REOPENS_SQL, vec![ticket.id.into(), stint.since.into()]).await?;
	if reopens >= REOPEN_LIMIT {
		return Ok(Some("reopened_twice"));
	}
	let Some(category) = ticket.category.clone() else {
		return Ok(None);
	};
	if !stint.intake {
		return Ok(None);
	}
	let project = ticket
		.project_ids
		.first()
		.map(Uuid::to_string)
		.unwrap_or_default();
	let repeats = count(db, REPEATS_SQL, vec![
		ticket.contact_id.into(),
		category.into(),
		ticket.created_at.into(),
		(ticket.created_at - TimeDelta::days(REPEAT_DAYS)).into(),
		project.into(),
	])
	.await?;
	Ok((repeats >= REPEAT_LIMIT).then_some("repeat_tickets"))
}

/// Why a ticket the agent already owns needs a person now that its category or
/// project changed. `first` is whether it had no category before.
pub(in crate::api) async fn category_stop(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	first: bool
) -> Result<Option<&'static str>, DbErr> {
	let category = ticket.category.as_deref();
	if guardrails::human_only_category(category, agent) {
		return Ok(Some(HUMAN_ONLY));
	}
	if let Some(reason) = repeat_contact(db, ticket).await? {
		return Ok(Some(reason));
	}
	if first && pacing::paces(category) && agent_stint(db, ticket).await?.intake {
		return Ok(Some("pacing"));
	}
	Ok(None)
}

async fn data_loss_state(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<bool>, DbErr> {
	let Some(marked) = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(DATA_LOSS))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let answered = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(messages::player_visible())
		.filter(support_messages::Column::CreatedAt.gt(marked.created_at))
		.count(db)
		.await?
		> 0;
	Ok(Some(answered))
}

async fn data_loss_answered(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(data_loss_state(db, ticket_id).await? == Some(true))
}

pub(super) async fn back_to_pending(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	started_at: DateTime<FixedOffset>
) -> Result<Option<support_tickets::Model>, DbErr> {
	if ticket.status != SupportTicketStatus::Open
		|| ticket.assignment != Some(SupportAssignment::Agent)
		|| ticket.solve_check.is_some()
	{
		return Ok(None);
	}
	let last = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq("status"))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?;
	let reopened_by_reply = last.is_some_and(|event| {
		event.created_at <= started_at
			&& event.data["reason"] == "contact_reply"
			&& event.data["from"] == json!(SupportTicketStatus::Pending)
			&& event.data["to"] == json!(SupportTicketStatus::Open)
	});
	if !reopened_by_reply {
		return Ok(None);
	}
	let newer = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::CreatedAt.gt(started_at))
		.count(db)
		.await?;
	if newer > 0 || tracked::unfinished(db, ticket.id).await?.owes_work() {
		return Ok(None);
	}
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(SupportTicketStatus::Pending);
	active.pending_since = Set(Some(now));
	active.updated_at = Set(now);
	let moved = active.update(db).await?;
	events::write(
		db,
		moved.id,
		None,
		"status",
		json!({
			"from": SupportTicketStatus::Open,
			"to": SupportTicketStatus::Pending,
			"reason": "ack"
		})
	)
	.await?;
	Ok(Some(moved))
}

pub(super) async fn data_loss_pending(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(data_loss_state(db, ticket_id).await? == Some(false))
}

pub(super) async fn turn_at(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	at: DateTime<FixedOffset>
) -> Result<Option<Uuid>, DbErr> {
	Ok(SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.filter(support_agent_turns::Column::StartedAt.lte(at))
		.order_by_desc(support_agent_turns::Column::StartedAt)
		.one(db)
		.await?
		.map(|turn| turn.id))
}

pub(super) async fn data_loss_after_delivery(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	turn_id: Option<Uuid>
) -> SupportResult<Option<Outcome>> {
	let Some(turn_id) = turn_id else {
		return Ok(None);
	};
	if ticket.assignment != Some(SupportAssignment::Agent)
		|| ticket.status == SupportTicketStatus::Closed
		|| !data_loss_answered(db, ticket.id).await?
	{
		return Ok(None);
	}
	let succeeded = SupportAgentTurns::find_by_id(turn_id)
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.one(db)
		.await?
		.is_some_and(|turn| turn.ended_at.is_some() && !turn.failed);
	if !succeeded {
		return Ok(None);
	}
	Ok(Some(
		hand_off(db, cipher, ticket, Handoff {
			reason: DATA_LOSS,
			note: None,
			run_id: None,
			turn_id: Some(turn_id),
			extra: json!({ "by": "backend" })
		})
		.await?
	))
}

async fn raise_priority(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	reason: &str
) -> Result<support_tickets::Model, DbErr> {
	if ticket.priority >= 1 {
		return Ok(ticket);
	}
	let from = ticket.priority;
	let ticket_id = ticket.id;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.priority = Set(1);
	active.updated_at = Set(Utc::now().fixed_offset());
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket_id,
		None,
		"priority",
		json!({ "from": from, "to": 1, "by": "backend", "reason": reason })
	)
	.await?;
	Ok(ticket)
}

async fn mark_data_loss(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model
) -> SupportResult<support_tickets::Model> {
	if ticket.assignment != Some(SupportAssignment::Agent) {
		return Ok(ticket);
	}
	let seen = uncovered_contact_texts(db, cipher, &ticket)
		.await?
		.iter()
		.any(|text| guardrails::data_loss(text, agent));
	if !seen {
		return Ok(ticket);
	}
	let marked = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq(DATA_LOSS))
		.count(db)
		.await?
		> 0;
	if marked {
		return Ok(ticket);
	}
	let ticket = raise_priority(db, ticket, DATA_LOSS).await?;
	events::write(db, ticket.id, None, DATA_LOSS, json!({ "by": "backend" })).await?;
	Ok(ticket)
}

pub(super) enum Stopped {
	Handed(Box<Outcome>),
	Solved(Box<(Solved, Option<user::Model>)>)
}

pub(super) async fn apply_stop(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	contact: &support_contacts::Model,
	stop: Stop
) -> SupportResult<Stopped> {
	if matches!(stop, Stop::Paused | Stop::Screened)
		&& let Some(check) = solve_check::read(&ticket)
	{
		let choice: Choice = check.choice;
		let solved = solve_check::resolve_with(
			db,
			cipher,
			contact,
			ticket,
			None,
			choice,
			By::Unanswered,
			"solve_check_no_turn"
		)
		.await?;
		let user = match contact.user_id {
			Some(id) => User::find_by_id(id).one(db).await?,
			None => None
		};
		return Ok(Stopped::Solved(Box::new((solved, user))));
	}
	let ticket = if stop == Stop::HandOff(SELF_HARM) {
		raise_priority(db, ticket, SELF_HARM).await?
	} else {
		ticket
	};
	let outcome = hand_off(db, cipher, ticket, Handoff {
		reason: stop.reason(),
		note: None,
		run_id: None,
		turn_id: None,
		extra: json!({ "by": "backend" })
	})
	.await?;
	Ok(Stopped::Handed(Box::new(outcome)))
}

pub(super) async fn after_stop(state: &ApiState, stopped: &Stopped) {
	match stopped {
		Stopped::Handed(outcome) => handoff::after(state, outcome).await,
		Stopped::Solved(solved) =>
			announce_solved(state, solved.1.as_ref(), &solved.0).await,
	}
}

fn handed_off(reason: &str) -> SupportError {
	SupportError::conflict(
		"handed_off",
		format!("The ticket went to a person ({reason})")
	)
}

fn hourly_refused() -> SupportError {
	SupportError::refused(
		"hourly_cap",
		"The agent reached its hourly turn cap. Try again later.",
		Some(HOURLY_RETRY)
	)
}

pub(super) async fn start(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>
) -> SupportResult<(StatusCode, Json<TurnStarted>)> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let peek = tickets::by_id(&state.database, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	require_on(&settings, &peek)?;
	startable(&peek, Utc::now().fixed_offset())?;
	let caught_up = screening::catch_up(&state, path.id).await?;
	if caught_up.handed {
		return Err(handed_off(SCREENED));
	}
	let now = Utc::now();
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, path.id).await?;
	require_on(&settings, &ticket)?;
	startable(&ticket, now.fixed_offset())?;
	let open = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.filter(support_agent_turns::Column::EndedAt.is_null())
		.one(&txn)
		.await?;
	let contact = contacts::by_id(&txn, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let mut expired = false;
	if let Some(open) = open {
		if live(&open, now.fixed_offset(), agent) {
			return Err(SupportError::conflict(
				"turn_running",
				"Another turn holds this ticket"
			));
		}
		if !open.replied {
			let added = requests::unannounced(&txn, &open).await?;
			ticket_requests::tell_discord(&state, &txn, &ticket, &contact, &added)
				.await?;
		}
		let mut active: support_agent_turns::ActiveModel = open.into();
		active.ended_at = Set(Some(now.fixed_offset()));
		active.outcome = Set(Some(SupportTurnOutcome::Error));
		active.failed = Set(true);
		active.update(&txn).await?;
		expired = true;
	}
	let hourly = pacing::turns_last_hour(&txn, now).await?;
	let cap = u64::from(agent.caps.turns_per_hour);
	let linked_first = cap * u64::from(agent.caps.linked_first_percent) / 100;
	if hourly >= cap || (contact.user_id.is_none() && hourly >= linked_first) {
		txn.commit().await?;
		return Err(hourly_refused());
	}
	let pick = pacing::pick(&txn, agent, Some(&ticket), now).await?;
	let mut stop = stop_for(&txn, cipher, agent, &ticket, &contact, &pick, now).await?;
	if stop.is_none() && expired && failed_twice(&txn, &ticket).await? {
		stop = Some(Stop::HandOff("agent_error"));
	}
	if let Some(stop) = stop {
		let number = ticket.number;
		let ticket_id = ticket.id;
		let stopped = apply_stop(&txn, cipher, ticket, &contact, stop).await?;
		txn.commit().await?;
		after_stop(&state, &stopped).await;
		if stop == Stop::HandOff(SELF_HARM)
			&& let Err(error) = pacing::raise(
				&state,
				alerts::SAFETY_THREAT,
				json!({ "ticket_id": ticket_id, "number": number })
			)
			.await
		{
			tracing::warn!(%error, "couldn't raise the safety alert");
		}
		if expired {
			fanout::check_breaker(&state).await;
		}
		return Err(match stop {
			Stop::Paused => {
				if matches!(pick, Pick::Exhausted)
					&& let Err(error) = pacing::raise_once(
						&state,
						alerts::AGENT_POOL_EXHAUSTED,
						json!({ "since": now })
					)
					.await
				{
					tracing::warn!(%error, "couldn't raise the pool exhausted alert");
				}
				SupportError::AgentPaused
			}
			_ => handed_off(stop.reason())
		});
	}
	if caught_up.pending > 0 {
		txn.commit().await?;
		if expired {
			fanout::check_breaker(&state).await;
		}
		return Err(SupportError::ScreeningUnavailable);
	}
	let waiting = triage::waiting(
		&txn,
		cipher,
		ticket.id,
		ticket.assignment == Some(SupportAssignment::Agent)
	)
	.await?;
	if let Some(ready) = waiting.ready_at(agent)
		&& ready > now.fixed_offset()
	{
		txn.commit().await?;
		if expired {
			fanout::check_breaker(&state).await;
		}
		return Err(SupportError::refused(
			"quiet_window",
			"The player may still be writing. Start the turn once the quiet window ends.",
			(ready - now.fixed_offset()).to_std().ok()
		));
	}
	let ticket = mark_data_loss(&txn, cipher, agent, ticket).await?;
	held::drop_held(&txn, ticket.id, "new_turn").await?;
	held::supersede_drafts(&txn, ticket.id).await?;
	let (used_tokens, used_bytes) = ticket_usage(&txn, ticket.id).await?;
	let budget = &agent.budget;
	let turn_id = Uuid::now_v7();
	let key_ref = pick.key_ref();
	let assigned = canary::assign(agent, contact.id);
	SupportAgentTurns::insert(support_agent_turns::ActiveModel {
		id: Set(turn_id),
		ticket_id: Set(ticket.id),
		run_id: Set(caller.run_id),
		model: Set(None),
		prompt_version: Set(None),
		started_at: Set(now.fixed_offset()),
		ended_at: Set(None),
		outcome: Set(None),
		tokens_in: Set(0),
		tokens_out: Set(0),
		cost_usd: Set(0.0),
		key_ref: Set(key_ref.clone()),
		log_bytes: Set(0),
		failed: Set(false),
		replied: Set(false),
		screening_error: Set(false),
		canary_id: Set(assigned.canary_id),
		main_model: Set(None),
		skip_breaker: Set(false)
	})
	.exec_without_returning(&txn)
	.await?;
	let route = discord::route(&txn, &ticket, &contact).await?;
	txn.commit().await?;
	if expired {
		fanout::check_breaker(&state).await;
	}
	if let Some(route) = route {
		state
			.support_runtime
			.stream()
			.typing(&route.discord_user_id);
	}
	if let Some(user_id) = contact.user_id {
		match User::find_by_id(user_id).one(&state.database).await {
			Ok(Some(user)) => {
				realtime::to_player(&state, user.minecraft_uuid, || {
					ClientBoundPacket::SupportTyping {
						ticket_id: ticket.id
					}
				})
				.await;
			}
			Ok(None) => {}
			Err(error) =>
				tracing::warn!(%error, "couldn't load the player for SupportTyping"),
		}
	}
	state.support_runtime.staff_events().ticket_updated(&ticket);
	let step = pacing::step();
	Ok((
		StatusCode::CREATED,
		Json(TurnStarted {
			turn_id,
			key_ref,
			models: pacing::models_for(step),
			pacing_step: step,
			budget: TurnBudget {
				tokens: budget
					.turn_input_tokens
					.min(budget.ticket_input_tokens.saturating_sub(used_tokens)),
				log_bytes: budget
					.turn_log_bytes
					.min(budget.ticket_log_bytes.saturating_sub(used_bytes))
			},
			link_approval_timeout_secs: agent.link_approval_timeout_secs,
			canary: assigned.canary_id.is_some(),
			prompt_version: assigned.prompt_version,
			model: assigned.model
		})
	))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct EndTurn {
	outcome: SupportTurnOutcome,
	model: Option<String>,
	#[serde(default)]
	main_model: Option<String>,
	prompt_version: Option<String>,
	#[serde(default)]
	screening_error: bool,
	#[serde(default)]
	skip_breaker: bool,
	#[serde(default)]
	detail: Option<String>
}

pub(super) fn end_doc(op: TransformOperation) -> TransformOperation {
	op.id("endSupportAgentTurn")
		.summary("End a turn")
		.description(
			"Releases the ticket's turn lock and records the outcome, the highest model \
			 tier the turn used, `main_model` (the model that actually ran the turn, \
			 optional) and the prompt version. A canary turn counts toward the \
			 canary's numbers only when `main_model` matches the canary's model, or \
			 when it's left out. `ack` marks the messages the \
			 turn covered as handled, and moves a ticket those messages took from \
			 `pending` to `open` back to `pending`. A turn that covered the player's answer to a \
			 Solved check ends the check (`solve_check` clears) unless its outcome is \
			 `error`. An `error` outcome, or a turn longer than the lock, counts as a \
			 failed turn and is saved as `error`: the second failed turn in a row on a \
			 ticket hands it to a person with reason `agent_error`, and \
			 `support_agent.error_trip` failed \
			 turns in a row across all tickets turn the agent off. Set \
			 `screening_error` when the turn failed because screening couldn't answer: \
			 it still counts for the ticket but not toward the circuit breaker. Set \
			 `skip_breaker` when the turn failed for a reason outside the agent, such \
			 as a backend tool that answered too slowly: it also counts for the ticket \
			 but not toward the circuit breaker. \
			 `detail` is an optional plain reason for a failed turn, such as a model \
			 refusal; it's kept as a `turn_error` event and becomes the handoff's \
			 `detail` when the failure hands the ticket off. `409 turn_stale` when \
			 the turn already ended."
		)
		.tag("support-agent")
}

const TURN_ERROR: &str = "turn_error";

async fn last_turn_error(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> SupportResult<Option<String>> {
	let since = TimeDelta::hours(1);
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(TURN_ERROR))
		.filter(support_events::Column::CreatedAt.gt(Utc::now() - since))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
		.and_then(|event| {
			event
				.data
				.get("detail")
				.and_then(serde_json::Value::as_str)
				.map(str::to_owned)
		}))
}

fn label(value: Option<String>) -> SupportResult<Option<String>> {
	match value.map(|value| value.trim().to_owned()) {
		Some(value) if value.is_empty() => Ok(None),
		Some(value) if value.chars().count() > MAX_LABEL => Err(SupportError::invalid(
			"model and prompt_version can be at most 100 characters"
		)),
		other => Ok(other)
	}
}

async fn close_out(
	state: &ApiState,
	turn: &support_agent_turns::Model
) -> SupportResult<()> {
	let db = &state.database;
	let Some(ticket) = tickets::by_id(db, turn.ticket_id).await? else {
		return Ok(());
	};
	state.support_runtime.staff_events().ticket_updated(&ticket);
	let Some(contact) = contacts::by_id(db, ticket.contact_id).await? else {
		return Ok(());
	};
	if let Some(discord_user_id) = &contact.discord_user_id {
		state
			.support_runtime
			.stream()
			.typing_stopped(discord_user_id);
	}
	state.support_runtime.stream().wake();
	Ok(())
}

pub(super) async fn end(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<TurnPath>,
	Json(body): Json<EndTurn>
) -> SupportResult<StatusCode> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let model = label(body.model)?;
	let main_model = label(body.main_model)?;
	let prompt_version = label(body.prompt_version)?;
	let now = Utc::now().fixed_offset();
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, path.id).await?;
	let turn = SupportAgentTurns::find_by_id(path.turn_id)
		.filter(support_agent_turns::Column::TicketId.eq(path.id))
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if turn.ended_at.is_some() {
		return Err(stale());
	}
	let started_at = turn.started_at;
	let lock = TimeDelta::seconds(
		i64::try_from(settings.support_agent.turn_lock_secs).unwrap_or(i64::MAX)
	);
	let screening_error =
		body.screening_error && body.outcome == SupportTurnOutcome::Error;
	let skip_breaker = body.skip_breaker && body.outcome == SupportTurnOutcome::Error;
	let failed = body.outcome == SupportTurnOutcome::Error || now - started_at > lock;
	let outcome = if failed {
		SupportTurnOutcome::Error
	} else {
		body.outcome
	};
	let mut active: support_agent_turns::ActiveModel = turn.into();
	active.ended_at = Set(Some(now));
	active.outcome = Set(Some(outcome));
	active.model = Set(model);
	active.main_model = Set(main_model);
	active.prompt_version = Set(prompt_version);
	active.failed = Set(failed);
	active.screening_error = Set(screening_error);
	active.skip_breaker = Set(skip_breaker);
	let ended = active.update(&txn).await?;
	if !ended.replied
		&& let Some(contact) = contacts::by_id(&txn, ticket.contact_id).await?
	{
		let added = requests::unannounced(&txn, &ended).await?;
		ticket_requests::tell_discord(&state, &txn, &ticket, &contact, &added).await?;
	}
	txn.commit().await?;
	if let Err(error) = close_out(&state, &ended).await {
		tracing::warn!(%error, "couldn't tell Discord a turn ended");
	}
	if !failed {
		let txn = state.database.begin().await?;
		let ticket = lock_ticket(&txn, path.id).await?;
		let ended = solve_check::turn_ended(&txn, ticket, started_at).await?;
		let ticket = match &ended {
			Some(ticket) => ticket.clone(),
			None => lock_ticket(&txn, path.id).await?
		};
		let handed = if ticket.assignment == Some(SupportAssignment::Agent)
			&& ticket.status != SupportTicketStatus::Closed
			&& data_loss_answered(&txn, ticket.id).await?
		{
			Some(
				hand_off(&txn, cipher, ticket, Handoff {
					reason: DATA_LOSS,
					note: None,
					run_id: None,
					turn_id: Some(path.turn_id),
					extra: json!({ "by": "backend" })
				})
				.await?
			)
		} else {
			None
		};
		let acked = if handed.is_none() && outcome == SupportTurnOutcome::Ack {
			let ticket = lock_ticket(&txn, path.id).await?;
			back_to_pending(&txn, ticket, started_at).await?
		} else {
			None
		};
		txn.commit().await?;
		if let Some(ticket) = ended {
			state.support_runtime.staff_events().ticket_updated(&ticket);
		}
		if let Some(outcome) = &handed {
			handoff::after(&state, outcome).await;
		}
		if let Some(ticket) = &acked {
			state.support_runtime.staff_events().ticket_updated(ticket);
			let contact = contacts::by_id(&state.database, ticket.contact_id).await?;
			if let Some(user_id) = contact.and_then(|contact| contact.user_id)
				&& let Some(user) = User::find_by_id(user_id).one(&state.database).await?
			{
				announce_ticket(&state, &user, ticket).await;
			}
		}
	}
	if failed {
		let txn = state.database.begin().await?;
		let ticket = lock_ticket(&txn, path.id).await?;
		let detail = match handoff::detail(body.detail.as_deref()) {
			Some(detail) => {
				events::write(
					&txn,
					ticket.id,
					None,
					TURN_ERROR,
					json!({ "turn_id": path.turn_id, "detail": detail })
				)
				.await?;
				Some(detail)
			}
			None => last_turn_error(&txn, ticket.id).await?
		};
		let handed =
			if may_act(&ticket, now) && failed_twice(&txn, &ticket).await? {
				Some(
					hand_off(&txn, cipher, ticket, Handoff {
						reason: "agent_error",
						note: None,
						run_id: None,
						turn_id: Some(path.turn_id),
						extra: json!({ "by": "backend", "detail": detail })
					})
					.await?
				)
			} else {
				None
			};
		txn.commit().await?;
		if let Some(outcome) = &handed {
			handoff::after(&state, outcome).await;
		}
		fanout::check_breaker(&state).await;
	}
	Ok(StatusCode::NO_CONTENT)
}
