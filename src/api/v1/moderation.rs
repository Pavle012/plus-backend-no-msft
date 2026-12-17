use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use chrono::{DateTime, FixedOffset};
use entities::{
	group_message_edits,
	prelude::*,
	sea_orm_active_enums::{GroupKind, MessageDeletedBy, StaffAccessScope},
};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState, admin_error_response,
	message_privacy::open,
	permissions::{Require, perm},
	v0::groups::{
		GroupError, load_group,
		messages::{load_live_message, mark_deleted},
	},
	v1::staff_access::{Access, MAX_REASON_CHARS, reason, record},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub(super) enum ModerationError {
	#[error("No such message")]
	MessageMissing,
	#[error("Support messages are handled in support")]
	SupportMessage,
	#[error(
		"Give a reason of up to {} characters. It goes in the staff access log.",
		MAX_REASON_CHARS
	)]
	ReasonRequired,
	#[error("Database error: {0}")]
	Database(#[from] DbErr),
}

impl From<GroupError> for ModerationError {
	fn from(error: GroupError) -> Self {
		match error {
			GroupError::Database(error) => Self::Database(error),
			_ => Self::MessageMissing,
		}
	}
}

impl IntoResponse for ModerationError {
	fn into_response(self) -> Response {
		admin_error_response(
			match self {
				Self::MessageMissing => StatusCode::NOT_FOUND,
				Self::SupportMessage => StatusCode::CONFLICT,
				Self::ReasonRequired => StatusCode::BAD_REQUEST,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminDeleteGroupMessage")
		.summary("Delete any chat message")
		.description(
			"Removes a message from a DM, group or party chat. Members see it as removed by \
			 staff (`deleted_by: staff`). The content stays for reports until the deleted \
			 content sweeper blanks it. Requires `MODERATE_CHAT`.",
		)
		.tag("moderation")
}

fn history_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminGroupMessageHistory")
		.summary("Show a chat message with its edit history")
		.description(
			"Returns the message, deleted or not, with every earlier version oldest first. \
			 Content blanked by the deleted content sweeper comes back empty. `reason` is \
			 required and goes in the staff access log with the sender as the target. \
			 Requires `MODERATE_CHAT`.",
		)
		.tag("moderation")
}

#[derive(Debug, Deserialize, JsonSchema)]
struct HistoryQuery {
	reason: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct EarlierVersion {
	content: String,
	replaced_at: DateTime<FixedOffset>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct MessageHistory {
	message_id: i64,
	group_id: i32,
	sender: Option<Uuid>,
	content: String,
	sent_at: DateTime<FixedOffset>,
	edited_at: Option<DateTime<FixedOffset>>,
	deleted_at: Option<DateTime<FixedOffset>>,
	deleted_by: Option<MessageDeletedBy>,
	edits: Vec<EarlierVersion>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/admin/groups/{id}/messages/{message_id}",
		get_with(self::history, self::history_doc)
			.delete_with(self::delete, self::delete_doc),
	)
}

#[tracing::instrument(level = "debug", skip(state, auth, query))]
async fn history(
	State(state): State<ApiState>,
	auth: Require<{ perm::MODERATE_CHAT }>,
	Path((id, message_id)): Path<(i32, i64)>,
	Query(query): Query<HistoryQuery>,
) -> Result<Json<MessageHistory>, ModerationError> {
	let reason =
		reason(query.reason.as_deref()).ok_or(ModerationError::ReasonRequired)?;
	let message = GroupMessages::find_by_id(message_id)
		.one(&state.database)
		.await?
		.filter(|message| message.group_id == id)
		.ok_or(ModerationError::MessageMissing)?;
	record(
		&state.database,
		StaffAccessScope::MessageHistory,
		Access {
			target_id: Some(message.sender_id),
			reason: Some(reason),
			group_id: Some(message.group_id),
			message_id: Some(message.id),
			..Access::by(&auth.0)
		},
	)
	.await?;
	let sender = User::find_by_id(message.sender_id)
		.one(&state.database)
		.await?
		.map(|user| user.minecraft_uuid);
	let edits = GroupMessageEdits::find()
		.filter(group_message_edits::Column::MessageId.eq(message.id))
		.order_by_asc(group_message_edits::Column::Id)
		.all(&state.database)
		.await?
		.into_iter()
		.map(|edit| EarlierVersion {
			content: open(&state, &edit.content),
			replaced_at: edit.replaced_at,
		})
		.collect();

	Ok(Json(MessageHistory {
		message_id: message.id,
		group_id: message.group_id,
		sender,
		content: open(&state, &message.content),
		sent_at: message.sent_at,
		edited_at: message.edited_at,
		deleted_at: message.deleted_at,
		deleted_by: message.deleted_by,
		edits,
	}))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn delete(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MODERATE_CHAT }>,
	Path((id, message_id)): Path<(i32, i64)>,
) -> Result<StatusCode, ModerationError> {
	if load_group(&state, id).await?.kind == GroupKind::Support {
		return Err(ModerationError::SupportMessage);
	}
	let message = load_live_message(&state, id, message_id).await?;
	mark_deleted(&state, message, MessageDeletedBy::Staff, None).await?;
	Ok(StatusCode::NO_CONTENT)
}
