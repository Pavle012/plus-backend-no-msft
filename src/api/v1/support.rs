//! Lets the support bridge (PolyHelper) relay support chats to and from staff.

use aide::{
	OperationInput,
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
};
use axum::{
	Json,
	extract::{FromRequestParts, Path, Query, State},
	http::{header::AUTHORIZATION, request::Parts},
};
use std::collections::HashMap;

use chrono::{DateTime, FixedOffset};
use entities::{
	group_messages, groups, prelude::*, sea_orm_active_enums::GroupKind, user,
};
use hmac::{Hmac, Mac};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Select,
};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use uuid::Uuid;

use crate::api::{
	ApiState,
	v0::{
		groups::messages::deliver,
		support::{SupportError, support_account},
	},
};

const DEFAULT_LIMIT: u64 = 100;
const MAX_LIMIT: u64 = 200;

/// Constant-time, and length-hiding since both sides are MACed first.
fn token_matches(given: &str, expected: &str) -> bool {
	let mac = |token: &str| {
		let mut mac = Hmac::<Sha256>::new_from_slice(b"support-bridge-token")
			.expect("HMAC accepts any key length");
		mac.update(token.as_bytes());
		mac
	};
	mac(given)
		.verify_slice(&mac(expected).finalize().into_bytes())
		.is_ok()
}

/// A request authenticated with `SUPPORT_BRIDGE_TOKEN`.
struct Bridge;

impl OperationInput for Bridge {}

impl FromRequestParts<ApiState> for Bridge {
	type Rejection = SupportError;

	async fn from_request_parts(parts: &mut Parts, state: &ApiState) -> Result<Self, Self::Rejection> {
		let config = state.support.as_ref().ok_or(SupportError::Disabled)?;
		let given = parts
			.headers
			.get(AUTHORIZATION)
			.and_then(|header| header.to_str().ok())
			.and_then(|header| header.strip_prefix("Bearer "))
			.ok_or(SupportError::Unauthorized)?;
		if !token_matches(given, &config.bridge_token) {
			return Err(SupportError::Unauthorized);
		}
		Ok(Self)
	}
}

#[derive(Debug, Serialize, JsonSchema)]
struct Info {
	support_uuid: Uuid,
	max_message_length: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MessagesQuery {
	/// Only messages with a greater id.
	after: Option<i64>,
	/// 1 to 200, default 100.
	limit: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Messages {
	messages: Vec<Message>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Message {
	id: i64,
	group_id: i32,
	sender_uuid: Uuid,
	sender_username: Option<String>,
	content: String,
	sent_at: DateTime<FixedOffset>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendRequest {
	content: String,
	/// Show the reply as from this player (not added to the group), else as the Support account.
	as_uuid: Option<Uuid>,
	/// Retrying with the same key returns the original message instead of sending again.
	idempotency_key: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Sent {
	id: i64,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/support/info",
			get_with(self::info, |op| {
				op.id("getSupportBridgeInfo")
					.summary("Support account and message limits, for the support bridge")
					.tag("support")
			}),
		)
		.api_route(
			"/support/messages",
			get_with(self::messages, |op| {
				op.id("listSupportMessages")
					.summary("Poll player-sent messages across all support chats")
					.description(
						"Oldest first. Excludes deleted messages and everything the bridge \
						 itself sent.",
					)
					.tag("support")
			}),
		)
		.api_route(
			"/support/groups/{group_id}/messages",
			post_with(self::send, |op| {
				op.id("sendSupportMessage")
					.summary("Send a staff reply into a support chat")
					.tag("support")
			}),
		)
}

#[tracing::instrument(level = "debug", skip(state, _bridge))]
async fn info(State(state): State<ApiState>, _bridge: Bridge) -> Result<Json<Info>, SupportError> {
	let config = state.support.as_ref().ok_or(SupportError::Disabled)?;
	Ok(Json(Info {
		support_uuid: config.account_uuid,
		max_message_length: state.settings.get().chat.max_message_length,
	}))
}

/// Messages players sent in support groups: not deleted, and neither sent by
/// nor on behalf of the Support account. `deliver` commits support messages in
/// id order, so the `after` cursor never skips one.
fn player_messages(support_id: i32, after: i64) -> Select<GroupMessages> {
	GroupMessages::find()
		.inner_join(Groups)
		.filter(groups::Column::Kind.eq(GroupKind::Support))
		.filter(group_messages::Column::Id.gt(after))
		.filter(group_messages::Column::DeletedAt.is_null())
		.filter(group_messages::Column::SenderId.ne(support_id))
		.filter(
			Condition::any()
				.add(group_messages::Column::SentById.is_null())
				.add(group_messages::Column::SentById.ne(support_id)),
		)
		.order_by_asc(group_messages::Column::Id)
}

#[tracing::instrument(level = "debug", skip(state, _bridge))]
async fn messages(
	State(state): State<ApiState>,
	_bridge: Bridge,
	Query(query): Query<MessagesQuery>,
) -> Result<Json<Messages>, SupportError> {
	let support = support_account(&state).await?;
	let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

	let rows = player_messages(support.id, query.after.unwrap_or(0))
		.limit(limit)
		.all(&state.database)
		.await?;
	let senders = User::find()
		.filter(user::Column::Id.is_in(rows.iter().map(|row| row.sender_id)))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|user| (user.id, user))
		.collect::<HashMap<_, _>>();

	Ok(Json(Messages {
		messages: rows
			.into_iter()
			.filter_map(|message| {
				let sender = senders.get(&message.sender_id)?;
				Some(Message {
					id: message.id,
					group_id: message.group_id,
					sender_uuid: sender.minecraft_uuid,
					sender_username: sender.username.clone(),
					content: message.content,
					sent_at: message.sent_at,
				})
			})
			.collect(),
	}))
}

#[tracing::instrument(level = "debug", skip(state, _bridge))]
async fn send(
	State(state): State<ApiState>,
	_bridge: Bridge,
	Path(group_id): Path<i32>,
	Json(body): Json<SendRequest>,
) -> Result<Json<Sent>, SupportError> {
	let support = support_account(&state).await?;
	let group = Groups::find_by_id(group_id)
		.filter(groups::Column::Kind.eq(GroupKind::Support))
		.one(&state.database)
		.await?
		.ok_or(SupportError::GroupMissing)?;

	let content = body.content.trim();
	let max = state.settings.get().chat.max_message_length;
	if content.is_empty() || content.chars().count() > max {
		return Err(SupportError::InvalidContent(max));
	}

	if let Some(key) = body.idempotency_key
		&& let Some(existing) = GroupMessages::find()
			.filter(group_messages::Column::GroupId.eq(group.id))
			.filter(group_messages::Column::IdempotencyKey.eq(key))
			.one(&state.database)
			.await?
	{
		return Ok(Json(Sent { id: existing.id }));
	}

	let staff = match body.as_uuid {
		Some(uuid) => {
			User::find()
				.filter(user::Column::MinecraftUuid.eq(uuid))
				.one(&state.database)
				.await?
		}
		None => None,
	};
	let sender = staff.unwrap_or_else(|| support.clone());

	let message = deliver(
		&state,
		&group,
		&sender,
		Some(support.id),
		content,
		body.idempotency_key,
	)
	.await?;
	Ok(Json(Sent { id: message.id }))
}

#[cfg(test)]
mod tests {
	use sea_orm::{DbBackend, QueryTrait};

	use super::{player_messages, token_matches};

	#[test]
	fn bridge_token_must_match_exactly() {
		assert!(token_matches("s3cret", "s3cret"));
		assert!(!token_matches("s3cre", "s3cret"));
		assert!(!token_matches("s3cret ", "s3cret"));
		assert!(!token_matches("", "s3cret"));
		assert!(!token_matches("S3CRET", "s3cret"));
	}

	#[test]
	fn player_messages_excludes_bridge_sends() {
		let sql = player_messages(7, 42).build(DbBackend::Postgres).to_string();
		assert!(sql.contains(r#""groups"."kind" = (CAST('support' AS "group_kind"))"#) || sql.contains("'support'"), "{sql}");
		assert!(sql.contains(r#""group_messages"."id" > 42"#), "{sql}");
		assert!(sql.contains(r#""group_messages"."deleted_at" IS NULL"#), "{sql}");
		assert!(sql.contains(r#""group_messages"."sender_id" <> 7"#), "{sql}");
		assert!(
			sql.contains(r#"("group_messages"."sent_by_id" IS NULL OR "group_messages"."sent_by_id" <> 7)"#),
			"{sql}"
		);
		assert!(sql.ends_with(r#"ORDER BY "group_messages"."id" ASC"#), "{sql}");
	}
}
