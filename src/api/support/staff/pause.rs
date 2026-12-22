use std::slice;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::{TimeDelta, Utc};
use entities::{prelude::*, sea_orm_active_enums::SupportTicketStatus, support_tickets};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	Set,
	TransactionTrait
};
use serde_json::json;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		events,
		staff::{
			TicketPath,
			access::{
				ManageGate,
				Need,
				Ownership,
				StaffGate,
				SupportStaff,
				ownership_of
			},
			views::{StaffTicketSummary, summaries}
		}
	}
};

const PAUSE: &str = "pause";
const RESUME: &str = "resume";
const MAX_SWEEP: u64 = 200;

async fn locked(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	path: &TicketPath
) -> SupportResult<support_tickets::Model> {
	let ticket = SupportTickets::find_by_id(path.id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Manage).await?;
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	if ownership_of(&ticket) != Ownership::Agent {
		return Err(SupportError::conflict(
			"not_agent_owned",
			"The agent doesn't own this ticket"
		));
	}
	Ok(ticket)
}

async fn resume(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	by: &str
) -> SupportResult<support_tickets::Model> {
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.agent_paused_until = Set(None);
	active.agent_paused_by = Set(None);
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket.id,
		actor,
		RESUME,
		json!({ "by": by, "wake": RESUME })
	)
	.await?;
	Ok(ticket)
}

async fn answer(
	state: &ApiState,
	ticket: &support_tickets::Model
) -> SupportResult<Json<StaffTicketSummary>> {
	state.support_runtime.staff_events().ticket_updated(ticket);
	let summary = summaries(
		&state.database,
		slice::from_ref(ticket),
		&state.settings.get().support_agent
	)
	.await?
	.pop()
	.ok_or_else(|| SupportError::internal("ticket summary missing"))?;
	Ok(Json(summary))
}

pub(super) fn pause_doc(op: TransformOperation) -> TransformOperation {
	op.id("pauseSupportAgent")
		.summary("Pause the agent on a ticket")
		.description(
			"Stops the agent replying on this ticket for `support_agent.pause_minutes` \
			 from now and records you as `agent_paused_by`. Pausing again starts the \
			 time over. The agent picks the ticket up again on its own when the time \
			 runs out (a `resume` event and a `wake` with reason `resume`). Taking the \
			 ticket over ends the pause. `409 not_agent_owned` when the agent doesn't \
			 own the ticket, `409 closed` on a closed ticket. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn pause(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<StaffTicketSummary>> {
	let settings = state.settings.get();
	let now = Utc::now().fixed_offset();
	let until = i64::try_from(settings.support_agent.pause_minutes)
		.ok()
		.and_then(TimeDelta::try_minutes)
		.and_then(|pause| now.checked_add_signed(pause))
		.ok_or_else(|| {
			SupportError::internal("support_agent.pause_minutes is out of range")
		})?;
	let me = staff.user.id;
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, &path).await?;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.agent_paused_until = Set(Some(until));
	active.agent_paused_by = Set(Some(me));
	let ticket = active.update(&txn).await?;
	events::write(&txn, ticket.id, Some(me), PAUSE, json!({ "until": until })).await?;
	txn.commit().await?;
	answer(&state, &ticket).await
}

pub(super) fn resume_doc(op: TransformOperation) -> TransformOperation {
	op.id("resumeSupportAgent")
		.summary("End a pause early")
		.description(
			"Lets the agent reply on this ticket again right away and wakes it (`wake` \
			 reason `resume`). `409 not_paused` when the ticket isn't paused, `409 \
			 not_agent_owned` when the agent doesn't own it, `409 closed` on a closed \
			 ticket. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn resume_now(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<StaffTicketSummary>> {
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, &path).await?;
	if ticket
		.agent_paused_until
		.is_none_or(|until| until <= Utc::now().fixed_offset())
	{
		return Err(SupportError::conflict(
			"not_paused",
			"The agent isn't paused here"
		));
	}
	let ticket = resume(&txn, ticket, Some(staff.user.id), "staff").await?;
	txn.commit().await?;
	state.support_runtime.agent_events().wake(&ticket, RESUME);
	answer(&state, &ticket).await
}

pub(in crate::api) async fn sweep(state: &ApiState) -> SupportResult<bool> {
	let now = Utc::now().fixed_offset();
	let due = SupportTickets::find()
		.filter(support_tickets::Column::AgentPausedUntil.lte(now))
		.limit(MAX_SWEEP)
		.all(&state.database)
		.await?;
	for ticket in due {
		let txn = state.database.begin().await?;
		let Some(ticket) = SupportTickets::find_by_id(ticket.id)
			.filter(support_tickets::Column::AgentPausedUntil.lte(now))
			.lock_exclusive()
			.one(&txn)
			.await?
		else {
			continue;
		};
		let ticket = resume(&txn, ticket, None, "timer").await?;
		txn.commit().await?;
		state.support_runtime.agent_events().wake(&ticket, RESUME);
		state.support_runtime.staff_events().ticket_updated(&ticket);
	}
	Ok(false)
}
