use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::Utc;
use entities::{prelude::*, support_contacts, support_events, support_screenings};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	Set,
	TransactionTrait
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
		events,
		screening::{self, CLEARED, CUTOFF_EVENT, SCREEN_EVENT},
		staff::access::{ManageGate, Need, StaffGate},
		tickets
	}
};

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct FlagPath {
	id: Uuid,
	event_id: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct FlagCleared {
	event_id: i64,
	cutoff_lifted: bool
}

pub(super) fn clear_doc(op: TransformOperation) -> TransformOperation {
	op.id("clearSupportScreenFlag")
		.summary("Not a problem: clear a screening flag")
		.description(
			"Clears the flag or classifier refusal that the `screen` event `event_id` \
			 recorded (`action` `flagged` or `refused`) and writes a `screen` event \
			 with `action: cleared`, who cleared it and the flag's `event_id`. The \
			 agent sees the item again from its next turn; the ticket stays with staff \
			 until someone hands it back. The cutoff recounts without the flag \
			 (refusals never count toward it), and a contact now under the limit has \
			 the cutoff lifted with an `agent_cutoff` event. `409 not_flagged` when the \
			 flag is already cleared. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn clear(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<FlagPath>
) -> SupportResult<Json<FlagCleared>> {
	let settings = state.settings.get();
	let screening = &settings.support_agent.screening;
	let db = &state.database;
	let peek = tickets::by_id(db, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &peek, Need::Manage).await?;
	let flag_event = SupportEvents::find_by_id(path.event_id)
		.filter(support_events::Column::TicketId.eq(peek.id))
		.filter(support_events::Column::Kind.eq(SCREEN_EVENT))
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let now = Utc::now();
	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, peek.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let row = SupportScreenings::find()
		.filter(support_screenings::Column::EventId.eq(flag_event.id))
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if row.cleared_at.is_some() {
		return Err(SupportError::conflict(
			"not_flagged",
			"This flag is already cleared"
		));
	}
	let source = row.source.clone();
	let mut active: support_screenings::ActiveModel = row.into();
	active.state = Set(CLEARED.to_owned());
	active.cleared_at = Set(Some(now.fixed_offset()));
	active.cleared_by = Set(Some(staff.user.id));
	active.updated_at = Set(now.fixed_offset());
	active.update(&txn).await?;
	let mut data = json!({
		"action": "cleared",
		"event_id": flag_event.id,
		"source": source,
		"by": staff.user.id,
	});
	for field in [
		"message_id",
		"contact_id",
		"attachment_id",
		"ticket_id",
		"digest_hash"
	] {
		if let Some(value) = flag_event.data.get(field).filter(|value| !value.is_null()) {
			data[field] = value.clone();
		}
	}
	let event_id =
		events::write(&txn, peek.id, Some(staff.user.id), SCREEN_EVENT, data).await?;
	let count =
		screening::flag_count(&txn, contact.id, screening.cutoff_window_days).await?;
	let active_cutoff = contact
		.agent_cutoff_until
		.is_some_and(|until| until > now.fixed_offset());
	let cutoff_lifted = active_cutoff && count < u64::from(screening.cutoff_flags);
	if cutoff_lifted {
		let until = contact.agent_cutoff_until;
		let mut active: support_contacts::ActiveModel = contact.into();
		active.agent_cutoff_until = Set(None);
		active.update(&txn).await?;
		events::write(
			&txn,
			peek.id,
			Some(staff.user.id),
			CUTOFF_EVENT,
			json!({ "action": "lifted", "was_until": until, "flags": count, "by": staff.user.id })
		)
		.await?;
	}
	txn.commit().await?;
	tracing::info!(by = staff.user.id, ticket = %peek.id, "Cleared a screening flag");
	if let Some(ticket) = tickets::by_id(db, peek.id).await? {
		state.support_runtime.staff_events().ticket_updated(&ticket);
	}
	Ok(Json(FlagCleared {
		event_id,
		cutoff_lifted
	}))
}
