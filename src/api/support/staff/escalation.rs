use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset};
use entities::{prelude::*, support_tickets};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		agent::fanout,
		contacts,
		escalation::{self, Escalator, PassTo},
		staff::{
			TicketPath,
			access::{ManageGate, Need, NoteGate, StaffGate, owner_of}
		},
		tickets
	}
};

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(super) struct EscalateBody {
	note: Option<String>
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(super) struct PassBody {
	user_id: Option<i32>,
	project_id: Option<Uuid>,
	note: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PassedView {
	escalated_at: Option<DateTime<FixedOffset>>,
	note_message_id: Option<i64>,
	notified_user_id: i32,
	project_ids: Vec<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct EscalationView {
	escalated_at: Option<DateTime<FixedOffset>>,
	note_message_id: Option<i64>,
	notified_user_id: Option<i32>
}

pub(super) fn escalate_doc(op: TransformOperation) -> TransformOperation {
	op.id("escalateSupportTicket")
		.summary("Needs dev: ask the project's maintainers")
		.description(
			"Tags the ticket `needs_dev`, sets `escalated_at` and saves `note` (the \
			 question) as an internal note. The primary project's first maintainer who \
			 isn't away gets an `escalation` push; `notified_user_id` is null when \
			 nobody could be notified, and the feed gets an alert instead. `409 \
			 already_escalated`, `409 closed`, `422 too_long` over 4,000 characters. \
			 Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) fn clear_doc(op: TransformOperation) -> TransformOperation {
	op.id("clearSupportEscalation")
		.summary("Take a ticket off Needs dev")
		.description(
			"Clears `escalated_at` and the `needs_dev` tag. Allowed for the ticket's \
			 owner, for `MANAGE_SUPPORT` when no person owns it, for `ASSIGN_SUPPORT`, \
			 and for a maintainer of the ticket's projects. `409 not_escalated` when \
			 the ticket isn't escalated."
		)
		.tag("support")
}

pub(super) fn pass_doc(op: TransformOperation) -> TransformOperation {
	op.id("passSupportEscalation")
		.summary("Pass to…: send an escalation to another maintainer or project")
		.description(
			"Give exactly one of `user_id` (a maintainer of the ticket's projects, \
			 asked at once) or `project_id` (becomes the ticket's primary project in \
			 place of the old one; its first maintainer who isn't away is asked). \
			 `note` goes in as an internal note. Writes an `escalate` event with \
			 `action: pass`, `from`, `to` and `notified_user_id`, and restarts the \
			 next-maintainer clock. Allowed for `MANAGE_SUPPORT` and for maintainers \
			 this escalation asked. `409 not_escalated`, `422 not_maintainer`, `422 \
			 maintainer_away` when the picked maintainer is away, `422 no_maintainers` \
			 when nobody on the picked project can be asked, `422 too_long` over 4,000 \
			 characters."
		)
		.tag("support")
}

pub(super) fn checked_note(
	note: Option<String>,
	max_chars: usize
) -> SupportResult<Option<String>> {
	let Some(note) = note.map(|note| note.trim().to_owned()) else {
		return Ok(None);
	};
	if note.is_empty() {
		return Ok(None);
	}
	if note.chars().count() > max_chars {
		return Err(SupportError::unprocessable(
			"too_long",
			format!("Messages can be at most {max_chars} characters")
		));
	}
	Ok(Some(note))
}

async fn locked(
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

pub(super) async fn escalate(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	body: Option<Json<EscalateBody>>
) -> SupportResult<Json<EscalationView>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let body = body.map(|Json(body)| body).unwrap_or_default();
	let note = checked_note(body.note, settings.support.limits.max_message_chars)?;
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, path.id).await?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	let escalated = escalation::escalate(
		&txn,
		cipher,
		ticket,
		Escalator::Staff(staff.user.id),
		note.as_deref()
	)
	.await?;
	txn.commit().await?;
	escalation::after_escalate(&state, &escalated);
	Ok(Json(EscalationView {
		escalated_at: escalated.ticket.escalated_at,
		note_message_id: escalated.note.as_ref().map(|note| note.id),
		notified_user_id: escalated.notified
	}))
}

pub(super) async fn pass(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<PassBody>
) -> SupportResult<Json<PassedView>> {
	let to = match (body.user_id, body.project_id) {
		(Some(user_id), None) => PassTo::User(user_id),
		(None, Some(project_id)) => PassTo::Project(project_id),
		_ => {
			return Err(SupportError::invalid(
				"Give exactly one of user_id or project_id"
			));
		}
	};
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let note = checked_note(body.note, settings.support.limits.max_message_chars)?;
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, path.id).await?;
	let access = staff.require(&txn, &ticket, Need::Read).await?;
	let passed = escalation::pass(
		&txn,
		cipher,
		ticket,
		staff.user.id,
		access.manage,
		to,
		note.as_deref()
	)
	.await?;
	txn.commit().await?;
	escalation::after_pass(&state, &passed);
	if passed.project_changed {
		fanout::release_if_off(&state, passed.ticket.id).await;
	}
	Ok(Json(PassedView {
		escalated_at: passed.ticket.escalated_at,
		note_message_id: passed.note.as_ref().map(|note| note.id),
		notified_user_id: passed.notified,
		project_ids: passed.ticket.project_ids.clone()
	}))
}

pub(super) async fn clear(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<TicketPath>
) -> SupportResult<StatusCode> {
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, path.id).await?;
	let access = staff.require(&txn, &ticket, Need::Read).await?;
	let me = staff.user.id;
	let maintainer = escalation::maintains_any(&txn, me, &ticket.project_ids).await?
		&& access.can_note();
	let allowed = maintainer
		|| (access.manage
			&& match owner_of(&ticket) {
				Some(owner) => owner == me || staff.holds(perm::ASSIGN_SUPPORT),
				None => true
			});
	if !allowed {
		return Err(SupportError::Forbidden(
			"Only the owner, a maintainer or ASSIGN_SUPPORT can clear this escalation"
		));
	}
	let by = if maintainer {
		"maintainer"
	} else if owner_of(&ticket) == Some(me) {
		"owner"
	} else {
		"staff"
	};
	let cleared = escalation::clear(&txn, ticket, Some(me), by, None)
		.await?
		.ok_or_else(|| {
			SupportError::conflict("not_escalated", "This ticket isn't escalated")
		})?;
	txn.commit().await?;
	escalation::after_clear(&state, &cleared);
	Ok(StatusCode::NO_CONTENT)
}
