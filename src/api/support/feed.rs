use std::{
	cmp::Reverse,
	collections::{HashMap, HashSet},
	fmt::Display,
	future::pending,
	slice,
	time::Duration
};

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportDeliveryKind,
		SupportDeliveryStatus,
		SupportDraftState,
		SupportLinkApprovalStatus,
		SupportMessageDelivery,
		SupportReviewSource,
		SupportTicketStatus
	},
	support_agent_turns,
	support_alerts,
	support_deliveries,
	support_feed,
	support_link_approvals,
	support_messages,
	support_reviews,
	support_tickets,
	support_watchers,
	user
};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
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
	sea_query::{Expr, OnConflict}
};
use serde::Serialize;
use serde_json::{Value, json, to_value};
use tokio::{
	sync::{broadcast::error::RecvError, mpsc::UnboundedReceiver},
	time::MissedTickBehavior
};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	settings::Settings,
	support::{
		SupportResult,
		alerts,
		escalation,
		push::{self, Audience, Job, PushKind, Pusher},
		agent::live,
		settings::{AgentMode, SupportAgentSettings},
		staff::{
			access::{APPEAL, Ownership, SupportStaff, owner_of, ownership_of},
			events::StaffEvent,
			views::{self, StaffTicketSummary}
		},
		tickets
	}
};

const TICK: Duration = Duration::from_secs(60);
const PRUNE_EVERY: u32 = 10;
const ALERT_TTL: TimeDelta = TimeDelta::days(7);
const FIRST_OVERDUE_HOURS: i64 = 4;
const LATE_OVERDUE_HOURS: i64 = 24;
const HANDOFF_OVERDUE: [i64; 2] = [FIRST_OVERDUE_HOURS, LATE_OVERDUE_HOURS];
const DRAFT_OVERDUE: [i64; 1] = [FIRST_OVERDUE_HOURS];
const WAITING_OVERDUE: [i64; 1] = [LATE_OVERDUE_HOURS];
const SUBJECT_CHARS: usize = 200;
const ALERT_LIMIT: u64 = 200;
const NOT_ABOUT_APPEALS_SQL: &str = concat!(
	"NOT EXISTS (SELECT 1 FROM support_tickets t WHERE t.category = 'appeal' AND ",
	"(t.id::text = support_alerts.data ->> 'ticket_id' ",
	"OR support_alerts.data -> 'ticket_ids' @> jsonb_build_array(t.id::text) ",
	"OR support_alerts.data -> 'numbers' @> jsonb_build_array(t.number)))"
);
const MAX_MENTIONS: usize = 10;
const MIN_NAME: usize = 3;
const MAX_NAME: usize = 16;
const SEEN_TTL: Duration = Duration::from_secs(10 * 60);
const SEEN_CAPACITY: u64 = 10_000;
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

const WAIT_SQL: &str = concat!(
	"SELECT t.id, ",
	"(SELECT e.kind FROM support_events e WHERE e.ticket_id = t.id ",
	"AND e.kind = ANY($2) ORDER BY e.id DESC LIMIT 1) = 'handoff' AS handed_off, ",
	"(SELECT min(m.created_at) FROM support_messages m WHERE m.ticket_id = t.id ",
	"AND m.author_kind = 'contact' AND NOT m.internal AND m.deleted_at IS NULL ",
	"AND NOT m.awaiting_choice AND m.created_at > COALESCE((SELECT max(r.created_at) ",
	"FROM support_messages r WHERE r.ticket_id = t.id ",
	"AND r.author_kind IN ('staff', 'agent') AND NOT r.internal ",
	"AND r.delivery = 'sent' AND (r.draft_state IS NULL OR r.draft_state = 'sent')), ",
	"'-infinity'::timestamptz)) AS contact_wait ",
	"FROM support_tickets t WHERE t.id = ANY($1)"
);
const DRAFT_EXISTS_SQL: &str = concat!(
	"(support_tickets.assignment = 'agent' AND EXISTS (SELECT 1 FROM support_messages m ",
	"WHERE m.ticket_id = support_tickets.id AND m.author_kind = 'agent' ",
	"AND m.draft_state = 'pending' AND m.delivery NOT IN ('held', 'dropped') ",
	"AND m.deleted_at IS NULL))"
);
const APPROVAL_EXISTS_SQL: &str = concat!(
	"EXISTS (SELECT 1 FROM support_link_approvals a ",
	"WHERE a.ticket_id = support_tickets.id AND a.status = 'open')"
);
const ASKED_SQL: &str = concat!(
	"SELECT DISTINCT ON (e.ticket_id) e.ticket_id, e.data, e.created_at ",
	"FROM support_events e WHERE e.ticket_id = ANY($1) AND e.kind = 'escalate' ",
	"ORDER BY e.ticket_id, e.id DESC"
);
const FLAG_EXISTS_SQL: &str = concat!(
	"EXISTS (SELECT 1 FROM support_reviews r WHERE r.ticket_id = support_tickets.id ",
	"AND r.source = 'flag' AND r.verdict IS NULL)"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum FeedReason {
	UpForGrabs,
	HandedOff,
	Escalated,
	Flagged,
	AgentPaused,
	DraftReady,
	LinkApproval
}

impl FeedReason {
	fn needs_person(self) -> bool { !matches!(self, Self::UpForGrabs | Self::HandedOff) }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Overdue {
	hours: i16,
	label: String
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct FeedFlag {
	kind: Option<String>,
	by_id: Option<i32>,
	by_name: Option<String>,
	retracted: bool
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct FeedAsked {
	id: i32,
	name: Option<String>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct FeedTicket {
	summary: StaffTicketSummary,
	reasons: Vec<FeedReason>,
	waiting_since: Option<DateTime<FixedOffset>>,
	overdue: Option<Overdue>,
	link_approval_id: Option<Uuid>,
	draft_message_id: Option<i64>,
	flag: Option<FeedFlag>,
	asked: Option<FeedAsked>,
	entered_at: DateTime<FixedOffset>,
	at: DateTime<FixedOffset>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct FeedAlert {
	id: Uuid,
	kind: String,
	data: Value,
	created_at: DateTime<FixedOffset>,
	resolved_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum FeedItem {
	Ticket { ticket: Box<FeedTicket> },
	Alert { alert: FeedAlert }
}

impl FeedItem {
	pub(super) fn ticket_id(&self) -> Option<Uuid> {
		match self {
			Self::Ticket { ticket } => Some(ticket.summary.id),
			Self::Alert { .. } => None
		}
	}

	fn at(&self) -> DateTime<FixedOffset> {
		match self {
			Self::Ticket { ticket } => ticket.at,
			Self::Alert { alert } => alert.created_at
		}
	}
}

#[derive(Debug, Default, Clone)]
struct Facts {
	draft: Option<(i64, DateTime<FixedOffset>)>,
	approval: Option<(Uuid, DateTime<FixedOffset>)>,
	flag: Option<FeedFlag>,
	asked: Option<FeedAsked>,
	handed_off: bool,
	contact_wait: Option<DateTime<FixedOffset>>
}

#[derive(Debug, FromQueryResult)]
struct AskedRow {
	ticket_id: Uuid,
	data: Value
}

fn asked_of(data: &Value) -> Option<i32> {
	if !data
		.get("action")
		.and_then(Value::as_str)
		.is_some_and(|action| ["escalate", "next", "pass"].contains(&action))
		|| data.get("run_id").is_none_or(Value::is_null)
	{
		return None;
	}
	data.get("notified_user_id")
		.and_then(Value::as_i64)
		.and_then(|id| i32::try_from(id).ok())
}

#[derive(Debug, FromQueryResult)]
struct WaitRow {
	id: Uuid,
	handed_off: Option<bool>,
	contact_wait: Option<DateTime<FixedOffset>>
}

pub(in crate::api) async fn ready_drafts(
	db: &impl ConnectionTrait,
	ids: &[Uuid],
	agent: &SupportAgentSettings
) -> Result<HashMap<Uuid, (i64, DateTime<FixedOffset>)>, DbErr> {
	let mut ready: HashMap<Uuid, (i64, DateTime<FixedOffset>)> = HashMap::new();
	if ids.is_empty() {
		return Ok(ready);
	}
	let drafts: Vec<(Uuid, i64, DateTime<FixedOffset>, Option<Value>)> =
		SupportMessages::find()
			.select_only()
			.columns([
				support_messages::Column::TicketId,
				support_messages::Column::Id,
				support_messages::Column::CreatedAt,
				support_messages::Column::DraftActions
			])
			.filter(support_messages::Column::TicketId.is_in(ids.to_vec()))
			.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
			.filter(support_messages::Column::DraftState.eq(SupportDraftState::Pending))
			.filter(support_messages::Column::Delivery.is_not_in([
				SupportMessageDelivery::Held,
				SupportMessageDelivery::Dropped
			]))
			.filter(support_messages::Column::DeletedAt.is_null())
			.order_by_desc(support_messages::Column::Id)
			.into_tuple()
			.all(db)
			.await?;
	let turn_of = |actions: &Option<Value>| {
		actions
			.as_ref()
			.and_then(|value| value.get("turn_id"))
			.and_then(Value::as_str)
			.and_then(|id| Uuid::parse_str(id).ok())
	};
	let turn_ids: Vec<Uuid> = drafts
		.iter()
		.filter_map(|(_, _, _, actions)| turn_of(actions))
		.collect();
	let now = Utc::now().fixed_offset();
	let running: HashSet<(Uuid, Uuid)> = if turn_ids.is_empty() {
		HashSet::new()
	} else {
		SupportAgentTurns::find()
			.filter(support_agent_turns::Column::Id.is_in(turn_ids))
			.filter(support_agent_turns::Column::EndedAt.is_null())
			.all(db)
			.await?
			.into_iter()
			.filter(|turn| live(turn, now, agent))
			.map(|turn| (turn.ticket_id, turn.id))
			.collect()
	};
	for (ticket_id, id, created_at, actions) in drafts {
		if turn_of(&actions).is_some_and(|turn| running.contains(&(ticket_id, turn))) {
			continue;
		}
		ready.entry(ticket_id).or_insert((id, created_at));
	}
	Ok(ready)
}

async fn facts(
	db: &impl ConnectionTrait,
	ids: &[Uuid],
	agent: &SupportAgentSettings
) -> Result<HashMap<Uuid, Facts>, DbErr> {
	let mut found: HashMap<Uuid, Facts> = HashMap::new();
	if ids.is_empty() {
		return Ok(found);
	}
	let now = Utc::now().fixed_offset();
	for (ticket_id, draft) in ready_drafts(db, ids, agent).await? {
		found.entry(ticket_id).or_default().draft = Some(draft);
	}
	let approvals: Vec<(Uuid, Uuid, DateTime<FixedOffset>)> =
		SupportLinkApprovals::find()
			.select_only()
			.columns([
				support_link_approvals::Column::TicketId,
				support_link_approvals::Column::Id,
				support_link_approvals::Column::CreatedAt
			])
			.filter(support_link_approvals::Column::TicketId.is_in(ids.to_vec()))
			.filter(
				support_link_approvals::Column::Status
					.eq(SupportLinkApprovalStatus::Open)
			)
			.filter(support_link_approvals::Column::ExpiresAt.gt(now))
			.order_by_asc(support_link_approvals::Column::CreatedAt)
			.into_tuple()
			.all(db)
			.await?;
	for (ticket_id, id, created_at) in approvals {
		found
			.entry(ticket_id)
			.or_default()
			.approval
			.get_or_insert((id, created_at));
	}
	let flags = SupportReviews::find()
		.filter(support_reviews::Column::TicketId.is_in(ids.to_vec()))
		.filter(support_reviews::Column::Source.eq(SupportReviewSource::Flag))
		.filter(support_reviews::Column::Verdict.is_null())
		.order_by_desc(support_reviews::Column::CreatedAt)
		.all(db)
		.await?;
	let flagged_messages: Vec<i64> = flags
		.iter()
		.filter_map(|review| review.message_id)
		.collect();
	let retracted: HashSet<i64> = if flagged_messages.is_empty() {
		HashSet::new()
	} else {
		SupportMessages::find()
			.select_only()
			.column(support_messages::Column::Id)
			.filter(support_messages::Column::Id.is_in(flagged_messages))
			.filter(support_messages::Column::DeletedAt.is_not_null())
			.into_tuple::<i64>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	let asked: Vec<(Uuid, i32)> = AskedRow::find_by_statement(
		Statement::from_sql_and_values(DbBackend::Postgres, ASKED_SQL, [ids
			.to_vec()
			.into()])
	)
	.all(db)
	.await?
	.into_iter()
	.filter_map(|row| asked_of(&row.data).map(|user_id| (row.ticket_id, user_id)))
	.collect();
	let names = views::user_names(
		db,
		flags
			.iter()
			.filter_map(|review| review.created_by)
			.chain(asked.iter().map(|(_, user_id)| *user_id))
	)
	.await?;
	for review in flags {
		let entry = found.entry(review.ticket_id).or_default();
		if entry.flag.is_some() {
			continue;
		}
		entry.flag = Some(FeedFlag {
			retracted: review
				.message_id
				.is_some_and(|message_id| retracted.contains(&message_id)),
			kind: review.flag_kind,
			by_name: review.created_by.and_then(|id| names.get(&id).cloned()),
			by_id: review.created_by
		});
	}
	for (ticket_id, user_id) in asked {
		found.entry(ticket_id).or_default().asked = Some(FeedAsked {
			id: user_id,
			name: names.get(&user_id).cloned()
		});
	}
	let ownership: Vec<String> = OWNERSHIP_EVENTS
		.iter()
		.map(|&kind| kind.to_owned())
		.collect();
	let waits = WaitRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		WAIT_SQL,
		[ids.to_vec().into(), ownership.into()]
	))
	.all(db)
	.await?;
	for row in waits {
		let entry = found.entry(row.id).or_default();
		entry.handed_off = row.handed_off == Some(true);
		entry.contact_wait = row.contact_wait;
	}
	Ok(found)
}

fn reasons(
	ticket: &support_tickets::Model,
	facts: &Facts,
	settings: &Settings,
	now: DateTime<Utc>
) -> Vec<FeedReason> {
	let ownership = ownership_of(ticket);
	let mut reasons = Vec::new();
	if ownership == Ownership::UpForGrabs {
		reasons.push(FeedReason::UpForGrabs);
		if facts.handed_off {
			reasons.push(FeedReason::HandedOff);
		}
	}
	if ticket.escalated_at.is_some() {
		reasons.push(FeedReason::Escalated);
	}
	if facts.flag.is_some() {
		reasons.push(FeedReason::Flagged);
	}
	if ticket.agent_paused_until.is_some_and(|until| until > now) {
		reasons.push(FeedReason::AgentPaused);
	}
	if ownership == Ownership::Agent
		&& facts.draft.is_some()
		&& settings
			.support_agent
			.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
			== AgentMode::Draft
	{
		reasons.push(FeedReason::DraftReady);
	}
	if facts.approval.is_some() {
		reasons.push(FeedReason::LinkApproval);
	}
	reasons
}

fn wanted(
	ticket: &support_tickets::Model,
	reasons: &[FeedReason],
	feed_all: bool,
	in_feed: bool
) -> bool {
	if ticket.status == SupportTicketStatus::Closed {
		return false;
	}
	if feed_all {
		return true;
	}
	if ownership_of(ticket) == Ownership::Agent {
		return reasons.iter().any(|reason| reason.needs_person());
	}
	in_feed || ticket.status == SupportTicketStatus::Open || ticket.escalated_at.is_some()
}

fn waiting_since(
	ticket: &support_tickets::Model,
	facts: &Facts,
	reasons: &[FeedReason]
) -> Option<DateTime<FixedOffset>> {
	if reasons.contains(&FeedReason::DraftReady) {
		return facts.draft.map(|(_, at)| at);
	}
	if ticket.status != SupportTicketStatus::Open {
		return facts.approval.map(|(_, at)| at);
	}
	let base = facts
		.contact_wait
		.or(ticket.up_for_grabs_since)
		.unwrap_or(ticket.created_at);
	match (ownership_of(ticket), ticket.up_for_grabs_since) {
		(Ownership::UpForGrabs, Some(since)) if since > base => Some(since),
		_ => Some(base)
	}
}

fn thresholds(ticket: &support_tickets::Model, reasons: &[FeedReason]) -> &'static [i64] {
	if reasons.contains(&FeedReason::DraftReady) {
		return &DRAFT_OVERDUE;
	}
	if ownership_of(ticket) != Ownership::UpForGrabs
		|| ticket.status != SupportTicketStatus::Open
	{
		return &[];
	}
	if reasons.contains(&FeedReason::HandedOff) {
		&HANDOFF_OVERDUE
	} else {
		&WAITING_OVERDUE
	}
}

fn reached(
	limits: &[i64],
	since: DateTime<FixedOffset>,
	now: DateTime<Utc>
) -> Option<i64> {
	let waited = now.signed_duration_since(since);
	limits
		.iter()
		.copied()
		.filter(|&hours| waited >= TimeDelta::hours(hours))
		.max()
}

fn current_overdue(
	row: &support_feed::Model,
	waiting: Option<DateTime<FixedOffset>>,
	limits: &[i64]
) -> Option<i16> {
	match (row.overdue_hours, row.overdue_since, waiting) {
		(Some(hours), Some(since), Some(waiting))
			if since == waiting && !limits.is_empty() =>
			Some(hours),
		_ => None
	}
}

fn waiting_label(
	waiting: Option<DateTime<FixedOffset>>,
	now: DateTime<Utc>,
	hours: i64
) -> String {
	let real = waiting
		.map(|since| now.signed_duration_since(since).num_hours())
		.unwrap_or(hours)
		.max(hours);
	format!("Waiting {real} h")
}

struct Built {
	reasons: Vec<FeedReason>,
	waiting: Option<DateTime<FixedOffset>>,
	limits: &'static [i64],
	overdue: Option<i16>
}

fn build(
	ticket: &support_tickets::Model,
	row: &support_feed::Model,
	facts: &Facts,
	settings: &Settings,
	now: DateTime<Utc>
) -> Built {
	let reasons = reasons(ticket, facts, settings, now);
	let waiting = waiting_since(ticket, facts, &reasons);
	let limits = thresholds(ticket, &reasons);
	let overdue = current_overdue(row, waiting, limits);
	Built {
		reasons,
		waiting,
		limits,
		overdue
	}
}

fn feed_ticket(
	mut summary: StaffTicketSummary,
	row: &support_feed::Model,
	facts: &Facts,
	built: Built,
	now: DateTime<Utc>
) -> FeedTicket {
	summary.subject = summary.subject.chars().take(SUBJECT_CHARS).collect();
	let overdue = built.overdue.map(|hours| Overdue {
		hours,
		label: waiting_label(built.waiting, now, i64::from(hours))
	});
	let at = match (&overdue, row.overdue_at) {
		(Some(_), Some(at)) => at,
		_ => row.entered_at
	};
	FeedTicket {
		summary,
		reasons: built.reasons,
		waiting_since: built.waiting,
		overdue,
		link_approval_id: facts.approval.map(|(id, _)| id),
		draft_message_id: facts.draft.map(|(id, _)| id),
		flag: facts.flag.clone(),
		asked: facts.asked.clone(),
		entered_at: row.entered_at,
		at
	}
}

fn is_appeal(ticket: &support_tickets::Model) -> bool {
	ticket.category.as_deref() == Some(APPEAL)
}

fn publish_upsert(state: &ApiState, ticket: &support_tickets::Model, item: &FeedTicket) {
	state.support_runtime.staff_events().publish(StaffEvent {
		name: alerts::FEED_UPSERT,
		ticket_id: ticket.id,
		appeal: is_appeal(ticket),
		data: json!({ "kind": "ticket", "ticket": to_value(item).unwrap_or_default() })
	});
}

fn publish_remove(state: &ApiState, ticket_id: Uuid, appeal: bool) {
	state.support_runtime.staff_events().publish(StaffEvent {
		name: alerts::FEED_REMOVE,
		ticket_id,
		appeal,
		data: json!({ "kind": "ticket", "ticket_id": ticket_id })
	});
}

async fn summary_of(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	agent: &SupportAgentSettings
) -> Result<StaffTicketSummary, DbErr> {
	Ok(views::summaries(db, slice::from_ref(ticket), agent)
		.await?
		.pop()
		.unwrap_or_else(|| StaffTicketSummary::of(ticket)))
}

async fn clear_overdue(db: &impl ConnectionTrait, ticket_id: Uuid) -> Result<(), DbErr> {
	SupportFeed::update_many()
		.col_expr(
			support_feed::Column::OverdueHours,
			Expr::value(Option::<i16>::None)
		)
		.col_expr(
			support_feed::Column::OverdueSince,
			Expr::value(Option::<DateTime<FixedOffset>>::None)
		)
		.col_expr(
			support_feed::Column::OverdueAt,
			Expr::value(Option::<DateTime<FixedOffset>>::None)
		)
		.filter(support_feed::Column::TicketId.eq(ticket_id))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn refresh(
	state: &ApiState,
	ticket_id: Uuid,
	quiet: bool
) -> Result<(), DbErr> {
	let db = &state.database;
	let row = SupportFeed::find_by_id(ticket_id).one(db).await?;
	let Some(ticket) = tickets::by_id(db, ticket_id).await? else {
		if row.is_some() {
			SupportFeed::delete_by_id(ticket_id).exec(db).await?;
			publish_remove(state, ticket_id, false);
		}
		return Ok(());
	};
	let settings = state.settings.get();
	let now = Utc::now();
	let facts = facts(db, &[ticket.id], &settings.support_agent)
		.await?
		.remove(&ticket.id)
		.unwrap_or_default();
	let reasons = reasons(&ticket, &facts, &settings, now);
	if !wanted(
		&ticket,
		&reasons,
		settings.support.feed_all_tickets,
		row.is_some()
	) {
		if row.is_some() {
			SupportFeed::delete_by_id(ticket.id).exec(db).await?;
			publish_remove(state, ticket.id, is_appeal(&ticket));
		}
		return Ok(());
	}
	let entered = match row {
		Some(_) => false,
		None =>
			SupportFeed::insert(support_feed::ActiveModel {
				ticket_id: Set(ticket.id),
				entered_at: Set(now.fixed_offset()),
				overdue_hours: Set(None),
				overdue_since: Set(None),
				overdue_at: Set(None)
			})
			.on_conflict(
				OnConflict::column(support_feed::Column::TicketId)
					.do_nothing()
					.to_owned()
			)
			.exec_without_returning(db)
			.await? > 0,
	};
	let Some(mut row) = SupportFeed::find_by_id(ticket.id).one(db).await? else {
		return Ok(());
	};
	let built = build(&ticket, &row, &facts, &settings, now);
	if built.overdue.is_none() && row.overdue_hours.is_some() {
		clear_overdue(db, ticket.id).await?;
		row.overdue_hours = None;
		row.overdue_since = None;
		row.overdue_at = None;
	}
	let summary = summary_of(db, &ticket, &settings.support_agent).await?;
	let item = feed_ticket(summary, &row, &facts, built, now);
	publish_upsert(state, &ticket, &item);
	if entered
		&& !quiet
		&& ownership_of(&ticket) == Ownership::UpForGrabs
		&& ticket.status == SupportTicketStatus::Open
	{
		state.support_runtime.push().ticket(
			Audience::Subscribers,
			PushKind::NewTicket,
			&ticket,
			None
		);
	}
	Ok(())
}

pub(super) async fn load(
	state: &ApiState,
	staff: &SupportStaff
) -> SupportResult<Vec<FeedItem>> {
	let db = &state.database;
	if !staff.full_view() {
		let own = own_issue_alerts(db, staff).await?;
		return Ok(own.into_iter().map(alert_item).collect());
	}
	let settings = state.settings.get();
	let now = Utc::now();
	let pairs: Vec<(support_feed::Model, support_tickets::Model)> = SupportFeed::find()
		.find_also_related(SupportTickets)
		.all(db)
		.await?
		.into_iter()
		.filter_map(|(row, ticket)| ticket.map(|ticket| (row, ticket)))
		.filter(|(_, ticket)| {
			ticket.status != SupportTicketStatus::Closed
				&& (staff.sees_appeals() || !is_appeal(ticket))
		})
		.collect();
	let ids: Vec<Uuid> = pairs.iter().map(|(_, ticket)| ticket.id).collect();
	let mut facts = facts(db, &ids, &settings.support_agent).await?;
	let tickets: Vec<support_tickets::Model> =
		pairs.iter().map(|(_, ticket)| ticket.clone()).collect();
	let summaries = views::summaries(db, &tickets, &settings.support_agent).await?;
	let mut items: Vec<FeedItem> = pairs
		.into_iter()
		.zip(summaries)
		.map(|((row, ticket), summary)| {
			let facts = facts.remove(&ticket.id).unwrap_or_default();
			let built = build(&ticket, &row, &facts, &settings, now);
			FeedItem::Ticket {
				ticket: Box::new(feed_ticket(summary, &row, &facts, built, now))
			}
		})
		.collect();
	let open = shown_alerts(staff).all(db).await?;
	items.extend(open.into_iter().map(alert_item));
	items.sort_by_key(|item| Reverse(item.at()));
	Ok(items)
}

fn alert_item(alert: support_alerts::Model) -> FeedItem {
	FeedItem::Alert {
		alert: FeedAlert {
			id: alert.id,
			kind: alert.kind,
			data: alert.data,
			created_at: alert.created_at,
			resolved_at: alert.resolved_at
		}
	}
}

async fn own_issue_alerts(
	db: &impl ConnectionTrait,
	staff: &SupportStaff
) -> Result<Vec<support_alerts::Model>, DbErr> {
	SupportAlerts::find()
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.filter(support_alerts::Column::Kind.eq(alerts::ISSUE_ALERT))
		.filter(Expr::cust_with_values(
			"support_alerts.data ->> 'user_id' = $1",
			[staff.user.id.to_string()]
		))
		.order_by_desc(support_alerts::Column::CreatedAt)
		.limit(ALERT_LIMIT)
		.all(db)
		.await
}

fn shown_alerts(staff: &SupportStaff) -> Select<SupportAlerts> {
	let me = staff.user.id.to_string();
	let mut select = SupportAlerts::find()
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.filter(support_alerts::Column::Kind.is_not_in(alerts::not_in_feed()))
		.filter(Expr::cust_with_values(
			"(support_alerts.kind <> $1 OR support_alerts.data ->> 'user_id' IS NULL OR \
			 support_alerts.data ->> 'user_id' = $2)",
			[alerts::ISSUE_ALERT.to_owned(), me.clone()]
		));
	select = if staff.holds(perm::ADMINISTRATOR) {
		select.filter(Expr::cust_with_values(
			"(support_alerts.kind <> $1 OR support_alerts.data ->> 'actor_user_id' IS \
			 DISTINCT FROM $2)",
			[alerts::ADMIN_ALERT.to_owned(), me]
		))
	} else {
		select.filter(support_alerts::Column::Kind.ne(alerts::ADMIN_ALERT))
	};
	if !staff.sees_appeals() {
		select = select.filter(Expr::cust(NOT_ABOUT_APPEALS_SQL));
	}
	select
		.order_by_desc(support_alerts::Column::CreatedAt)
		.limit(ALERT_LIMIT)
}

pub(super) async fn badge_count(
	db: &impl ConnectionTrait,
	staff: &SupportStaff
) -> Result<Option<u64>, DbErr> {
	if !staff.full_view() {
		let own = own_issue_alerts(db, staff).await?;
		return Ok(Some(own.len() as u64));
	}
	let mut tickets = SupportFeed::find()
		.inner_join(SupportTickets)
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed));
	if !staff.sees_appeals() {
		tickets = tickets.filter(
			Condition::any()
				.add(support_tickets::Column::Category.is_null())
				.add(support_tickets::Column::Category.ne(APPEAL))
		);
	}
	let tickets = tickets.count(db).await?;
	let shown = shown_alerts(staff).all(db).await?.len();
	Ok(Some(tickets + shown as u64))
}

pub(in crate::api) async fn delivery_failed(
	state: &ApiState,
	ticket: &support_tickets::Model
) {
	if let Err(error) = raise_delivery_failed(state, ticket).await {
		tracing::warn!(%error, "unable to raise a delivery alert");
	}
}

async fn raise_delivery_failed(
	state: &ApiState,
	ticket: &support_tickets::Model
) -> Result<(), DbErr> {
	let db = &state.database;
	let day_ago = (Utc::now() - TimeDelta::days(1)).fixed_offset();
	let recent = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(alerts::DELIVERY_FAILED))
		.filter(Expr::cust_with_values(
			"support_alerts.data ->> 'ticket_id' = $1",
			[ticket.id.to_string()]
		))
		.filter(
			Condition::any()
				.add(support_alerts::Column::ResolvedAt.is_null())
				.add(support_alerts::Column::CreatedAt.gt(day_ago))
		)
		.one(db)
		.await?;
	if recent.is_some() {
		return Ok(());
	}
	let alert = alerts::raise(
		db,
		alerts::DELIVERY_FAILED,
		json!({ "ticket_id": ticket.id, "number": ticket.number })
	)
	.await?;
	alerts::announce(&state.support_runtime, &alert);
	if let Some(owner) = owner_of(ticket) {
		push::notify(state, owner, PushKind::DeliveryFailed, ticket);
	}
	Ok(())
}

async fn settle_delivery_alerts(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let open = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(alerts::DELIVERY_FAILED))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.all(db)
		.await?;
	for alert in open {
		let ticket_id = alert
			.data
			.get("ticket_id")
			.and_then(Value::as_str)
			.and_then(|id| Uuid::parse_str(id).ok());
		let settled = match ticket_id {
			None => true,
			Some(id) => match tickets::by_id(db, id).await? {
				None => true,
				Some(ticket) if ticket.status == SupportTicketStatus::Closed => true,
				Some(_) => SupportDeliveries::find()
					.filter(support_deliveries::Column::TicketId.eq(id))
					.filter(
						support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver)
					)
					.filter(
						support_deliveries::Column::Status
							.eq(SupportDeliveryStatus::Sent)
					)
					.filter(support_deliveries::Column::AckedAt.gt(alert.created_at))
					.one(db)
					.await?
					.is_some()
			}
		};
		if settled {
			let resolved = alerts::resolve(db, alert).await?;
			alerts::announce(&state.support_runtime, &resolved);
		}
	}
	Ok(())
}

async fn settle_old_alerts(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let before = (Utc::now() - ALERT_TTL).fixed_offset();
	let old = SupportAlerts::find()
		.filter(
			support_alerts::Column::Kind
				.is_in([alerts::ADMIN_ALERT, alerts::ISSUE_ALERT])
		)
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.filter(support_alerts::Column::CreatedAt.lt(before))
		.all(db)
		.await?;
	for alert in old {
		let resolved = alerts::resolve(db, alert).await?;
		alerts::announce(&state.support_runtime, &resolved);
	}
	Ok(())
}

async fn sweep_overdue(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let settings = state.settings.get();
	let now = Utc::now();
	let pairs: Vec<(support_feed::Model, support_tickets::Model)> = SupportFeed::find()
		.find_also_related(SupportTickets)
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(
			Condition::any()
				.add(support_tickets::Column::Assignment.is_null())
				.add(support_tickets::Column::Assignment.eq(SupportAssignment::Agent))
				.add(support_tickets::Column::AssigneeId.is_null())
		)
		.all(db)
		.await?
		.into_iter()
		.filter_map(|(row, ticket)| ticket.map(|ticket| (row, ticket)))
		.collect();
	let ids: Vec<Uuid> = pairs.iter().map(|(_, ticket)| ticket.id).collect();
	let mut facts = facts(db, &ids, &settings.support_agent).await?;
	for (row, ticket) in pairs {
		let facts = facts.remove(&ticket.id).unwrap_or_default();
		let built = build(&ticket, &row, &facts, &settings, now);
		let Some(since) = built.waiting else {
			continue;
		};
		let Some(hours) = reached(built.limits, since, now) else {
			continue;
		};
		if built
			.overdue
			.is_some_and(|stored| i64::from(stored) >= hours)
		{
			continue;
		}
		let stored_hours = i16::try_from(hours).unwrap_or(i16::MAX);
		SupportFeed::update_many()
			.col_expr(
				support_feed::Column::OverdueHours,
				Expr::value(stored_hours)
			)
			.col_expr(support_feed::Column::OverdueSince, Expr::value(since))
			.col_expr(
				support_feed::Column::OverdueAt,
				Expr::value(now.fixed_offset())
			)
			.filter(support_feed::Column::TicketId.eq(ticket.id))
			.exec(db)
			.await?;
		refresh(state, ticket.id, true).await?;
		state.support_runtime.push().ticket(
			Audience::Subscribers,
			PushKind::Overdue,
			&ticket,
			Some(waiting_label(Some(since), now, hours))
		);
	}
	Ok(())
}

async fn drop_stale_rows(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let settings = state.settings.get();
	let now = Utc::now();
	let tickets: Vec<support_tickets::Model> = SupportFeed::find()
		.find_also_related(SupportTickets)
		.filter(
			Condition::any()
				.add(support_tickets::Column::Assignment.eq(SupportAssignment::Agent))
				.add(support_tickets::Column::Status.eq(SupportTicketStatus::Closed))
		)
		.all(db)
		.await?
		.into_iter()
		.filter_map(|(_, ticket)| ticket)
		.collect();
	let ids: Vec<Uuid> = tickets.iter().map(|ticket| ticket.id).collect();
	let mut facts = facts(db, &ids, &settings.support_agent).await?;
	for ticket in tickets {
		let facts = facts.remove(&ticket.id).unwrap_or_default();
		let reasons = reasons(&ticket, &facts, &settings, now);
		if !wanted(&ticket, &reasons, settings.support.feed_all_tickets, true) {
			SupportFeed::delete_by_id(ticket.id).exec(db).await?;
			publish_remove(state, ticket.id, is_appeal(&ticket));
		}
	}
	Ok(())
}

async fn resync(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let settings = state.settings.get();
	let mut ids: HashSet<Uuid> = SupportFeed::find()
		.select_only()
		.column(support_feed::Column::TicketId)
		.into_tuple::<Uuid>()
		.all(db)
		.await?
		.into_iter()
		.collect();
	let mut query = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed));
	if !settings.support.feed_all_tickets {
		query = query.filter(
			Condition::any()
				.add(
					Condition::all()
						.add(
							support_tickets::Column::Status.eq(SupportTicketStatus::Open)
						)
						.add(
							Condition::any()
								.add(support_tickets::Column::Assignment.is_null())
								.add(
									support_tickets::Column::Assignment
										.ne(SupportAssignment::Agent)
								)
						)
				)
				.add(support_tickets::Column::EscalatedAt.is_not_null())
				.add(
					support_tickets::Column::AgentPausedUntil
						.gt(Utc::now().fixed_offset())
				)
				.add(Expr::cust(DRAFT_EXISTS_SQL))
				.add(Expr::cust(APPROVAL_EXISTS_SQL))
				.add(Expr::cust(FLAG_EXISTS_SQL))
		);
	}
	ids.extend(query.into_tuple::<Uuid>().all(db).await?);
	for id in ids {
		refresh(state, id, true).await?;
	}
	Ok(())
}

fn mentioned(text: &str) -> Vec<String> {
	let mut names: Vec<String> = Vec::new();
	for (index, _) in text.match_indices('@') {
		let starts_word = text
			.get(..index)
			.and_then(|before| before.chars().next_back())
			.is_none_or(|previous| {
				!(previous.is_ascii_alphanumeric() || previous == '_')
			});
		if !starts_word {
			continue;
		}
		let name: String = text
			.get(index + 1..)
			.unwrap_or_default()
			.chars()
			.take_while(|next| next.is_ascii_alphanumeric() || *next == '_')
			.take(MAX_NAME + 1)
			.collect::<String>()
			.to_ascii_lowercase();
		if (MIN_NAME..=MAX_NAME).contains(&name.len()) && !names.contains(&name) {
			names.push(name);
		}
		if names.len() == MAX_MENTIONS {
			break;
		}
	}
	names
}

async fn mentions(
	state: &ApiState,
	ticket: &support_tickets::Model,
	message: &support_messages::Model
) -> SupportResult<()> {
	let db = &state.database;
	let text = state.support_runtime.cipher()?.decrypt(&message.content)?;
	let names = mentioned(&text);
	if names.is_empty() {
		return Ok(());
	}
	let author = message.author_user_id;
	let users: Vec<i32> = User::find()
		.select_only()
		.column(user::Column::Id)
		.filter(Expr::cust_with_values(
			"lower(\"user\".username) = ANY($1)",
			[names]
		))
		.into_tuple::<i32>()
		.all(db)
		.await?
		.into_iter()
		.filter(|&id| Some(id) != author)
		.collect();
	if users.is_empty() {
		return Ok(());
	}
	let name = match author {
		Some(id) => User::find_by_id(id)
			.one(db)
			.await?
			.and_then(|author| author.username),
		None => None
	}
	.unwrap_or_else(|| "Someone".to_owned());
	state.support_runtime.push().ticket(
		Audience::Users(users),
		PushKind::Mention,
		ticket,
		Some(format!(
			"{name} mentioned you on ticket #{}.",
			ticket.number
		))
	);
	Ok(())
}

async fn message_pushes(
	state: &ApiState,
	ticket_id: Uuid,
	data: &Value,
	seen: &Cache<i64, ()>
) -> SupportResult<()> {
	if !state.support_runtime.push().configured() {
		return Ok(());
	}
	let Some(message_id) = data.get("message_id").and_then(Value::as_i64) else {
		return Ok(());
	};
	let deleted = data.get("deleted").and_then(Value::as_bool) == Some(true);
	if deleted || seen.contains_key(&message_id) {
		return Ok(());
	}
	seen.insert(message_id, ()).await;
	let db = &state.database;
	let Some(message) = SupportMessages::find_by_id(message_id).one(db).await? else {
		return Ok(());
	};
	if message.ticket_id != ticket_id
		|| message.deleted_at.is_some()
		|| message
			.edited_at
			.is_some_and(|edited_at| edited_at > message.created_at)
		|| message.awaiting_choice
	{
		return Ok(());
	}
	let Some(ticket) = tickets::by_id(db, ticket_id).await? else {
		return Ok(());
	};
	let owner = owner_of(&ticket);
	let push = state.support_runtime.push();
	match (message.author_kind, message.internal) {
		(SupportAuthorKind::Contact, false) | (SupportAuthorKind::Staff, false) => {
			let mut users: Vec<i32> = owner.into_iter().collect();
			let watchers: Vec<i32> = SupportWatchers::find()
				.select_only()
				.column(support_watchers::Column::UserId)
				.filter(support_watchers::Column::TicketId.eq(ticket.id))
				.into_tuple()
				.all(db)
				.await?;
			for watcher in watchers {
				if !users.contains(&watcher) {
					users.push(watcher);
				}
			}
			users.retain(|user| message.author_user_id != Some(*user));
			if !users.is_empty() {
				push.ticket(Audience::Users(users), PushKind::OwnerReply, &ticket, None);
			}
		}
		(SupportAuthorKind::Staff, true) => mentions(state, &ticket, &message).await?,
		_ => {}
	}
	Ok(())
}

async fn on_event(state: &ApiState, event: &StaffEvent, seen: &Cache<i64, ()>) {
	if event.ticket_id.is_nil() {
		return;
	}
	match event.name {
		"ticket_created" | "ticket_updated" | "link_approval" => {
			logged("feed refresh", refresh(state, event.ticket_id, false).await);
		}
		"message" => {
			logged("feed refresh", refresh(state, event.ticket_id, false).await);
			logged(
				"message pushes",
				message_pushes(state, event.ticket_id, &event.data, seen).await
			);
		}
		_ => {}
	}
}

fn logged<E: Display>(what: &str, result: Result<(), E>) -> bool {
	match result {
		Ok(()) => true,
		Err(error) => {
			tracing::warn!(%error, what, "a support feed job failed");
			false
		}
	}
}

async fn tick(state: &ApiState, ticks: u32) {
	logged("overdue feed items", sweep_overdue(state).await);
	logged("stale feed items", drop_stale_rows(state).await);
	logged("delivery alerts", settle_delivery_alerts(state).await);
	logged("old alerts", settle_old_alerts(state).await);
	logged("escalation alerts", escalation::sweep(state).await);
	if ticks.is_multiple_of(PRUNE_EVERY) {
		logged("push subscriptions", push::prune(&state.database).await);
	}
}

async fn next_job(jobs: &mut Option<UnboundedReceiver<Job>>) -> Option<Job> {
	match jobs {
		Some(receiver) => receiver.recv().await,
		None => pending().await
	}
}

pub(in crate::api) fn spawn_feed_worker(state: ApiState) {
	tokio::spawn(async move {
		let mut events = state.support_runtime.staff_events().subscribe();
		let mut jobs = state.support_runtime.push().take_jobs();
		let mut pusher = Pusher::default();
		let seen: Cache<i64, ()> = Cache::builder()
			.time_to_live(SEEN_TTL)
			.max_capacity(SEEN_CAPACITY)
			.build();
		let mut interval = tokio::time::interval(TICK);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		let mut ticks: u32 = 0;
		let mut synced = false;
		loop {
			tokio::select! {
				received = events.recv() => match received {
					Ok(event) => on_event(&state, &event, &seen).await,
					Err(RecvError::Lagged(_)) => synced = false,
					Err(RecvError::Closed) => return
				},
				Some(job) = next_job(&mut jobs) => pusher.handle(&state, job).await,
				_ = interval.tick() => {
					if state.support_runtime.cipher().is_err() {
						continue;
					}
					if !synced {
						synced = logged("feed resync", resync(&state).await);
					}
					tick(&state, ticks).await;
					pusher.tidy();
					ticks = ticks.wrapping_add(1);
				}
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, Utc};
	use serde_json::json;

	use super::{
		HANDOFF_OVERDUE,
		WAITING_OVERDUE,
		asked_of,
		mentioned,
		reached,
		waiting_label
	};

	#[test]
	fn mentions_need_a_word_start_and_a_minecraft_name() {
		assert_eq!(
			mentioned("@Steve can you look? cc @alex_2 and @Steve again"),
			vec!["steve".to_owned(), "alex_2".to_owned()]
		);
		assert!(mentioned("mail me at someone@example.com").is_empty());
		assert!(
			mentioned("@ab is too short, @averyveryverylongname too long").is_empty()
		);
		assert_eq!(mentioned("(@Notch)"), vec!["notch".to_owned()]);
	}

	#[test]
	fn overdue_steps_follow_the_real_wait() {
		let now = Utc::now();
		let since = (now - TimeDelta::hours(5)).fixed_offset();
		assert_eq!(reached(&HANDOFF_OVERDUE, since, now), Some(4));
		assert_eq!(reached(&WAITING_OVERDUE, since, now), None);
		let long = (now - TimeDelta::hours(30)).fixed_offset();
		assert_eq!(reached(&HANDOFF_OVERDUE, long, now), Some(24));
		assert_eq!(reached(&[], long, now), None);
		assert_eq!(waiting_label(Some(since), now, 4), "Waiting 5 h");
		assert_eq!(waiting_label(None, now, 24), "Waiting 24 h");
	}

	#[test]
	fn only_agent_escalations_name_who_was_asked() {
		let agent = json!({
			"action": "escalate",
			"run_id": "0192f0aa-0000-7000-8000-000000000001",
			"notified_user_id": 7,
			"note_message_id": 42
		});
		assert_eq!(asked_of(&agent), Some(7));
		let staff = json!({ "action": "escalate", "notified_user_id": 7 });
		assert_eq!(asked_of(&staff), None);
		let unreachable = json!({
			"action": "escalate",
			"run_id": "0192f0aa-0000-7000-8000-000000000001",
			"notified_user_id": null
		});
		assert_eq!(asked_of(&unreachable), None);
		let cleared = json!({ "action": "cleared", "by": "maintainer" });
		assert_eq!(asked_of(&cleared), None);
	}
}
