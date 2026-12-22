use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportChannel, SupportTicketStatus},
	support_alerts,
	support_events,
	support_messages,
	support_projects,
	support_tickets
};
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
	Value as SeaValue,
	sea_query::Expr
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			alerts::{self, ESCALATION_OVERDUE, ESCALATION_UNREACHABLE},
			away,
			events,
			messages::{self, NewMessage},
			push::{self, Audience, PushKind},
			staff::access::owner_of,
			tickets
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const NEEDS_DEV: &str = "needs_dev";
pub(super) const EVENT_KIND: &str = "escalate";
const ESCALATED: &str = "escalate";
const NEXT: &str = "next";
const PASS: &str = "pass";
const STEP_ACTIONS: [&str; 3] = [ESCALATED, NEXT, PASS];
const CLEARED: &str = "cleared";
const BATCH: u64 = 200;
const ALERT_KINDS: [&str; 2] = [ESCALATION_UNREACHABLE, ESCALATION_OVERDUE];
const OVERDUE_PENDING_SQL: &str = "NOT EXISTS (SELECT 1 FROM support_alerts a WHERE \
                                   a.kind = 'escalation_overdue' AND \
                                   a.data->>'ticket_id' = support_tickets.id::text AND \
                                   a.created_at >= support_tickets.escalated_at)";
const NO_RECENT_STEP_SQL: &str = "NOT EXISTS (SELECT 1 FROM support_events e WHERE \
                                  e.ticket_id = support_tickets.id AND e.kind = \
                                  'escalate' AND e.data->>'action' IN ('next', 'pass') \
                                  AND e.created_at > $1)";
const MAINTAINER_LEFT_SQL: &str =
	"EXISTS (SELECT 1 FROM support_projects p, unnest(p.maintainer_ids) m WHERE p.id = \
	 support_tickets.project_ids[1] AND NOT EXISTS (SELECT 1 FROM support_events e \
	 WHERE e.ticket_id = support_tickets.id AND e.kind = 'escalate' AND e.created_at >= \
	 support_tickets.escalated_at AND e.data->>'action' IN ('escalate', 'next', 'pass') \
	 AND e.data->>'notified_user_id' = m::text))";
const AFTER_SQL: &str = "(support_tickets.escalated_at, support_tickets.id) > ($1, $2)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Escalator {
	Staff(i32),
	Agent(Uuid)
}

impl Escalator {
	fn user_id(self) -> Option<i32> {
		match self {
			Self::Staff(id) => Some(id),
			Self::Agent(_) => None
		}
	}
}

pub(super) struct Escalated {
	pub(super) ticket: support_tickets::Model,
	pub(super) note: Option<support_messages::Model>,
	pub(super) notified: Option<i32>,
	alert: Option<support_alerts::Model>
}

pub(super) struct Passed {
	pub(super) ticket: support_tickets::Model,
	pub(super) note: Option<support_messages::Model>,
	pub(super) notified: i32,
	pub(super) project_changed: bool
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PassTo {
	User(i32),
	Project(Uuid)
}

#[derive(Debug, Default)]
struct Steps {
	notified: Vec<i32>,
	last_notified: Option<i32>,
	run_id: Option<Value>
}

pub(super) struct Cleared {
	pub(super) ticket: support_tickets::Model,
	alerts: Vec<support_alerts::Model>
}

fn with_tag(tags: &[String], add: bool) -> Vec<String> {
	let tagged = tags.iter().any(|tag| tag == NEEDS_DEV);
	match (add, tagged) {
		(true, false) => {
			let mut tags = tags.to_vec();
			tags.push(NEEDS_DEV.to_owned());
			tags
		}
		(false, true) => tags
			.iter()
			.filter(|tag| *tag != NEEDS_DEV)
			.cloned()
			.collect(),
		_ => tags.to_vec()
	}
}

async fn first_reachable(
	db: &impl ConnectionTrait,
	project_id: Option<Uuid>,
	skip: &[i32]
) -> Result<Option<i32>, DbErr> {
	let Some(project_id) = project_id else {
		return Ok(None);
	};
	let Some(project) = SupportProjects::find_by_id(project_id).one(db).await? else {
		return Ok(None);
	};
	for user_id in project.maintainer_ids {
		if skip.contains(&user_id) || away::is_away(db, user_id).await? {
			continue;
		}
		if push::still_staff(db, user_id).await?.is_some() {
			return Ok(Some(user_id));
		}
	}
	Ok(None)
}

async fn reachable_maintainer(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Option<i32>, DbErr> {
	first_reachable(db, ticket.project_ids.first().copied(), &[]).await
}

fn user_of(value: Option<&Value>) -> Option<i32> {
	value
		.and_then(Value::as_i64)
		.and_then(|id| i32::try_from(id).ok())
}

async fn steps(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Steps, DbErr> {
	let Some(since) = ticket.escalated_at else {
		return Ok(Steps::default());
	};
	let events = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq(EVENT_KIND))
		.filter(support_events::Column::CreatedAt.gte(since))
		.order_by_asc(support_events::Column::Id)
		.all(db)
		.await?;
	let mut steps = Steps::default();
	for event in events {
		let action = event.data.get("action").and_then(Value::as_str);
		if !action.is_some_and(|action| STEP_ACTIONS.contains(&action)) {
			continue;
		}
		if let Some(run_id) = event.data.get("run_id").filter(|id| !id.is_null()) {
			steps.run_id = Some(run_id.clone());
		}
		if let Some(user_id) = user_of(event.data.get("notified_user_id")) {
			if !steps.notified.contains(&user_id) {
				steps.notified.push(user_id);
			}
			steps.last_notified = Some(user_id);
		}
	}
	Ok(steps)
}

pub(super) async fn escalate(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	by: Escalator,
	note: Option<&str>
) -> SupportResult<Escalated> {
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	if ticket.escalated_at.is_some() {
		return Err(SupportError::conflict(
			"already_escalated",
			"This ticket is already waiting on a developer"
		));
	}
	let note = match note {
		Some(content) => Some(
			messages::insert(db, cipher, NewMessage {
				ticket_id: ticket.id,
				author_kind: Some(match by {
					Escalator::Staff(_) => SupportAuthorKind::Staff,
					Escalator::Agent(_) => SupportAuthorKind::Agent
				}),
				author_user_id: by.user_id(),
				channel: Some(SupportChannel::Panel),
				content,
				internal: true,
				agent_run_id: match by {
					Escalator::Agent(run_id) => Some(run_id),
					Escalator::Staff(_) => None
				},
				..Default::default()
			})
			.await?
		),
		None => None
	};
	let now = Utc::now().fixed_offset();
	let previous_tags = ticket.tags.clone();
	let tags = with_tag(&ticket.tags, true);
	let tagged = tags != previous_tags;
	let ticket_id = ticket.id;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.escalated_at = Set(Some(now));
	active.tags = Set(tags);
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	let notified = reachable_maintainer(db, &ticket).await?;
	let mut data = json!({
		"action": ESCALATED,
		"project_id": ticket.project_ids.first(),
		"note_message_id": note.as_ref().map(|note| note.id),
		"notified_user_id": notified,
	});
	if let Escalator::Agent(run_id) = by {
		data["run_id"] = json!(run_id);
	}
	events::write(db, ticket_id, by.user_id(), EVENT_KIND, data).await?;
	if tagged {
		events::write(
			db,
			ticket_id,
			by.user_id(),
			"tag",
			json!({ "from": previous_tags, "to": ticket.tags, "by": EVENT_KIND })
		)
		.await?;
	}
	let alert = match notified {
		Some(_) => None,
		None => Some(
			alerts::raise(
				db,
				ESCALATION_UNREACHABLE,
				json!({
					"ticket_id": ticket.id,
					"number": ticket.number,
					"project_id": ticket.project_ids.first(),
				})
			)
			.await?
		)
	};
	Ok(Escalated {
		ticket,
		note,
		notified,
		alert
	})
}

pub(super) fn after_escalate(state: &ApiState, escalated: &Escalated) {
	let runtime = &state.support_runtime;
	runtime.staff_events().ticket_updated(&escalated.ticket);
	if let Some(note) = &escalated.note {
		runtime.staff_events().message(&escalated.ticket, note);
	}
	if let Some(user_id) = escalated.notified {
		push::notify(state, user_id, PushKind::Escalation, &escalated.ticket);
	}
	if let Some(alert) = &escalated.alert {
		alerts::announce(runtime, alert);
	}
}

async fn open_alerts(
	db: &impl ConnectionTrait,
	ticket_id: Option<Uuid>
) -> Result<Vec<support_alerts::Model>, DbErr> {
	let mut select = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.is_in(ALERT_KINDS))
		.filter(support_alerts::Column::ResolvedAt.is_null());
	if let Some(ticket_id) = ticket_id {
		select = select.filter(Expr::cust_with_values(
			"support_alerts.data->>'ticket_id' = $1",
			[ticket_id.to_string()]
		));
	}
	select
		.order_by_asc(support_alerts::Column::CreatedAt)
		.limit(BATCH)
		.all(db)
		.await
}

pub(super) async fn clear(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	by: &str,
	message_id: Option<i64>
) -> Result<Option<Cleared>, DbErr> {
	if ticket.escalated_at.is_none() {
		return Ok(None);
	}
	let now = Utc::now().fixed_offset();
	let previous_tags = ticket.tags.clone();
	let tags = with_tag(&ticket.tags, false);
	let tagged = tags != previous_tags;
	let ticket_id = ticket.id;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.escalated_at = Set(None);
	active.tags = Set(tags);
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket_id,
		actor,
		EVENT_KIND,
		json!({ "action": CLEARED, "by": by, "message_id": message_id })
	)
	.await?;
	if tagged {
		events::write(
			db,
			ticket_id,
			actor,
			"tag",
			json!({ "from": previous_tags, "to": ticket.tags, "by": EVENT_KIND })
		)
		.await?;
	}
	let mut resolved = Vec::new();
	for alert in open_alerts(db, Some(ticket_id)).await? {
		resolved.push(alerts::resolve(db, alert).await?);
	}
	Ok(Some(Cleared {
		ticket,
		alerts: resolved
	}))
}

pub(super) fn after_clear(state: &ApiState, cleared: &Cleared) {
	let runtime = &state.support_runtime;
	runtime.staff_events().ticket_updated(&cleared.ticket);
	for alert in &cleared.alerts {
		alerts::announce(runtime, alert);
	}
}

async fn project_maintainers(
	db: &impl ConnectionTrait,
	project_ids: &[Uuid]
) -> Result<Vec<i32>, DbErr> {
	if project_ids.is_empty() {
		return Ok(Vec::new());
	}
	Ok(SupportProjects::find()
		.filter(support_projects::Column::Id.is_in(project_ids.to_vec()))
		.all(db)
		.await?
		.into_iter()
		.flat_map(|project| project.maintainer_ids)
		.collect())
}

pub(super) async fn pass(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	actor: i32,
	manage: bool,
	to: PassTo,
	note: Option<&str>
) -> SupportResult<Passed> {
	if ticket.escalated_at.is_none() || ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict(
			"not_escalated",
			"This ticket isn't escalated"
		));
	}
	let steps = steps(db, &ticket).await?;
	if !manage && !steps.notified.contains(&actor) {
		return Err(SupportError::Forbidden(
			"Only support staff or a maintainer this escalation asked can pass it on"
		));
	}
	let old_primary = ticket.project_ids.first().copied();
	let (notified, project_ids) = match to {
		PassTo::User(user_id) => {
			let maintainers = project_maintainers(db, &ticket.project_ids).await?;
			if !maintainers.contains(&user_id)
				|| push::still_staff(db, user_id).await?.is_none()
			{
				return Err(SupportError::unprocessable(
					"not_maintainer",
					"That person doesn't maintain this ticket's projects"
				));
			}
			if away::is_away(db, user_id).await? {
				return Err(SupportError::unprocessable(
					"maintainer_away",
					"That person is away right now. Pick someone else or pass it to the \
					 project."
				));
			}
			(user_id, None)
		}
		PassTo::Project(project_id) => {
			let project = SupportProjects::find_by_id(project_id)
				.filter(support_projects::Column::Archived.eq(false))
				.one(db)
				.await?
				.ok_or_else(|| SupportError::invalid("Unknown project"))?;
			let Some(user_id) = first_reachable(db, Some(project.id), &[]).await? else {
				return Err(SupportError::unprocessable(
					"no_maintainers",
					"Nobody on that project can be asked right now"
				));
			};
			let mut ids = vec![project.id];
			ids.extend(
				ticket
					.project_ids
					.iter()
					.copied()
					.filter(|id| Some(*id) != old_primary && *id != project.id)
			);
			(user_id, Some(ids))
		}
	};
	let note = match note {
		Some(content) => Some(
			messages::insert(db, cipher, NewMessage {
				ticket_id: ticket.id,
				author_kind: Some(SupportAuthorKind::Staff),
				author_user_id: Some(actor),
				channel: Some(SupportChannel::Panel),
				content,
				internal: true,
				..Default::default()
			})
			.await?
		),
		None => None
	};
	let ticket_id = ticket.id;
	let project_changed = project_ids
		.as_ref()
		.is_some_and(|ids| *ids != ticket.project_ids);
	if let Some(ids) = project_ids.as_ref().filter(|_| project_changed) {
		events::write(
			db,
			ticket_id,
			Some(actor),
			"project",
			json!({ "from": ticket.project_ids, "to": ids, "by": PASS })
		)
		.await?;
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	if let Some(ids) = project_ids.filter(|_| project_changed) {
		active.project_ids = Set(ids);
	}
	active.updated_at = Set(Utc::now().fixed_offset());
	let ticket = active.update(db).await?;
	let mut data = json!({
		"action": PASS,
		"from": { "project_id": old_primary, "user_id": steps.last_notified },
		"to": {
			"user_id": match to { PassTo::User(id) => Some(id), PassTo::Project(_) => None },
			"project_id": match to { PassTo::Project(id) => Some(id), PassTo::User(_) => None },
		},
		"project_id": ticket.project_ids.first(),
		"notified_user_id": notified,
		"note_message_id": note.as_ref().map(|note| note.id),
	});
	if let Some(run_id) = steps.run_id {
		data["run_id"] = run_id;
	}
	events::write(db, ticket_id, Some(actor), EVENT_KIND, data).await?;
	Ok(Passed {
		ticket,
		note,
		notified,
		project_changed
	})
}

pub(super) fn after_pass(state: &ApiState, passed: &Passed) {
	let runtime = &state.support_runtime;
	runtime.staff_events().ticket_updated(&passed.ticket);
	if let Some(note) = &passed.note {
		runtime.staff_events().message(&passed.ticket, note);
	}
	push::notify(state, passed.notified, PushKind::Escalation, &passed.ticket);
}

pub(super) async fn maintains_any(
	db: &impl ConnectionTrait,
	user_id: i32,
	project_ids: &[Uuid]
) -> Result<bool, DbErr> {
	if project_ids.is_empty() {
		return Ok(false);
	}
	Ok(SupportProjects::find()
		.filter(support_projects::Column::Id.is_in(project_ids.to_vec()))
		.filter(Expr::cust_with_values(
			"$1 = ANY(support_projects.maintainer_ids)",
			[user_id]
		))
		.count(db)
		.await?
		> 0)
}

async fn answer(
	state: &ApiState,
	author: i32,
	message: &support_messages::Model
) -> SupportResult<()> {
	if message.author_kind != SupportAuthorKind::Staff || message.deleted_at.is_some() {
		return Ok(());
	}
	let txn = state.database.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(message.ticket_id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(());
	};
	let Some(escalated_at) = ticket.escalated_at else {
		return Ok(());
	};
	if message.created_at < escalated_at
		|| !maintains_any(&txn, author, &ticket.project_ids).await?
	{
		return Ok(());
	}
	let owner = owner_of(&ticket);
	let Some(cleared) =
		clear(&txn, ticket, Some(author), "maintainer", Some(message.id)).await?
	else {
		return Ok(());
	};
	txn.commit().await?;
	after_clear(state, &cleared);
	if message.internal
		&& let Some(owner) = owner
		&& owner != author
	{
		state.support_runtime.push().ticket(
			Audience::User(owner),
			PushKind::OwnerReply,
			&cleared.ticket,
			Some(format!(
				"A developer answered on ticket #{}.",
				cleared.ticket.number
			))
		);
	}
	Ok(())
}

pub(in crate::api) async fn after_team_message(
	state: &ApiState,
	author: i32,
	message: &support_messages::Model
) {
	if let Err(error) = answer(state, author, message).await {
		tracing::warn!(%error, "couldn't clear an escalation after a maintainer's answer");
	}
}

pub(super) async fn note_of(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model
) -> SupportResult<Option<String>> {
	let Some(since) = ticket.escalated_at else {
		return Ok(None);
	};
	let events = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq(EVENT_KIND))
		.filter(support_events::Column::CreatedAt.gte(since))
		.order_by_desc(support_events::Column::Id)
		.all(db)
		.await?;
	for event in events {
		if !matches!(
			event.data.get("action").and_then(Value::as_str),
			Some(ESCALATED | PASS)
		) {
			continue;
		}
		let Some(message_id) = event.data.get("note_message_id").and_then(Value::as_i64)
		else {
			continue;
		};
		let Some(note) = SupportMessages::find_by_id(message_id).one(db).await? else {
			continue;
		};
		if note.ticket_id == ticket.id && note.deleted_at.is_none() {
			return Ok(Some(cipher.decrypt(&note.content)?));
		}
	}
	Ok(None)
}

async fn raise_overdue(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let secs = state.settings.get().support.escalation_overdue_secs;
	let cutoff = Utc::now() - TimeDelta::seconds(secs as i64);
	let overdue = SupportTickets::find()
		.filter(support_tickets::Column::EscalatedAt.lte(cutoff.fixed_offset()))
		.filter(support_tickets::Column::Status.is_in(tickets::UNSOLVED))
		.filter(Expr::cust(OVERDUE_PENDING_SQL))
		.order_by_asc(support_tickets::Column::EscalatedAt)
		.limit(BATCH)
		.all(db)
		.await?;
	for ticket in overdue {
		let alert = alerts::raise(
			db,
			ESCALATION_OVERDUE,
			json!({
				"ticket_id": ticket.id,
				"number": ticket.number,
				"project_id": ticket.project_ids.first(),
				"escalated_at": ticket.escalated_at,
			})
		)
		.await?;
		alerts::announce(&state.support_runtime, &alert);
	}
	Ok(())
}

async fn settle_alerts(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	for alert in open_alerts(db, None).await? {
		let ticket_id = alert
			.data
			.get("ticket_id")
			.and_then(Value::as_str)
			.and_then(|id| Uuid::parse_str(id).ok());
		let live = match ticket_id {
			Some(id) => tickets::by_id(db, id).await?.is_some_and(|ticket| {
				ticket.escalated_at.is_some()
					&& tickets::UNSOLVED.contains(&ticket.status)
			}),
			None => false
		};
		if !live {
			let resolved = alerts::resolve(db, alert).await?;
			alerts::announce(&state.support_runtime, &resolved);
		}
	}
	Ok(())
}

async fn step(
	state: &ApiState,
	ticket_id: Uuid,
	cutoff: DateTime<FixedOffset>,
	hours: u32
) -> Result<(), DbErr> {
	let txn = state.database.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(ticket_id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(());
	};
	if ticket.escalated_at.is_none_or(|at| at > cutoff)
		|| !tickets::UNSOLVED.contains(&ticket.status)
	{
		return Ok(());
	}
	let steps = steps(&txn, &ticket).await?;
	let Some(next) =
		first_reachable(&txn, ticket.project_ids.first().copied(), &steps.notified)
			.await?
	else {
		return Ok(());
	};
	let mut data = json!({
		"action": NEXT,
		"from_user_id": steps.last_notified,
		"notified_user_id": next,
		"project_id": ticket.project_ids.first(),
		"after_hours": hours,
	});
	if let Some(run_id) = steps.run_id {
		data["run_id"] = run_id;
	}
	events::write(&txn, ticket.id, None, EVENT_KIND, data).await?;
	txn.commit().await?;
	state.support_runtime.staff_events().ticket_updated(&ticket);
	push::notify(state, next, PushKind::Escalation, &ticket);
	if let Some(previous) = steps.last_notified {
		state.support_runtime.push().ticket(
			Audience::User(previous),
			PushKind::Escalation,
			&ticket,
			Some(format!("Still waiting on you: #{}", ticket.number))
		);
	}
	Ok(())
}

async fn move_on(state: &ApiState) -> Result<(), DbErr> {
	let hours = state.settings.get().support.escalation.next_after_hours;
	let cutoff = (Utc::now() - TimeDelta::hours(i64::from(hours))).fixed_offset();
	let mut after: Option<(DateTime<FixedOffset>, Uuid)> = None;
	loop {
		let mut select = SupportTickets::find()
			.select_only()
			.columns([
				support_tickets::Column::EscalatedAt,
				support_tickets::Column::Id
			])
			.filter(support_tickets::Column::EscalatedAt.lte(cutoff))
			.filter(support_tickets::Column::Status.is_in(tickets::UNSOLVED))
			.filter(Expr::cust_with_values(NO_RECENT_STEP_SQL, [cutoff]))
			.filter(Expr::cust(MAINTAINER_LEFT_SQL));
		if let Some((at, id)) = after {
			let values: [SeaValue; 2] = [at.into(), id.into()];
			select = select.filter(Expr::cust_with_values(AFTER_SQL, values));
		}
		let due: Vec<(DateTime<FixedOffset>, Uuid)> = select
			.order_by_asc(support_tickets::Column::EscalatedAt)
			.order_by_asc(support_tickets::Column::Id)
			.limit(BATCH)
			.into_tuple()
			.all(&state.database)
			.await?;
		let Some(last) = due.last().copied() else {
			return Ok(());
		};
		for (_, ticket_id) in &due {
			if let Err(error) = step(state, *ticket_id, cutoff, hours).await {
				tracing::warn!(%error, %ticket_id, "couldn't move an escalation on");
			}
		}
		if (due.len() as u64) < BATCH {
			return Ok(());
		}
		after = Some(last);
	}
}

pub(super) async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	settle_alerts(state).await?;
	move_on(state).await?;
	raise_overdue(state).await
}
