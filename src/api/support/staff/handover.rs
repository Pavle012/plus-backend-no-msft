use std::{
	collections::{HashMap, HashSet},
	slice
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportTicketStatus,
	support_events,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		contacts,
		copy,
		events,
		ownership::{self, Owner},
		push::{Audience, PushKind},
		staff::{
			TicketPath,
			access::{
				APPEAL,
				ManageGate,
				Need,
				Ownership,
				StaffGate,
				SupportStaff,
				owner_of,
				ownership_of
			},
			events::StaffEvent,
			views::{StaffTicketSummary, summaries}
		}
	}
};

const HANDOVER_REQUEST: &str = "handover_request";
const HANDOVER_KEPT: &str = "handover_kept";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RequestPath {
	id: Uuid,
	request_id: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct HandoverRequested {
	request_id: i64
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct HandoverRequest {
	id: i64,
	requester_id: i32,
	requester_name: Option<String>,
	created_at: DateTime<FixedOffset>
}

fn closed() -> SupportError { SupportError::conflict("closed", "This ticket is closed") }

fn asked_owner(event: &support_events::Model) -> Option<i32> {
	event
		.data
		.get("owner_id")
		.and_then(Value::as_i64)
		.and_then(|id| i32::try_from(id).ok())
}

fn kept_request(event: &support_events::Model) -> Option<i64> {
	event.data.get("request_id").and_then(Value::as_i64)
}

fn open_of(
	ticket: &support_tickets::Model,
	rows: Vec<support_events::Model>
) -> Vec<support_events::Model> {
	let Some(owner) = owner_of(ticket) else {
		return Vec::new();
	};
	let kept: HashSet<i64> = rows
		.iter()
		.filter(|row| row.kind == HANDOVER_KEPT)
		.filter_map(kept_request)
		.collect();
	let mut open: Vec<support_events::Model> = Vec::new();
	for row in rows {
		if row.kind != HANDOVER_REQUEST
			|| kept.contains(&row.id)
			|| ticket.owned_at.is_some_and(|since| row.created_at < since)
		{
			continue;
		}
		let Some(requester) = row.actor_user_id else {
			continue;
		};
		if asked_owner(&row) == Some(owner)
			&& requester != owner
			&& !open
				.iter()
				.any(|found| found.actor_user_id == Some(requester))
		{
			open.push(row);
		}
	}
	open
}

async fn events_of(
	db: &impl ConnectionTrait,
	ticket_ids: Vec<Uuid>
) -> Result<Vec<support_events::Model>, DbErr> {
	SupportEvents::find()
		.filter(support_events::Column::TicketId.is_in(ticket_ids))
		.filter(support_events::Column::Kind.is_in([HANDOVER_REQUEST, HANDOVER_KEPT]))
		.order_by_asc(support_events::Column::Id)
		.all(db)
		.await
}

async fn open_rows(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Vec<support_events::Model>, DbErr> {
	if owner_of(ticket).is_none() {
		return Ok(Vec::new());
	}
	Ok(open_of(ticket, events_of(db, vec![ticket.id]).await?))
}

pub(in crate::api) async fn open_requests_of(
	db: &impl ConnectionTrait,
	tickets: &[support_tickets::Model]
) -> Result<HashMap<Uuid, Vec<HandoverRequest>>, DbErr> {
	let owned: Vec<Uuid> = tickets
		.iter()
		.filter(|ticket| owner_of(ticket).is_some())
		.map(|ticket| ticket.id)
		.collect();
	if owned.is_empty() {
		return Ok(HashMap::new());
	}
	let mut by_ticket: HashMap<Uuid, Vec<support_events::Model>> = HashMap::new();
	for row in events_of(db, owned).await? {
		by_ticket.entry(row.ticket_id).or_default().push(row);
	}
	let open: Vec<(Uuid, Vec<support_events::Model>)> = tickets
		.iter()
		.filter_map(|ticket| {
			let rows = by_ticket.remove(&ticket.id)?;
			let open = open_of(ticket, rows);
			(!open.is_empty()).then_some((ticket.id, open))
		})
		.collect();
	let ids: Vec<i32> = open
		.iter()
		.flat_map(|(_, rows)| rows.iter().filter_map(|row| row.actor_user_id))
		.collect();
	let users = if ids.is_empty() {
		Vec::new()
	} else {
		User::find()
			.filter(user::Column::Id.is_in(ids))
			.all(db)
			.await?
	};
	Ok(open
		.into_iter()
		.map(|(ticket_id, rows)| {
			let requests = rows
				.into_iter()
				.filter_map(|row| {
					let requester_id = row.actor_user_id?;
					Some(HandoverRequest {
						id: row.id,
						requester_id,
						requester_name: users
							.iter()
							.find(|user| user.id == requester_id)
							.map(contacts::display_name),
						created_at: row.created_at
					})
				})
				.collect();
			(ticket_id, requests)
		})
		.collect())
}

async fn locked(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	id: Uuid
) -> SupportResult<support_tickets::Model> {
	let ticket = SupportTickets::find_by_id(id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Manage).await?;
	if ticket.status == SupportTicketStatus::Closed {
		return Err(closed());
	}
	Ok(ticket)
}

pub(super) fn request_doc(op: TransformOperation) -> TransformOperation {
	op.id("requestSupportHandover")
		.summary("Ask the owner to hand a ticket over")
		.description(
			"Notifies the ticket's owner, who can hand it over with the accept route. \
			 Asking again while your request is still open returns the same \
			 `request_id` with `200`. `409 not_owned` when nobody owns the ticket \
			 (claim it instead), `409 agent_owner` while the agent owns it, `409 \
			 closed` on a closed ticket. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn request(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>
) -> SupportResult<(StatusCode, Json<HandoverRequested>)> {
	let me = staff.user.id;
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, path.id).await?;
	let owner = match ownership_of(&ticket) {
		Ownership::Agent => {
			return Err(SupportError::conflict(
				"agent_owner",
				"The agent owns this ticket. Take it over instead."
			));
		}
		_ => owner_of(&ticket).ok_or_else(|| {
			SupportError::conflict(
				"not_owned",
				"Nobody owns this ticket. Claim it instead."
			)
		})?
	};
	if owner == me {
		return Err(SupportError::invalid("You already own this ticket"));
	}
	if let Some(existing) = open_rows(&txn, &ticket)
		.await?
		.into_iter()
		.find(|row| row.actor_user_id == Some(me))
	{
		return Ok((
			StatusCode::OK,
			Json(HandoverRequested {
				request_id: existing.id
			})
		));
	}
	let request_id = events::write(
		&txn,
		ticket.id,
		Some(me),
		HANDOVER_REQUEST,
		json!({ "owner_id": owner })
	)
	.await?;
	txn.commit().await?;

	let runtime = &state.support_runtime;
	runtime.staff_events().publish(StaffEvent {
		name: HANDOVER_REQUEST,
		ticket_id: ticket.id,
		appeal: ticket.category.as_deref() == Some(APPEAL),
		data: json!({
			"ticket_id": ticket.id,
			"number": ticket.number,
			"request_id": request_id,
			"requester_id": me,
			"owner_id": owner,
		})
	});
	let name = contacts::display_name(&staff.user);
	runtime.push().ticket(
		Audience::User(owner),
		PushKind::OwnerReply,
		&ticket,
		Some(copy::handover_asked(&name, ticket.number))
	);
	Ok((StatusCode::CREATED, Json(HandoverRequested { request_id })))
}

pub(super) fn accept_doc(op: TransformOperation) -> TransformOperation {
	op.id("acceptSupportHandover")
		.summary("Hand a ticket over")
		.description(
			"Gives the ticket to the person who asked for it, as a claim (a `claim` \
			 event with `via: handover`), outside the claim limit. Only the current \
			 owner can hand it over. `404` when the request isn't open, `409 closed` on \
			 a closed ticket. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn accept(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<RequestPath>
) -> SupportResult<Json<StaffTicketSummary>> {
	let me = staff.user.id;
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, path.id).await?;
	if owner_of(&ticket) != Some(me) {
		return Err(SupportError::Forbidden(
			"Only the ticket's owner can hand it over"
		));
	}
	let request = open_rows(&txn, &ticket)
		.await?
		.into_iter()
		.find(|row| row.id == path.request_id)
		.ok_or(SupportError::NotFound)?;
	let requester = request.actor_user_id.ok_or(SupportError::NotFound)?;
	if requester == me {
		return Err(SupportError::invalid("You already own this ticket"));
	}
	if !ownership::can_own(&txn, requester).await? {
		return Err(SupportError::invalid(
			"That person can't own support tickets"
		));
	}
	let handed = ownership::set_owner(
		&txn,
		ticket,
		Owner::Claimed(requester),
		Some(requester),
		"claim",
		json!({
			"auto": false,
			"via": "handover",
			"request_id": request.id,
			"from": me,
		})
	)
	.await?;
	txn.commit().await?;

	let runtime = &state.support_runtime;
	runtime.staff_events().ticket_updated(&handed);
	let name = contacts::display_name(&staff.user);
	runtime.push().ticket(
		Audience::User(requester),
		PushKind::Assigned,
		&handed,
		Some(copy::handed_over(&name, handed.number))
	);
	let summary = summaries(
		&state.database,
		slice::from_ref(&handed),
		&state.settings.get().support_agent
	)
	.await?
	.pop()
	.ok_or_else(|| SupportError::internal("ticket summary missing"))?;
	Ok(Json(summary))
}

pub(super) fn keep_doc(op: TransformOperation) -> TransformOperation {
	op.id("keepSupportHandover")
		.summary("Keep a ticket after a handover request")
		.description(
			"The owner keeps the ticket and tells the person who asked. The request \
			 stops showing as open. Only the current owner can keep it. `404` when the \
			 request isn't open, `409 closed` on a closed ticket. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn keep(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<RequestPath>
) -> SupportResult<StatusCode> {
	let me = staff.user.id;
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, path.id).await?;
	if owner_of(&ticket) != Some(me) {
		return Err(SupportError::Forbidden(
			"Only the ticket's owner can keep it"
		));
	}
	let request = open_rows(&txn, &ticket)
		.await?
		.into_iter()
		.find(|row| row.id == path.request_id)
		.ok_or(SupportError::NotFound)?;
	let requester = request.actor_user_id.ok_or(SupportError::NotFound)?;
	events::write(
		&txn,
		ticket.id,
		Some(me),
		HANDOVER_KEPT,
		json!({ "request_id": request.id, "requester_id": requester })
	)
	.await?;
	txn.commit().await?;

	let runtime = &state.support_runtime;
	runtime.staff_events().publish(StaffEvent {
		name: HANDOVER_KEPT,
		ticket_id: ticket.id,
		appeal: ticket.category.as_deref() == Some(APPEAL),
		data: json!({
			"ticket_id": ticket.id,
			"number": ticket.number,
			"request_id": request.id,
			"requester_id": requester,
			"owner_id": me,
		})
	});
	let name = contacts::display_name(&staff.user);
	runtime.push().ticket(
		Audience::User(requester),
		PushKind::OwnerReply,
		&ticket,
		Some(copy::handover_kept(&name, ticket.number))
	);
	Ok(StatusCode::NO_CONTENT)
}
