use std::{sync::LazyLock, time::Duration};

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	github_webhook_deliveries,
	prelude::*,
	sea_orm_active_enums::{
		SupportAuthorKind,
		SupportChoiceOutcome,
		SupportDeliveryStatus,
		SupportResolution,
		SupportTicketStatus
	},
	support_attachments,
	support_contacts,
	support_deliveries,
	support_dm_choices,
	support_messages,
	support_pointer_replies,
	support_read_log,
	support_tickets,
	user
};
use s3::error::S3Error;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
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
	QueryTrait,
	RelationTrait,
	Set,
	Statement,
	TransactionTrait,
	sea_query::{Expr, LockBehavior, LockType, SelectStatement}
};
use serde_json::json;
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportResult,
			agent::{
				approvals,
				audit,
				canary,
				org_usage,
				pacing,
				quality,
				regression,
				watchdog
			},
			bridge::announce_settled,
			choices::{self, Decided},
			contacts,
			copy,
			discord,
			guardrails::{self, Problem},
			intake::Context,
			limits::AltFacts,
			messages,
			ownership,
			player::{announce_messages, announce_ticket},
			realtime,
			rules,
			screening,
			settings::{SupportAgentSettings, SupportClockSettings},
			solve_check::{self, By, Check, Choice},
			staff::{exports, pause},
			test_builds,
			tickets
		}
	},
	utils::encryption::MessageCipher
};

const CLOCK_INTERVAL: Duration = Duration::from_secs(60);
const RETENTION_INTERVAL: Duration = Duration::from_secs(60 * 60);
const BATCH: u64 = 100;
const PRUNE_BATCH: u64 = 1000;
const PRUNE_ROUNDS: usize = 20;
const PURGE_BATCH: u64 = 1000;
const QUEUE_PURGES_SQL: &str = "INSERT INTO support_storage_purges (s3_key) SELECT \
	unnest($1::text[]) ON CONFLICT DO NOTHING";
const CLEAR_PURGES_SQL: &str =
	"DELETE FROM support_storage_purges WHERE s3_key = ANY($1)";
const PENDING_PURGES_SQL: &str =
	"SELECT s3_key FROM support_storage_purges ORDER BY created_at LIMIT $1";
const DAY_SECS: u64 = 24 * 60 * 60;
const POINTER_REPLY_DAYS: u32 = 14;

const REPLY_AT_SQL: &str = concat!(
	"COALESCE(support_tickets.last_reply_at, (SELECT max(m.created_at) ",
	"FROM support_messages m WHERE m.ticket_id = support_tickets.id ",
	"AND m.author_kind IN ('staff', 'agent') AND NOT m.internal ",
	"AND m.delivery = 'sent' AND (m.draft_state IS NULL OR m.draft_state = 'sent')), ",
	"support_tickets.updated_at) <= $1"
);
/// The tickets `tracked::keep_owed` would let resolve or would reopen when a
/// player stays quiet. The rest only stay as they are, so a sweep that took
/// them would fill every batch with them.
pub(super) const RESOLVABLE_SQL: &str = concat!(
	"((support_tickets.snoozed_until IS NULL AND support_tickets.snooze_release IS NULL ",
	"AND EXISTS (SELECT 1 FROM support_tracked_issues i ",
	"WHERE i.ticket_id = support_tickets.id AND i.state = 'open')) ",
	"OR NOT (EXISTS (SELECT 1 FROM support_tracked_issues i ",
	"WHERE i.ticket_id = support_tickets.id AND (i.state = 'open' ",
	"OR (i.state <> 'done' AND i.snooze_release IS NOT NULL))) ",
	"OR (support_tickets.assignment IS NOT DISTINCT FROM 'agent' AND EXISTS (SELECT 1 ",
	"FROM support_messages m WHERE m.ticket_id = support_tickets.id ",
	"AND m.author_kind = 'agent' AND m.deleted_at IS NULL ",
	"AND (m.delivery = 'held' OR (m.draft_state = 'pending' ",
	"AND m.delivery <> 'dropped'))))))"
);
const ASKED_SQL: &str = "support_tickets.solve_check->>'asked_at' IS NOT NULL";
const UNASKED_SQL: &str = concat!(
	"support_tickets.solve_check->>'asked_at' IS NULL ",
	"AND (support_tickets.solve_check->>'started_at')::timestamptz <= $1"
);

static BOOTED: LazyLock<DateTime<Utc>> = LazyLock::new(Utc::now);

const HAS_ATTACHMENTS_SQL: &str = concat!(
	"EXISTS (SELECT 1 FROM support_messages m ",
	"JOIN support_attachments a ON a.message_id = m.id ",
	"WHERE m.ticket_id = support_tickets.id)"
);

pub(in crate::api) fn spawn_support_sweepers(state: ApiState) {
	LazyLock::force(&BOOTED);
	screening::spawn_screening_worker(
		state.clone(),
		state.support_runtime.agent_events().screen_wake()
	);
	audit::spawn_audit(state.clone());
	org_usage::spawn_usage_pull(state.clone());
	quality::spawn_quality_check(state.clone());
	canary::spawn_canary_check(state.clone());
	let clocks = state.clone();
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(CLOCK_INTERVAL);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			if clocks.support_runtime.cipher().is_err() {
				continue;
			}
			if run_clocks(&clocks).await {
				clocks.support_runtime.stream().wake();
			}
		}
	});
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(RETENTION_INTERVAL);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			if state.support_runtime.cipher().is_err() {
				continue;
			}
			run_retention(&state).await;
		}
	});
}

async fn run_clocks(state: &ApiState) -> bool {
	let mut enqueued = logged("greeting-only holds", sweep_greetings(state).await);
	enqueued |= logged("solved checks", sweep_solve_checks(state).await);
	logged("reply clocks", sweep_reply_clocks(state).await);
	enqueued |= logged("pending clocks", sweep_pending(state).await);
	enqueued |= logged("choice timeouts", sweep_choices(state).await);
	enqueued |= logged("solved ticket closes", sweep_closes(state).await);
	enqueued |= logged("claim releases", ownership::sweep(state).await);
	enqueued |= logged("agent pauses", pause::sweep(state).await);
	enqueued |= logged("agent watchdog", watchdog::sweep(state, *BOOTED).await);
	enqueued |= logged("link approvals", approvals::expire(state).await);
	logged("agent pacing", pacing::refresh(state).await.map(|()| false));
	enqueued
}

async fn run_retention(state: &ApiState) {
	logged("closed ticket retention", sweep_closed_tickets(state).await);
	logged("attachment retention", sweep_old_attachments(state).await);
	logged("row retention", prune_rows(state).await);
	logged("data exports", exports::sweep(state).await);
	logged("regression case retention", regression::sweep(state).await);
	logged("storage purges", sweep_purges(state).await);
}

fn logged(sweep: &str, result: SupportResult<bool>) -> bool {
	match result {
		Ok(enqueued) => enqueued,
		Err(error) => {
			tracing::warn!(sweep, error = %error, "a support sweep failed");
			false
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingStep {
	Remind,
	NoReply,
	HardLimit
}

fn pending_step(
	now: DateTime<Utc>,
	clocks: &SupportClockSettings,
	pending_since: Option<DateTime<Utc>>,
	reminded: bool,
	replied_at: DateTime<Utc>
) -> Option<PendingStep> {
	let passed = |since: DateTime<Utc>, secs: u64| since <= before(now, secs);
	match pending_since {
		Some(since) if passed(since, clocks.pending_resolve_secs) =>
			Some(PendingStep::NoReply),
		_ if passed(replied_at, clocks.pending_hard_limit_secs) =>
			Some(PendingStep::HardLimit),
		Some(since) if !reminded && passed(since, clocks.pending_reminder_secs) =>
			Some(PendingStep::Remind),
		_ => None
	}
}

fn before(now: DateTime<Utc>, secs: u64) -> DateTime<Utc> {
	i64::try_from(secs)
		.ok()
		.and_then(TimeDelta::try_seconds)
		.and_then(|span| now.checked_sub_signed(span))
		.unwrap_or(DateTime::<Utc>::MIN_UTC)
}

fn days_before(now: DateTime<Utc>, days: u32) -> DateTime<FixedOffset> {
	before(now, u64::from(days) * DAY_SECS).fixed_offset()
}

struct Who {
	contact: support_contacts::Model,
	user: Option<user::Model>
}

async fn who(db: &impl ConnectionTrait, contact_id: Uuid) -> Result<Option<Who>, DbErr> {
	let Some(contact) = contacts::by_id(db, contact_id).await? else {
		return Ok(None);
	};
	let user = match contact.user_id {
		Some(user_id) => User::find_by_id(user_id).one(db).await?,
		None => None
	};
	Ok(Some(Who { contact, user }))
}

struct Swept {
	ticket: support_tickets::Model,
	lines: Vec<support_messages::Model>,
	queued: bool,
	wake: Option<&'static str>
}

impl Swept {
	async fn announce(self, state: &ApiState, who: &Who) -> bool {
		let events = state.support_runtime.staff_events();
		events.ticket_updated(&self.ticket);
		events.messages(&self.ticket, &self.lines);
		if let Some(wake) = self.wake {
			state
				.support_runtime
				.agent_events()
				.wake(&self.ticket, wake);
		}
		if let Some(user) = &who.user {
			announce_messages(state, user, &self.ticket, self.lines).await;
			announce_ticket(state, user, &self.ticket).await;
		}
		self.queued
	}
}

async fn locked(
	db: &impl ConnectionTrait,
	id: Uuid,
	condition: Condition
) -> Result<Option<support_tickets::Model>, DbErr> {
	SupportTickets::find_by_id(id)
		.filter(condition)
		.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
		.one(db)
		.await
}

async fn ticket_ids(
	db: &impl ConnectionTrait,
	condition: Condition,
	order: support_tickets::Column
) -> Result<Vec<Uuid>, DbErr> {
	SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(condition)
		.order_by_asc(order)
		.limit(BATCH)
		.into_tuple()
		.all(db)
		.await
}

async fn each_ticket<F, Fut>(ids: Vec<Uuid>, sweep: &str, mut run: F) -> bool
where
	F: FnMut(Uuid) -> Fut,
	Fut: Future<Output = SupportResult<bool>>
{
	let mut enqueued = false;
	for id in ids {
		match run(id).await {
			Ok(queued) => enqueued |= queued,
			Err(error) => {
				tracing::warn!(sweep, %id, error = %error, "a support sweep skipped one");
			}
		}
	}
	enqueued
}

enum CauseLine {
	Skipped,
	Sent(String),
	Dropped(Problem)
}

fn cause_line(
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> CauseLine {
	let Some(stored) = ticket.agent_notes.as_deref() else {
		return CauseLine::Skipped;
	};
	let notes = if MessageCipher::key_id_of(stored).is_some() {
		match cipher.decrypt(stored) {
			Ok(notes) => notes,
			Err(error) => {
				tracing::warn!(error = %error, "couldn't open agent notes for a no-reply close");
				return CauseLine::Skipped;
			}
		}
	} else {
		stored.to_owned()
	};
	match guardrails::likely_cause_line(&notes, agent) {
		Ok(Some(line)) => CauseLine::Sent(line),
		Ok(None) => CauseLine::Skipped,
		Err(problem) => CauseLine::Dropped(problem)
	}
}

async fn resolve_no_reply(
	db: &impl ConnectionTrait,
	state: &ApiState,
	who: &Who,
	ticket: support_tickets::Model,
	reason: &str,
	line: &str,
	cause: CauseLine
) -> SupportResult<Swept> {
	let cipher = state.support_runtime.cipher()?;
	let resolution = SupportResolution::NoReply;
	let resolved =
		match tickets::auto_resolve(db, ticket, resolution, None, None, reason, true)
			.await?
		{
			Ok(resolved) => resolved,
			Err(kept) =>
				return Ok(Swept {
					ticket: kept.ticket,
					lines: Vec::new(),
					queued: false,
					wake: kept.wake
				}),
		};
	let mut lines = vec![messages::system_line(db, cipher, resolved.id, line).await?];
	let discord_text = match &cause {
		CauseLine::Sent(cause) => {
			lines.push(messages::system_line(db, cipher, resolved.id, cause).await?);
			format!("{}\n{cause}", copy::MARKED_NO_REPLY)
		}
		CauseLine::Dropped(problem) => {
			let note = copy::likely_cause_dropped(problem.code());
			lines.push(messages::system_note(db, cipher, resolved.id, &note).await?);
			copy::MARKED_NO_REPLY.to_owned()
		}
		CauseLine::Skipped => copy::MARKED_NO_REPLY.to_owned()
	};
	let queued =
		discord::solved_line(db, cipher, &who.contact, &resolved, &discord_text, false)
			.await?;
	Ok(Swept {
		ticket: resolved,
		lines,
		queued: queued.is_some(),
		wake: None
	})
}

fn greeting_held(cutoff: DateTime<FixedOffset>) -> Condition {
	Condition::all()
		.add(support_tickets::Column::Status.eq(SupportTicketStatus::Pending))
		.add(support_tickets::Column::SolveCheck.is_null())
		.add(support_tickets::Column::GreetingHoldAt.lte(cutoff))
		.add(Expr::cust(RESOLVABLE_SQL))
}

async fn sweep_greetings(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let clocks = &settings.support.clocks;
	let cutoff = before(Utc::now(), clocks.greeting_only_secs).fixed_offset();
	let ids = ticket_ids(
		&state.database,
		greeting_held(cutoff),
		support_tickets::Column::GreetingHoldAt
	)
	.await?;
	Ok(each_ticket(ids, "greeting-only holds", |id| {
		greeting_one(state, id, cutoff)
	})
	.await)
}

async fn greeting_one(
	state: &ApiState,
	id: Uuid,
	cutoff: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let txn = state.database.begin().await?;
	let Some(ticket) = locked(&txn, id, greeting_held(cutoff)).await? else {
		return Ok(false);
	};
	let Some(who) = who(&txn, ticket.contact_id).await? else {
		return Ok(false);
	};
	let swept = resolve_no_reply(
		&txn,
		state,
		&who,
		ticket,
		"greeting_only",
		copy::NO_REPLY_IN_GAME,
		CauseLine::Skipped
	)
	.await?;
	txn.commit().await?;
	Ok(swept.announce(state, &who).await)
}

async fn sweep_reply_clocks(state: &ApiState) -> SupportResult<bool> {
	let waiting: Vec<(Uuid, Uuid)> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.column(user::Column::MinecraftUuid)
		.inner_join(SupportContacts)
		.join(JoinType::InnerJoin, support_contacts::Relation::User.def())
		.filter(support_tickets::Column::Status.eq(SupportTicketStatus::Pending))
		.filter(support_tickets::Column::PendingSince.is_null())
		.into_tuple()
		.all(&state.database)
		.await?;
	let mut ids = Vec::new();
	for (id, owner) in waiting {
		if realtime::client_connected(state, owner).await {
			ids.push(id);
		}
	}
	Ok(each_ticket(ids, "reply clocks", |id| reply_clock_one(state, id)).await)
}

async fn reply_clock_one(state: &ApiState, id: Uuid) -> SupportResult<bool> {
	let db = &state.database;
	let Some(ticket) = tickets::by_id(db, id).await? else {
		return Ok(false);
	};
	let Some(reply_id) = realtime::latest_reply_id(db, id).await? else {
		return Ok(false);
	};
	let on_discord = SupportDeliveries::find()
		.filter(support_deliveries::Column::MessageId.eq(reply_id))
		.count(db)
		.await?
		> 0;
	if !on_discord {
		tickets::start_pending_clock(db, &ticket).await?;
	}
	Ok(false)
}

fn waiting_on_contact() -> Condition {
	Condition::all()
		.add(support_tickets::Column::Status.eq(SupportTicketStatus::Pending))
		.add(support_tickets::Column::SolveCheck.is_null())
		.add(support_tickets::Column::GreetingHoldAt.is_null())
}

/// Picks tickets the way [`pending_step`] does: past a resolve time there is no
/// reminder.
pub(super) fn pending_due(
	now: DateTime<Utc>,
	clocks: &SupportClockSettings
) -> Condition {
	let resolve = Condition::any()
		.add(
			support_tickets::Column::PendingSince
				.lte(before(now, clocks.pending_resolve_secs).fixed_offset())
		)
		.add(Expr::cust_with_values(REPLY_AT_SQL, [before(
			now,
			clocks.pending_hard_limit_secs
		)
		.fixed_offset()]));
	let due = Condition::any()
		.add(
			Condition::all()
				.add(resolve.clone())
				.add(Expr::cust(RESOLVABLE_SQL))
		)
		.add(
			Condition::all()
				.add(resolve.not())
				.add(support_tickets::Column::RemindedAt.is_null())
				.add(
					support_tickets::Column::PendingSince
						.lte(before(now, clocks.pending_reminder_secs).fixed_offset())
				)
		);
	waiting_on_contact().add(due)
}

async fn sweep_pending(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let ids = ticket_ids(
		&state.database,
		pending_due(Utc::now(), &settings.support.clocks),
		support_tickets::Column::UpdatedAt
	)
	.await?;
	Ok(each_ticket(ids, "pending clocks", |id| pending_one(state, id)).await)
}

async fn replied_at(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<DateTime<Utc>, DbErr> {
	if let Some(at) = ticket.last_reply_at {
		return Ok(at.with_timezone(&Utc));
	}
	let latest = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(
			support_messages::Column::AuthorKind
				.is_in([SupportAuthorKind::Staff, SupportAuthorKind::Agent])
		)
		.filter(messages::player_visible())
		.order_by_desc(support_messages::Column::CreatedAt)
		.one(db)
		.await?;
	Ok(latest
		.map_or(ticket.updated_at, |message| message.created_at)
		.with_timezone(&Utc))
}

async fn pending_one(state: &ApiState, id: Uuid) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let Some(ticket) = locked(&txn, id, waiting_on_contact()).await? else {
		return Ok(false);
	};
	let now = Utc::now();
	let replied = replied_at(&txn, &ticket).await?;
	let Some(step) = pending_step(
		now,
		&settings.support.clocks,
		ticket.pending_since.map(|at| at.with_timezone(&Utc)),
		ticket.reminded_at.is_some(),
		replied
	) else {
		return Ok(false);
	};
	let Some(who) = who(&txn, ticket.contact_id).await? else {
		return Ok(false);
	};
	let taken_over = match step {
		PendingStep::Remind => None,
		PendingStep::NoReply | PendingStep::HardLimit =>
			solve_check::taken_over_choice(&txn, &ticket).await?,
	};
	if let Some(choice) = taken_over {
		let solved = solve_check::resolve_with(
			&txn,
			cipher,
			&who.contact,
			ticket,
			None,
			choice,
			By::Unanswered,
			"solve_check_takeover"
		)
		.await?;
		txn.commit().await?;
		let swept = Swept {
			ticket: solved.ticket,
			lines: solved.lines,
			queued: solved.queued,
			wake: solved.wake
		};
		return Ok(swept.announce(state, &who).await);
	}
	let swept = match step {
		PendingStep::Remind => {
			let mut active: support_tickets::ActiveModel = ticket.into();
			active.reminded_at = Set(Some(now.fixed_offset()));
			let ticket = active.update(&txn).await?;
			if contacts::block_of(&who.contact, who.user.as_ref()).is_some() {
				txn.commit().await?;
				return Ok(false);
			}
			let reminder = copy::PENDING_REMINDER;
			let line = messages::system_line(&txn, cipher, ticket.id, reminder).await?;
			let queued =
				discord::line(&txn, cipher, &who.contact, &ticket, reminder, json!([]))
					.await?;
			Swept {
				ticket,
				lines: vec![line],
				queued: queued.is_some(),
				wake: None
			}
		}
		PendingStep::NoReply => {
			let cause = cause_line(cipher, &settings.support_agent, &ticket);
			resolve_no_reply(
				&txn,
				state,
				&who,
				ticket,
				"no_reply",
				copy::NO_REPLY_IN_GAME,
				cause
			)
			.await?
		}
		PendingStep::HardLimit => {
			let cause = cause_line(cipher, &settings.support_agent, &ticket);
			let line = copy::no_reply_hard_limit_line(
				settings.support.clocks.pending_hard_limit_secs
			);
			resolve_no_reply(&txn, state, &who, ticket, "hard_limit", &line, cause)
				.await?
		}
	};
	txn.commit().await?;
	Ok(swept.announce(state, &who).await)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SolveStep {
	NoTurn,
	Timeout,
	HardLimit
}

impl SolveStep {
	fn ending(self, check: &Check) -> (Choice, By, &'static str) {
		match self {
			Self::NoTurn => (check.choice, By::Unanswered, "solve_check_no_turn"),
			Self::Timeout => (Choice::SelfResolved, By::Silence, "solve_check_timeout"),
			Self::HardLimit =>
				(Choice::SelfResolved, By::Silence, "solve_check_hard_limit"),
		}
	}
}

fn solve_step(
	now: DateTime<Utc>,
	clocks: &SupportClockSettings,
	check: &Check,
	pending_since: Option<DateTime<Utc>>,
	replied_at: DateTime<Utc>,
	watchdog: Option<DateTime<Utc>>
) -> Option<SolveStep> {
	let Some(asked_at) = check.asked_at else {
		let started = check.started_at.map(|at| at.with_timezone(&Utc));
		return match (watchdog, started) {
			(Some(cutoff), Some(started)) if started <= cutoff => Some(SolveStep::NoTurn),
			_ => None
		};
	};
	let passed = |since: DateTime<Utc>, secs: u64| since <= before(now, secs);
	let replied_at = replied_at.max(asked_at.with_timezone(&Utc));
	match pending_since {
		Some(since) if passed(since, clocks.pending_resolve_secs) =>
			Some(SolveStep::Timeout),
		_ if passed(replied_at, clocks.pending_hard_limit_secs) =>
			Some(SolveStep::HardLimit),
		_ => None
	}
}

fn watchdog_cutoff(
	now: DateTime<Utc>,
	agent: &SupportAgentSettings
) -> Option<DateTime<Utc>> {
	let window = agent
		.quiet_window_secs
		.saturating_add(agent.watchdog_minutes.saturating_mul(60));
	let cutoff = before(now, window);
	(*BOOTED <= cutoff).then_some(cutoff)
}

fn checking() -> Condition {
	Condition::all()
		.add(support_tickets::Column::Status.eq(SupportTicketStatus::Pending))
		.add(support_tickets::Column::SolveCheck.is_not_null())
}

async fn sweep_solve_checks(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let clocks = &settings.support.clocks;
	let now = Utc::now();
	let asked = Expr::cust(ASKED_SQL);
	let mut due = Condition::any()
		.add(
			Condition::all().add(asked.clone()).add(
				support_tickets::Column::PendingSince
					.lte(before(now, clocks.pending_resolve_secs).fixed_offset())
			)
		)
		.add(
			Condition::all()
				.add(asked)
				.add(Expr::cust_with_values(REPLY_AT_SQL, [before(
					now,
					clocks.pending_hard_limit_secs
				)
				.fixed_offset()]))
		);
	if let Some(cutoff) = watchdog_cutoff(now, &settings.support_agent) {
		due = due.add(Expr::cust_with_values(UNASKED_SQL, [cutoff.fixed_offset()]));
	}
	let ids = ticket_ids(
		&state.database,
		checking().add(due),
		support_tickets::Column::UpdatedAt
	)
	.await?;
	Ok(each_ticket(ids, "solved checks", |id| solve_one(state, id)).await)
}

async fn solve_one(state: &ApiState, id: Uuid) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let Some(ticket) = locked(&txn, id, checking()).await? else {
		return Ok(false);
	};
	let Some(check) = solve_check::read(&ticket) else {
		return Ok(false);
	};
	let now = Utc::now();
	let replied = replied_at(&txn, &ticket).await?;
	let Some(step) = solve_step(
		now,
		&settings.support.clocks,
		&check,
		ticket.pending_since.map(|at| at.with_timezone(&Utc)),
		replied,
		watchdog_cutoff(now, &settings.support_agent)
	) else {
		return Ok(false);
	};
	let Some(who) = who(&txn, ticket.contact_id).await? else {
		return Ok(false);
	};
	let (choice, by, reason) = step.ending(&check);
	let solved = solve_check::resolve_with(
		&txn,
		cipher,
		&who.contact,
		ticket,
		None,
		choice,
		by,
		reason
	)
	.await?;
	txn.commit().await?;
	let swept = Swept {
		ticket: solved.ticket,
		lines: solved.lines,
		queued: solved.queued,
		wake: solved.wake
	};
	Ok(swept.announce(state, &who).await)
}

async fn sweep_choices(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let timeout = settings.support.clocks.choice_timeout_secs;
	let expired = choices::expired(&state.database, timeout).await?;
	let ids: Vec<Uuid> = expired.into_iter().map(|choice| choice.id).collect();
	Ok(each_ticket(ids, "choice timeouts", |id| choice_one(state, id)).await)
}

async fn choice_one(state: &ApiState, id: Uuid) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let Some(peek) = SupportDmChoices::find_by_id(id).one(&txn).await? else {
		return Ok(false);
	};
	if contacts::lock(&txn, peek.contact_id).await?.is_none() {
		return Ok(false);
	}
	let Some(choice) = SupportDmChoices::find_by_id(id)
		.filter(support_dm_choices::Column::Outcome.is_null())
		.filter(support_dm_choices::Column::ContactId.eq(peek.contact_id))
		.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
		.one(&txn)
		.await?
	else {
		return Ok(false);
	};
	let Some(who) = who(&txn, choice.contact_id).await? else {
		return Ok(false);
	};
	let context = Context {
		cipher,
		settings: &settings.support,
		agent: &settings.support_agent,
		contact: &who.contact,
		user: who.user.as_ref(),
		alt: Some(AltFacts {
			guild_joined_at: who
				.contact
				.guild_joined_at
				.map(|joined| joined.with_timezone(&Utc))
		})
	};
	let decided =
		choices::decide_as_new(&txn, &context, choice, SupportChoiceOutcome::TimeoutNew)
			.await?;
	txn.commit().await?;
	match &decided {
		Decided::Refused(refused) =>
			choices::delete_dropped(state, &refused.dropped_keys).await,
		Decided::Opened(opened) => {
			state
				.support_runtime
				.staff_events()
				.ticket_created(&opened.ticket);
			rules::spawn_for_rows(state, opened.ticket.id, &opened.rows);
			if let Some(user) = &who.user {
				announce_messages(state, user, &opened.ticket, opened.rows.clone())
					.await;
				announce_ticket(state, user, &opened.ticket).await;
			}
		}
	}
	Ok(true)
}

fn closable(cutoff: DateTime<FixedOffset>) -> Condition {
	Condition::all()
		.add(support_tickets::Column::Status.eq(SupportTicketStatus::Resolved))
		.add(support_tickets::Column::ResolvedAt.lte(cutoff))
}

async fn sweep_closes(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let clocks = &settings.support.clocks;
	let cutoff = before(Utc::now(), clocks.resolved_close_secs).fixed_offset();
	let ids = ticket_ids(
		&state.database,
		closable(cutoff),
		support_tickets::Column::ResolvedAt
	)
	.await?;
	Ok(each_ticket(ids, "solved ticket closes", |id| {
		close_one(state, id, cutoff)
	})
	.await)
}

async fn close_one(
	state: &ApiState,
	id: Uuid,
	cutoff: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let Some(peek) = tickets::by_id(&txn, id).await? else {
		return Ok(false);
	};
	if contacts::lock(&txn, peek.contact_id).await?.is_none() {
		return Ok(false);
	}
	let Some(ticket) = locked(
		&txn,
		id,
		closable(cutoff).add(support_tickets::Column::ContactId.eq(peek.contact_id))
	)
	.await?
	else {
		return Ok(false);
	};
	let Some(who) = who(&txn, ticket.contact_id).await? else {
		return Ok(false);
	};
	let (closed, orphans) =
		tickets::close(&txn, ticket, None, None, "auto_close").await?;
	let line = messages::system_line(&txn, cipher, closed.id, copy::CLOSED_LINE).await?;
	let enqueued = !orphans.is_empty();
	let context = Context {
		cipher,
		settings: &settings.support,
		agent: &settings.support_agent,
		contact: &who.contact,
		user: who.user.as_ref(),
		alt: None
	};
	let settled = choices::settle(&txn, &context, orphans).await?;
	txn.commit().await?;
	choices::delete_dropped(state, &settled.dropped_keys).await;
	let events = state.support_runtime.staff_events();
	events.settled(&settled);
	rules::spawn_for_settled(state, &settled);
	if let Some(user) = &who.user {
		announce_settled(state, user, &settled).await;
	}
	let swept = Swept {
		ticket: closed,
		lines: vec![line],
		queued: enqueued,
		wake: None
	};
	Ok(swept.announce(state, &who).await)
}

fn expired_closed(cutoff: DateTime<FixedOffset>) -> Condition {
	Condition::all()
		.add(support_tickets::Column::Status.eq(SupportTicketStatus::Closed))
		.add(support_tickets::Column::ClosedAt.lte(cutoff))
}

pub(super) fn message_ids(ticket_id: Uuid) -> SelectStatement {
	SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.into_query()
}

pub(super) async fn stored_keys(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Vec<String>, DbErr> {
	let messages = message_ids(ticket_id);
	let keys: Vec<Option<String>> = SupportAttachments::find()
		.select_only()
		.column(support_attachments::Column::S3Key)
		.filter(support_attachments::Column::MessageId.in_subquery(messages))
		.filter(support_attachments::Column::S3Key.is_not_null())
		.into_tuple()
		.all(db)
		.await?;
	Ok(keys.into_iter().flatten().collect())
}

pub(super) async fn delete_objects(state: &ApiState, keys: &[String]) -> Vec<String> {
	let mut failed = Vec::new();
	for key in keys {
		match state.s3_bucket.delete_object(key).await {
			Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => {}
			Err(error) => {
				tracing::warn!(error = %error, "couldn't delete a support file from storage");
				failed.push(key.clone());
			}
		}
	}
	failed
}

pub(super) async fn queue_purges(
	db: &impl ConnectionTrait,
	keys: &[String]
) -> Result<(), DbErr> {
	if keys.is_empty() {
		return Ok(());
	}
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		QUEUE_PURGES_SQL,
		[keys.to_vec().into()]
	))
	.await?;
	Ok(())
}

pub(super) async fn purge(state: &ApiState, keys: &[String]) -> SupportResult<usize> {
	let failed = delete_objects(state, keys).await;
	let done: Vec<String> = keys
		.iter()
		.filter(|key| !failed.contains(key))
		.cloned()
		.collect();
	if !done.is_empty() {
		state
			.database
			.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				CLEAR_PURGES_SQL,
				[done.into()]
			))
			.await?;
	}
	Ok(failed.len())
}

#[derive(FromQueryResult)]
struct PendingPurge {
	s3_key: String
}

async fn sweep_purges(state: &ApiState) -> SupportResult<bool> {
	let keys: Vec<String> =
		PendingPurge::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			PENDING_PURGES_SQL,
			[(PURGE_BATCH as i64).into()]
		))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| row.s3_key)
		.collect();
	purge(state, &keys).await?;
	Ok(false)
}

async fn sweep_closed_tickets(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let cutoff = days_before(Utc::now(), settings.support.retention.closed_ticket_days);
	let ids = ticket_ids(
		&state.database,
		expired_closed(cutoff),
		support_tickets::Column::ClosedAt
	)
	.await?;
	Ok(each_ticket(ids, "closed ticket retention", |id| {
		delete_ticket(state, id, cutoff)
	})
	.await)
}

async fn delete_ticket(
	state: &ApiState,
	id: Uuid,
	cutoff: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let txn = state.database.begin().await?;
	let Some(ticket) = locked(&txn, id, expired_closed(cutoff)).await? else {
		return Ok(false);
	};
	let mut keys = stored_keys(&txn, ticket.id).await?;
	keys.extend(test_builds::unshared_keys(&txn, vec![ticket.id]).await?);
	queue_purges(&txn, &keys).await?;
	let messages = message_ids(ticket.id);
	SupportDeliveries::delete_many()
		.filter(
			Condition::any()
				.add(support_deliveries::Column::TicketId.eq(ticket.id))
				.add(support_deliveries::Column::MessageId.in_subquery(messages))
		)
		.exec(&txn)
		.await?;
	SupportTickets::delete_by_id(ticket.id).exec(&txn).await?;
	txn.commit().await?;
	purge(state, &keys).await?;
	Ok(false)
}

async fn sweep_old_attachments(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let cutoff = days_before(
		Utc::now(),
		settings.support.retention.attachment_days_after_close
	);
	let ids = ticket_ids(
		&state.database,
		expired_closed(cutoff).add(Expr::cust(HAS_ATTACHMENTS_SQL)),
		support_tickets::Column::ClosedAt
	)
	.await?;
	Ok(each_ticket(ids, "attachment retention", |id| {
		delete_attachments(state, id, cutoff)
	})
	.await)
}

async fn delete_attachments(
	state: &ApiState,
	id: Uuid,
	cutoff: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let txn = state.database.begin().await?;
	let Some(ticket) = locked(&txn, id, expired_closed(cutoff)).await? else {
		return Ok(false);
	};
	let keys = stored_keys(&txn, ticket.id).await?;
	queue_purges(&txn, &keys).await?;
	let messages = message_ids(ticket.id);
	SupportAttachments::delete_many()
		.filter(support_attachments::Column::MessageId.in_subquery(messages))
		.exec(&txn)
		.await?;
	txn.commit().await?;
	purge(state, &keys).await?;
	Ok(false)
}

async fn prune<E: EntityTrait>(
	db: &impl ConnectionTrait,
	key: E::Column,
	condition: Condition
) -> Result<(), DbErr> {
	for _ in 0..PRUNE_ROUNDS {
		let batch = E::find()
			.select_only()
			.column(key)
			.filter(condition.clone())
			.limit(PRUNE_BATCH)
			.into_query();
		let deleted = E::delete_many()
			.filter(key.in_subquery(batch))
			.exec(db)
			.await?
			.rows_affected;
		if deleted < PRUNE_BATCH {
			break;
		}
	}
	Ok(())
}

async fn prune_rows(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let retention = &settings.support.retention;
	let now = Utc::now();
	let db = &state.database;
	let sent_before = days_before(now, retention.sent_delivery_days);
	prune::<SupportDeliveries>(
		db,
		support_deliveries::Column::Id,
		Condition::all()
			.add(support_deliveries::Column::Status.eq(SupportDeliveryStatus::Sent))
			.add(
				Condition::any()
					.add(support_deliveries::Column::AckedAt.lte(sent_before))
					.add(
						Condition::all()
							.add(support_deliveries::Column::AckedAt.is_null())
							.add(support_deliveries::Column::CreatedAt.lte(sent_before))
					)
			)
	)
	.await?;
	prune::<SupportReadLog>(
		db,
		support_read_log::Column::Id,
		Condition::all().add(
			support_read_log::Column::CreatedAt
				.lte(days_before(now, retention.read_log_days))
		)
	)
	.await?;
	prune::<GithubWebhookDeliveries>(
		db,
		github_webhook_deliveries::Column::DeliveryId,
		Condition::all().add(
			github_webhook_deliveries::Column::ReceivedAt
				.lte(days_before(now, retention.webhook_delivery_days))
		)
	)
	.await?;
	prune::<SupportPointerReplies>(
		db,
		support_pointer_replies::Column::Id,
		Condition::all().add(
			support_pointer_replies::Column::CreatedAt
				.lte(days_before(now, POINTER_REPLY_DAYS))
		)
	)
	.await?;
	Ok(false)
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, TimeDelta, Utc};

	use super::{PendingStep, SolveStep, before, pending_step, solve_step};
	use crate::api::support::{
		settings::SupportClockSettings,
		solve_check::{By, Check, Choice}
	};

	fn hours_ago(now: DateTime<Utc>, hours: i64) -> DateTime<Utc> {
		now - TimeDelta::hours(hours)
	}

	#[test]
	fn a_solved_check_the_clock_ends_is_never_the_players_own_press() {
		let check = Check {
			choice: Choice::Fixed,
			asked_at: None,
			started_at: None
		};
		for step in [SolveStep::NoTurn, SolveStep::Timeout, SolveStep::HardLimit] {
			assert_ne!(step.ending(&check).1, By::Player);
		}
	}

	#[test]
	fn pending_clocks_follow_the_spec_order() {
		let clocks = SupportClockSettings::default();
		let now = Utc::now();
		let step = |since: Option<i64>, reminded: bool, replied: i64| {
			pending_step(
				now,
				&clocks,
				since.map(|hours| hours_ago(now, hours)),
				reminded,
				hours_ago(now, replied)
			)
		};
		assert_eq!(step(Some(23), false, 23), None);
		assert_eq!(step(Some(24), false, 24), Some(PendingStep::Remind));
		assert_eq!(step(Some(30), true, 30), None);
		assert_eq!(step(Some(36), true, 36), Some(PendingStep::NoReply));
		assert_eq!(step(Some(36), false, 24 * 20), Some(PendingStep::NoReply));
	}

	#[test]
	fn the_hard_limit_runs_even_when_the_player_never_saw_the_reply() {
		let clocks = SupportClockSettings::default();
		let now = Utc::now();
		assert_eq!(
			pending_step(now, &clocks, None, false, hours_ago(now, 24 * 14)),
			Some(PendingStep::HardLimit)
		);
		let recent = Some(hours_ago(now, 2));
		assert_eq!(
			pending_step(now, &clocks, None, false, hours_ago(now, 312)),
			None
		);
		assert_eq!(
			pending_step(now, &clocks, recent, false, hours_ago(now, 360)),
			Some(PendingStep::HardLimit)
		);
	}

	#[test]
	fn solved_checks_wait_for_the_question_then_run_their_own_clock() {
		let clocks = SupportClockSettings::default();
		let now = Utc::now();
		let check = |asked: Option<i64>, started: i64| Check {
			choice: Choice::Fixed,
			asked_at: asked.map(|hours| hours_ago(now, hours).fixed_offset()),
			started_at: Some(hours_ago(now, started).fixed_offset())
		};
		let watchdog = Some(hours_ago(now, 1));
		let old_reply = hours_ago(now, 24 * 30);
		assert_eq!(
			solve_step(now, &clocks, &check(None, 2), None, old_reply, watchdog),
			Some(SolveStep::NoTurn)
		);
		assert_eq!(
			solve_step(now, &clocks, &check(None, 0), None, old_reply, watchdog),
			None
		);
		assert_eq!(
			solve_step(now, &clocks, &check(None, 2), None, old_reply, None),
			None
		);
		let asked = check(Some(40), 41);
		assert_eq!(
			solve_step(now, &clocks, &asked, None, old_reply, watchdog),
			None
		);
		assert_eq!(
			solve_step(
				now,
				&clocks,
				&asked,
				Some(hours_ago(now, 36)),
				old_reply,
				watchdog
			),
			Some(SolveStep::Timeout)
		);
		assert_eq!(
			solve_step(
				now,
				&clocks,
				&check(Some(24 * 14), 24 * 14),
				None,
				old_reply,
				None
			),
			Some(SolveStep::HardLimit)
		);
	}

	#[test]
	fn huge_windows_never_overflow() {
		let now = Utc::now();
		assert_eq!(before(now, u64::MAX), DateTime::<Utc>::MIN_UTC);
		assert_eq!(before(now, 60), now - TimeDelta::minutes(1));
	}
}
