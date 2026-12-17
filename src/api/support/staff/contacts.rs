use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportResolution, SupportTicketStatus},
	support_contacts,
	support_queued_messages,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		contacts,
		copy,
		discord::{self, Say},
		events,
		messages,
		player::announce_ticket,
		staff::{
			access::{ManageGate, Need, StaffGate},
			tickets::validate_resolution
		},
		tickets
	}
};

const MAX_REASON_CHARS: usize = 1000;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ContactPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct BlockBody {
	until: Option<DateTime<Utc>>,
	reason: String,
	resolution: Option<SupportResolution>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ContactBlock {
	contact_id: Uuid,
	blocked_until: Option<DateTime<FixedOffset>>,
	block_reason: Option<String>,
	indefinite: bool,
	resolved_ticket_ids: Vec<Uuid>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LinkButtonBody {
	ticket_id: Uuid
}

pub(super) fn block_doc(op: TransformOperation) -> TransformOperation {
	op.id("blockSupportContact")
		.summary("Block a contact from support")
		.description(
			"Blocks the contact until `until`, or with no end date when `until` is \
			 null. The contact's open tickets (`open`, `pending`, `on_hold`) resolve \
			 with `resolution` (default `spam`), and all of the contact's queued \
			 messages are dropped. Nothing is sent now: the player gets the block reply \
			 on their next message. `reason` is never shown to the player. Answers \
			 `403` and changes nothing when one of those tickets is one you can't \
			 manage (`appeal` tickets need `VIEW_REPORTS`). Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) fn unblock_doc(op: TransformOperation) -> TransformOperation {
	op.id("unblockSupportContact")
		.summary("End a contact's block")
		.description(
			"Clears the block. Tickets resolved by the block stay resolved. A \
			 blacklisted account stays blocked. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) fn link_doc(op: TransformOperation) -> TransformOperation {
	op.id("sendSupportLinkButton")
		.summary("Send the Link Minecraft account button")
		.description(
			"Sends the Discord-only contact the Link Minecraft account button in the DM \
			 with the support bot. Staff can't link accounts directly. `409 \
			 already_linked` when the contact is already linked to a Minecraft account, \
			 `409 no_discord` when the contact has no Discord account and `409 closed` \
			 on a closed ticket. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

fn indefinite_until() -> SupportResult<DateTime<Utc>> {
	Utc.with_ymd_and_hms(contacts::INDEFINITE_YEAR, 1, 1, 0, 0, 0)
		.single()
		.ok_or_else(|| SupportError::internal("indefinite block date"))
}

async fn locked_contact(
	db: &impl ConnectionTrait,
	id: Uuid
) -> SupportResult<support_contacts::Model> {
	SupportContacts::find_by_id(id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)
}

async fn live_tickets(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> SupportResult<Vec<support_tickets::Model>> {
	Ok(SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.order_by_asc(support_tickets::Column::Number)
		.lock_exclusive()
		.all(db)
		.await?)
}

async fn latest_ticket(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> SupportResult<Option<support_tickets::Model>> {
	Ok(SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.order_by_desc(support_tickets::Column::Number)
		.one(db)
		.await?)
}

pub(super) async fn block(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<ContactPath>,
	Json(body): Json<BlockBody>
) -> SupportResult<Json<ContactBlock>> {
	let reason = body.reason.trim().to_owned();
	if reason.is_empty() {
		return Err(SupportError::invalid("Give a reason for the block"));
	}
	if reason.chars().count() > MAX_REASON_CHARS {
		return Err(SupportError::invalid(format!(
			"The reason can be at most {MAX_REASON_CHARS} characters"
		)));
	}
	let indefinite = body.until.is_none();
	let until = match body.until {
		Some(until) if until <= Utc::now() => {
			return Err(SupportError::invalid("until must be in the future"));
		}
		Some(until) => until,
		None => indefinite_until()?
	};
	let resolution = body.resolution.unwrap_or(SupportResolution::Spam);
	validate_resolution(resolution, None)?;
	if resolution == SupportResolution::BugFiled {
		return Err(SupportError::invalid(
			"bug_filed needs a filed issue on each ticket, so pick another resolution"
		));
	}
	let me = staff.user.id;

	let txn = state.database.begin().await?;
	let contact = locked_contact(&txn, path.id).await?;
	let live = live_tickets(&txn, contact.id).await?;
	for ticket in live
		.iter()
		.filter(|ticket| tickets::UNSOLVED.contains(&ticket.status))
	{
		staff
			.require(&txn, ticket, Need::Manage)
			.await
			.map_err(|error| match error {
				SupportError::NotFound => SupportError::Forbidden(
					"This contact has a ticket you can't manage, so you can't block them"
				),
				other => other
			})?;
	}
	let mut active: support_contacts::ActiveModel = contact.into();
	active.blocked_until = Set(Some(until.fixed_offset()));
	active.block_reason = Set(Some(reason.clone()));
	let contact = active.update(&txn).await?;

	let data = json!({
		"action": "block",
		"contact_id": contact.id,
		"until": until,
		"indefinite": indefinite,
		"reason": reason,
		"resolution": resolution,
	});
	let mut changed = Vec::new();
	let mut resolved_ticket_ids = Vec::new();
	for ticket in &live {
		events::write(&txn, ticket.id, Some(me), "block", data.clone()).await?;
	}
	if live.is_empty()
		&& let Some(ticket) = latest_ticket(&txn, contact.id).await?
	{
		events::write(&txn, ticket.id, Some(me), "block", data).await?;
	}
	for ticket in live {
		if !tickets::UNSOLVED.contains(&ticket.status) {
			continue;
		}
		let resolved =
			tickets::resolve(&txn, ticket, resolution, None, Some(me), "block").await?;
		resolved_ticket_ids.push(resolved.id);
		changed.push(resolved);
	}
	SupportQueuedMessages::update_many()
		.col_expr(
			support_queued_messages::Column::DeletedAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(support_queued_messages::Column::ContactId.eq(contact.id))
		.filter(support_queued_messages::Column::DeletedAt.is_null())
		.exec(&txn)
		.await?;
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(&txn).await?,
		None => None
	};
	txn.commit().await?;

	let runtime = &state.support_runtime;
	for ticket in &changed {
		runtime.staff_events().ticket_updated(ticket);
	}
	if let Some(user) = &user {
		for ticket in &changed {
			announce_ticket(&state, user, ticket).await;
		}
	}
	Ok(Json(ContactBlock {
		contact_id: contact.id,
		blocked_until: contact.blocked_until,
		block_reason: contact.block_reason,
		indefinite,
		resolved_ticket_ids
	}))
}

pub(super) async fn unblock(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<ContactPath>
) -> SupportResult<StatusCode> {
	let txn = state.database.begin().await?;
	let contact = locked_contact(&txn, path.id).await?;
	if contact.blocked_until.is_none() && contact.block_reason.is_none() {
		return Ok(StatusCode::NO_CONTENT);
	}
	let live = live_tickets(&txn, contact.id).await?;
	let mut active: support_contacts::ActiveModel = contact.into();
	active.blocked_until = Set(None);
	active.block_reason = Set(None);
	let contact = active.update(&txn).await?;
	let data = json!({ "action": "unblock", "contact_id": contact.id });
	for ticket in &live {
		events::write(&txn, ticket.id, Some(staff.user.id), "block", data.clone())
			.await?;
	}
	if live.is_empty()
		&& let Some(ticket) = latest_ticket(&txn, contact.id).await?
	{
		events::write(&txn, ticket.id, Some(staff.user.id), "block", data).await?;
	}
	txn.commit().await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn link_button(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<ContactPath>,
	Json(body): Json<LinkButtonBody>
) -> SupportResult<StatusCode> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let contact = contacts::by_id(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = tickets::of_contact(&txn, contact.id, body.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	if contact.user_id.is_some() {
		return Err(SupportError::conflict(
			"already_linked",
			"This player's Discord is already linked to a Minecraft account."
		));
	}
	let Some(discord_user_id) = contact.discord_user_id.clone() else {
		return Err(SupportError::conflict(
			"no_discord",
			"This contact has no Discord account to send the button to."
		));
	};
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	let content = copy::welcome_link_line();
	let line = messages::system_line(&txn, cipher, ticket.id, content).await?;
	let delivery_id = discord::say(&txn, cipher, &discord_user_id, Say {
		message_id: Some(line.id),
		components: json!([discord::link_row(&discord_user_id)]),
		..Say::text(Some(ticket.id), content)
	})
	.await?;
	events::write(
		&txn,
		ticket.id,
		Some(staff.user.id),
		"link_button",
		json!({ "delivery_id": delivery_id, "message_id": line.id })
	)
	.await?;
	txn.commit().await?;

	let runtime = &state.support_runtime;
	runtime.stream().wake();
	runtime.staff_events().message(&ticket, &line);
	Ok(StatusCode::NO_CONTENT)
}
