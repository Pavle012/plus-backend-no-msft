use aide::{
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, patch_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, FixedOffset, Utc};
use entities::{
	group_message_edits, group_messages, groups,
	prelude::{GroupMessageEdits, GroupMessages},
	sea_orm_active_enums::{GroupKind, MessageDeletedBy, SessionInviteStatus},
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
	QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use tokio::time::interval;
use tracing::warn;
use uuid::Uuid;

use crate::api::{
	ApiState,
	admin_audit::{self, Actor, Via},
	message_privacy::{open, seal, seal_if_plain},
	v0::account::{TokenAccess, TokenStaff},
	v0::groups::{
		ChatPlayer, GroupError, enforce_special_chat_cooldown, load_group, member_and_delegate_ids,
		member_ids, require_membership,
		unread::{mark_read_up_to, push_for_group},
	},
	v0::social::{are_friends, is_blocked_either_way},
	v0::websocket::{send_to_owner, structs::ClientBoundPacket},
};

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SessionInviteInfo {
	id: i32,
	session_id: Uuid,
	status: SessionInviteStatus,
}

async fn load_invite_info(
	state: &ApiState,
	session_invite_id: Option<i32>,
) -> Result<Option<SessionInviteInfo>, GroupError> {
	use entities::prelude::*;

	let Some(id) = session_invite_id else {
		return Ok(None);
	};

	Ok(SessionInvites::find_by_id(id)
		.one(&state.database)
		.await?
		.map(|invite| SessionInviteInfo {
			id: invite.id,
			session_id: invite.session_id,
			status: invite.status,
		}))
}

async fn require_not_blocked_by_members(
	state: &ApiState,
	group: &entities::groups::Model,
	player_id: i32,
) -> Result<(), GroupError> {
	if group.kind != GroupKind::Dm {
		return Ok(());
	}

	let others = member_ids(state, group.id)
		.await?
		.into_iter()
		.filter(|id| *id != player_id);

	for other in others {
		if is_blocked_either_way(state, player_id, other).await? {
			return Err(GroupError::Blocked);
		}
	}

	Ok(())
}

async fn require_dm_still_open(
	state: &ApiState,
	group: &groups::Model,
	player_id: i32,
) -> Result<(), GroupError> {
	use entities::prelude::*;

	if group.kind != GroupKind::Dm {
		return Ok(());
	}

	let Some(peer_id) = member_ids(state, group.id)
		.await?
		.into_iter()
		.find(|id| *id != player_id)
	else {
		return Err(GroupError::AccountUnavailable);
	};
	let available = User::find_by_id(peer_id)
		.one(&state.database)
		.await?
		.is_some_and(|peer| !peer.blacklisted);
	if !available {
		return Err(GroupError::AccountUnavailable);
	}
	if !are_friends(state, player_id, peer_id).await? {
		return Err(GroupError::NoLongerFriends);
	}

	Ok(())
}

const DEFAULT_PAGE_SIZE: u64 = 50;
const MAX_PAGE_SIZE: u64 = 200;

#[derive(Debug, Serialize, JsonSchema)]
pub struct GroupMessage {
	id: i64,
	sender: Uuid,
	content: String,
	sent_at: DateTime<FixedOffset>,
	edited_at: Option<DateTime<FixedOffset>>,
	deleted_at: Option<DateTime<FixedOffset>>,
	deleted_by: Option<MessageDeletedBy>,
	session_invite: Option<SessionInviteInfo>,
	#[serde(skip_serializing_if = "Option::is_none")]
	sent_by: Option<SentBy>,
	sent_by_staff: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SentBy {
	id: Uuid,
	username: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GroupHistory {
	messages: Vec<GroupMessage>,
	edit_window_secs: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendMessageRequest {
	content: String,
	/// Optional client-generated key to make retried sends idempotent.
	idempotency_key: Option<Uuid>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditMessageRequest {
	content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct HistoryQuery {
	/// Return messages sent before this message id (for pagination).
	before: Option<i64>,
	limit: Option<u64>,
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGroupMessages")
		.summary("List messages in a DM or group chat")
		.tag("groups")
}

fn history_doc(op: TransformOperation) -> TransformOperation {
	op.id("listConversationMessages")
		.summary("List messages in a DM or group chat")
		.description(
			"Newest first. `edit_window_secs` is how long a sender can still edit a 			 message after sending it (`chat.edit_window_secs`).",
		)
		.tag("groups")
}

fn send_doc(op: TransformOperation) -> TransformOperation {
	op.id("sendGroupMessage")
		.summary("Send a message to a DM or group chat")
		.tag("groups")
}

fn edit_doc(op: TransformOperation) -> TransformOperation {
	op.id("editGroupMessage")
		.summary("Edit a message you sent")
		.description(
			"Only inside the edit window (`chat.edit_window_secs`, 15 minutes by default). \
			 After it, returns 409 `edit_window_closed`.",
		)
		.tag("groups")
}

fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteGroupMessage")
		.summary("Delete a message")
		.description(
			"Senders can delete their own messages. A group owner can delete any message \
			 in their group, and a party leader any message in party chat. \
			 `GroupMessageDeleted.deleted_by` tells members who did it.",
		)
		.tag("groups")
}

fn read_doc(op: TransformOperation) -> TransformOperation {
	op.id("markGroupRead")
		.summary("Mark a group chat as read up to a message")
		.tag("groups")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/{id}/messages", get_with(self::list, self::list_doc))
		.api_route("/{id}/messages", post_with(self::send, self::send_doc))
		.api_route(
			"/{id}/messages/{message_id}",
			patch_with(self::edit, self::edit_doc),
		)
		.api_route(
			"/{id}/messages/{message_id}",
			delete_with(self::delete, self::delete_doc),
		)
		.api_route("/{id}/read/{message_id}", post_with(self::mark_read, self::read_doc))
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/{id}/messages", get_with(self::history, self::history_doc))
}

pub(super) async fn notify_other_members(
	state: &ApiState,
	group_id: i32,
	exclude: i32,
	make_packet: impl Fn() -> ClientBoundPacket,
) -> Result<(), sea_orm::DbErr> {
	notify_members(state, group_id, Some(exclude), make_packet).await
}

pub(crate) async fn notify_members(
	state: &ApiState,
	group_id: i32,
	exclude: Option<i32>,
	make_packet: impl Fn() -> ClientBoundPacket,
) -> Result<(), sea_orm::DbErr> {
	use entities::{prelude::*, user};

	let ids = member_and_delegate_ids(state, group_id)
		.await?
		.into_iter()
		.filter(|id| Some(*id) != exclude)
		.collect::<Vec<_>>();

	let recipients = User::find()
		.filter(user::Column::Id.is_in(ids))
		.all(&state.database)
		.await?;

	for recipient in recipients {
		send_to_owner(state, recipient.minecraft_uuid, &make_packet).await;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip(state))]
async fn list(
	State(state): State<ApiState>,
	ChatPlayer {
		player, actual_id, ..
	}: ChatPlayer,
	access: TokenAccess,
	Path(id): Path<i32>,
	Query(query): Query<HistoryQuery>,
) -> Result<Json<Vec<GroupMessage>>, GroupError> {
	let staff_view = access == TokenAccess::SpecialChat || actual_id != player.id;
	Ok(Json(load_history(&state, &player, id, query, false, staff_view).await?))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn history(
	State(state): State<ApiState>,
	ChatPlayer {
		player, actual_id, ..
	}: ChatPlayer,
	access: TokenAccess,
	Path(id): Path<i32>,
	Query(query): Query<HistoryQuery>,
) -> Result<Json<GroupHistory>, GroupError> {
	let staff_view = access == TokenAccess::SpecialChat || actual_id != player.id;
	let messages = load_history(&state, &player, id, query, true, staff_view).await?;
	Ok(Json(GroupHistory {
		messages,
		edit_window_secs: state.settings.get().chat.edit_window_secs,
	}))
}

async fn load_history(
	state: &ApiState,
	player: &entities::user::Model,
	id: i32,
	query: HistoryQuery,
	include_deleted: bool,
	staff_view: bool,
) -> Result<Vec<GroupMessage>, GroupError> {
	use entities::{group_messages, prelude::*, user};
	use sea_orm::QueryOrder;

	require_membership(state, id, player.id).await?;

	let limit = query.limit.unwrap_or(DEFAULT_PAGE_SIZE).min(MAX_PAGE_SIZE);

	let mut select = GroupMessages::find().filter(group_messages::Column::GroupId.eq(id));
	if !include_deleted {
		select = select.filter(group_messages::Column::DeletedAt.is_null());
	}
	if let Some(before) = query.before {
		select = select.filter(group_messages::Column::Id.lt(before));
	}

	let rows = select
		.order_by_desc(group_messages::Column::Id)
		.limit(limit)
		.all(&state.database)
		.await?;

	let sender_ids = rows.iter().map(|row| row.sender_id).collect::<Vec<_>>();
	let senders = User::find()
		.filter(user::Column::Id.is_in(sender_ids))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|user| (user.id, user.minecraft_uuid))
		.collect::<std::collections::HashMap<_, _>>();

	let staff_ids = rows
		.iter()
		.filter_map(|row| row.sent_by_id)
		.filter(|_| staff_view)
		.collect::<Vec<_>>();
	let staff = if staff_ids.is_empty() {
		std::collections::HashMap::new()
	} else {
		User::find()
			.filter(user::Column::Id.is_in(staff_ids))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|user| {
				(
					user.id,
					SentBy {
						id: user.minecraft_uuid,
						username: user.username,
					},
				)
			})
			.collect::<std::collections::HashMap<_, _>>()
	};

	let invite_ids = rows
		.iter()
		.filter_map(|row| row.session_invite_id)
		.collect::<Vec<_>>();
	let invites = if invite_ids.is_empty() {
		std::collections::HashMap::new()
	} else {
		SessionInvites::find()
			.filter(entities::session_invites::Column::Id.is_in(invite_ids))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|invite| {
				(
					invite.id,
					SessionInviteInfo {
						id: invite.id,
						session_id: invite.session_id,
						status: invite.status,
					},
				)
			})
			.collect::<std::collections::HashMap<_, _>>()
	};

	Ok(rows
		.into_iter()
		.filter_map(|row| {
			let session_invite = row
				.session_invite_id
				.and_then(|id| invites.get(&id))
				.cloned();
			let sent_by = row.sent_by_id.and_then(|id| staff.get(&id)).cloned();
			senders.get(&row.sender_id).map(|uuid| GroupMessage {
				id: row.id,
				sender: *uuid,
				content: if row.deleted_at.is_some() {
					String::new()
				} else {
					open(state, &row.content)
				},
				sent_at: row.sent_at,
				edited_at: row.edited_at,
				deleted_at: row.deleted_at,
				deleted_by: row.deleted_by,
				session_invite,
				sent_by,
				sent_by_staff: row.impersonation_id.is_some(),
			})
		})
		.collect())
}

/// Persists a message and pushes it to every member and delegate except
/// `sent_by_id` (or `sender` when sent directly).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn deliver(
	state: &ApiState,
	group: &entities::groups::Model,
	sender: &entities::user::Model,
	sent_by_id: Option<i32>,
	sent_by_token_id: Option<i32>,
	exclude: Option<i32>,
	impersonation_id: Option<Uuid>,
	content: &str,
	idempotency_key: Option<Uuid>,
) -> Result<entities::group_messages::Model, sea_orm::DbErr> {
	use entities::{group_messages, prelude::*};

	let group_id = group.id;
	let txn = state.database.begin().await?;
	let mut message = GroupMessages::insert(group_messages::ActiveModel {
		group_id: Set(group_id),
		sender_id: Set(sender.id),
		sent_by_id: Set(sent_by_id),
		sent_by_token_id: Set(sent_by_token_id),
		content: Set(seal(state, content)),
		sent_at: ActiveValue::NotSet,
		edited_at: Set(None),
		deleted_at: Set(None),
		idempotency_key: Set(idempotency_key),
		impersonation_id: Set(impersonation_id),
		..Default::default()
	})
	.exec_with_returning(&txn)
	.await?;
	txn.commit().await?;
	message.content = content.to_owned();
	push_for_group(state, group_id);

	notify_members(state, group_id, exclude, || {
		ClientBoundPacket::GroupMessageReceived {
			group_id,
			message_id: message.id,
			sender: sender.minecraft_uuid,
			content: message.content.clone(),
			sent_at: message.sent_at,
			session_invite_id: None,
			session_invite_status: None,
			sent_by_staff: impersonation_id.is_some(),
		}
	})
	.await?;

	Ok(message)
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn send(
	State(state): State<ApiState>,
	ChatPlayer {
		player,
		actual_id,
		impersonation,
	}: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path(id): Path<i32>,
	Json(body): Json<SendMessageRequest>,
) -> Result<(StatusCode, Json<GroupMessage>), GroupError> {
	use entities::{group_messages, prelude::*};

	if let Some(staff) = staff {
		let via = match staff {
			Actor::Player(_) => Via::Panel,
			Actor::Token(_) => Via::Api,
		};
		admin_audit::note_actor(staff, via);
		admin_audit::note_gated();
	}
	let (staff_user, staff_token) = match staff {
		Some(Actor::Player(id)) => (Some(id), None),
		Some(Actor::Token(id)) => (None, Some(id)),
		None => (None, None),
	};
	require_membership(&state, id, player.id).await?;
	let group = load_group(&state, id).await?;
	require_dm_still_open(&state, &group, player.id).await?;
	require_not_blocked_by_members(&state, &group, player.id).await?;

	let content = body.content.trim();
	let max = state.settings.get().chat.max_message_length;
	if content.is_empty() || content.chars().count() > max {
		return Err(GroupError::InvalidContent(max));
	}

	if let Some(key) = body.idempotency_key
		&& let Some(existing) = GroupMessages::find()
			.filter(group_messages::Column::GroupId.eq(id))
			.filter(group_messages::Column::IdempotencyKey.eq(key))
			.one(&state.database)
			.await?
	{
		return Ok((
			StatusCode::OK,
			Json(GroupMessage {
				id: existing.id,
				sender: player.minecraft_uuid,
				content: if existing.deleted_at.is_some() {
					String::new()
				} else {
					open(&state, &existing.content)
				},
				sent_at: existing.sent_at,
				edited_at: existing.edited_at,
				deleted_at: existing.deleted_at,
				deleted_by: existing.deleted_by,
				session_invite: None,
				sent_by: None,
				sent_by_staff: existing.impersonation_id.is_some(),
			}),
		));
	}

	if state.chat_limit.check(player.id).await.is_some() {
		return Err(GroupError::TooManyMessages);
	}

	enforce_special_chat_cooldown(&state, &group, player.id).await?;

	let message = deliver(
		&state,
		&group,
		&player,
		staff_user.or((actual_id != player.id).then_some(actual_id)),
		staff_token,
		(impersonation.is_none() && actual_id != player.id).then_some(actual_id),
		impersonation,
		content,
		body.idempotency_key,
	)
	.await?;

	Ok((
		StatusCode::CREATED,
		Json(GroupMessage {
			id: message.id,
			sender: player.minecraft_uuid,
			content: message.content,
			sent_at: message.sent_at,
			edited_at: message.edited_at,
			deleted_at: None,
			deleted_by: None,
			session_invite: None,
			sent_by: None,
			sent_by_staff: impersonation.is_some(),
		}),
	))
}

pub(crate) async fn load_live_message(
	state: &ApiState,
	group_id: i32,
	message_id: i64,
) -> Result<group_messages::Model, GroupError> {
	use entities::prelude::*;

	GroupMessages::find_by_id(message_id)
		.one(&state.database)
		.await?
		.filter(|message| message.group_id == group_id && message.deleted_at.is_none())
		.ok_or(GroupError::MessageMissing)
}

async fn load_own_message(
	state: &ApiState,
	group_id: i32,
	message_id: i64,
	sender_id: i32,
) -> Result<group_messages::Model, GroupError> {
	let message = load_live_message(state, group_id, message_id).await?;

	if message.sender_id != sender_id {
		return Err(GroupError::MessageForbidden);
	}

	Ok(message)
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn edit(
	State(state): State<ApiState>,
	ChatPlayer {
		player,
		actual_id,
		impersonation,
	}: ChatPlayer,
	Path((id, message_id)): Path<(i32, i64)>,
	Json(body): Json<EditMessageRequest>,
) -> Result<Json<GroupMessage>, GroupError> {
	require_membership(&state, id, player.id).await?;
	let message = load_own_message(&state, id, message_id, player.id).await?;
	let group = load_group(&state, id).await?;
	require_dm_still_open(&state, &group, player.id).await?;
	require_not_blocked_by_members(&state, &group, player.id).await?;

	let settings = state.settings.get();
	let window = Duration::seconds(
		i64::try_from(settings.chat.edit_window_secs).unwrap_or(i64::MAX),
	);
	if Utc::now() - message.sent_at.with_timezone(&Utc) > window {
		return Err(GroupError::EditWindowClosed(
			settings.chat.edit_window_secs.div_ceil(60).max(1),
		));
	}

	let content = body.content.trim();
	let max = settings.chat.max_message_length;
	if content.is_empty() || content.chars().count() > max {
		return Err(GroupError::InvalidContent(max));
	}

	let session_invite_id = message.session_invite_id;
	let txn = state.database.begin().await?;
	let message = GroupMessages::find_by_id(message.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.filter(|message| message.deleted_at.is_none())
		.ok_or(GroupError::MessageMissing)?;
	let mut message = if open(&state, &message.content) == content {
		message
	} else {
		GroupMessageEdits::insert(group_message_edits::ActiveModel {
			message_id: Set(message.id),
			content: Set(seal_if_plain(&state, message.content.clone())),
			replaced_at: ActiveValue::NotSet,
			..Default::default()
		})
		.exec_without_returning(&txn)
		.await?;
		let mut active: group_messages::ActiveModel = message.into();
		active.content = Set(seal(&state, content));
		active.edited_at = Set(Some(Utc::now().into()));
		active.update(&txn).await?
	};
	txn.commit().await?;
	message.content = content.to_owned();

	let exclude = (impersonation.is_none() && actual_id != player.id).then_some(actual_id);
	notify_members(&state, id, exclude, || ClientBoundPacket::GroupMessageEdited {
		group_id: id,
		message_id: message.id,
		content: message.content.clone(),
		session_invite_status: None,
	})
	.await?;

	Ok(Json(GroupMessage {
		id: message.id,
		sender: player.minecraft_uuid,
		content: message.content,
		sent_at: message.sent_at,
		edited_at: message.edited_at,
		deleted_at: None,
		deleted_by: None,
		session_invite: load_invite_info(&state, session_invite_id).await?,
		sent_by: None,
		sent_by_staff: message.impersonation_id.is_some(),
	}))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn delete(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	Path((id, message_id)): Path<(i32, i64)>,
) -> Result<StatusCode, GroupError> {
	let group = load_group(&state, id).await?;
	let message = load_live_message(&state, id, message_id).await?;
	let deleted_by = deleter_role(&state, &group, &message, player.id)
		.await?
		.ok_or(GroupError::MessageForbidden)?;
	if deleted_by != MessageDeletedBy::Sender {
		require_membership(&state, id, player.id).await?;
	}

	mark_deleted(&state, message, deleted_by, None).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn deleter_role(
	state: &ApiState,
	group: &groups::Model,
	message: &group_messages::Model,
	player_id: i32,
) -> Result<Option<MessageDeletedBy>, GroupError> {
	use entities::{parties, prelude::*};

	if message.sender_id == player_id {
		return Ok(Some(MessageDeletedBy::Sender));
	}
	Ok(match group.kind {
		GroupKind::Group if group.owner_id == Some(player_id) => {
			Some(MessageDeletedBy::Owner)
		}
		GroupKind::Party => Parties::find()
			.filter(parties::Column::ChatGroupId.eq(group.id))
			.filter(parties::Column::LeaderId.eq(player_id))
			.one(&state.database)
			.await?
			.map(|_| MessageDeletedBy::PartyLeader),
		_ => None,
	})
}

pub(crate) async fn mark_deleted(
	state: &ApiState,
	message: group_messages::Model,
	deleted_by: MessageDeletedBy,
	exclude: Option<i32>,
) -> Result<(), DbErr> {
	let (group_id, message_id) = (message.group_id, message.id);
	let mut active: group_messages::ActiveModel = message.into();
	active.deleted_at = Set(Some(Utc::now().into()));
	active.deleted_by = Set(Some(deleted_by));
	active.update(&state.database).await?;
	push_for_group(state, group_id);

	notify_members(state, group_id, exclude, || {
		ClientBoundPacket::GroupMessageDeleted {
			group_id,
			message_id,
			deleted_by,
		}
	})
	.await
}

pub(in crate::api) fn spawn_deleted_content_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = interval(StdDuration::from_secs(60 * 60));
		loop {
			interval.tick().await;
			if let Err(error) = blank_deleted_content(&state).await {
				warn!("Unable to blank deleted message content: {error}");
			}
		}
	});
}

async fn blank_deleted_content(state: &ApiState) -> Result<(), DbErr> {
	let retention = Duration::seconds(
		i64::try_from(state.settings.get().chat.deleted_content_retention_secs)
			.unwrap_or(i64::MAX),
	);
	let cutoff: DateTime<FixedOffset> = (Utc::now() - retention).into();
	let backend = state.database.get_database_backend();

	let edits = state
		.database
		.execute(Statement::from_sql_and_values(
			backend,
			"UPDATE group_message_edits SET content = '' WHERE content <> '' AND message_id IN \
			 (SELECT id FROM group_messages WHERE deleted_at < $1)",
			[cutoff.into()],
		))
		.await?;
	let messages = state
		.database
		.execute(Statement::from_sql_and_values(
			backend,
			"UPDATE group_messages SET content = '' WHERE deleted_at < $1 AND content <> ''",
			[cutoff.into()],
		))
		.await?;

	if messages.rows_affected() > 0 || edits.rows_affected() > 0 {
		tracing::info!(
			messages = messages.rows_affected(),
			edits = edits.rows_affected(),
			"Blanked deleted message content"
		);
	}
	Ok(())
}

#[tracing::instrument(level = "debug", skip(state))]
async fn mark_read(
	State(state): State<ApiState>,
	ChatPlayer {
		player,
		impersonation,
		..
	}: ChatPlayer,
	Path((id, message_id)): Path<(i32, i64)>,
) -> Result<StatusCode, GroupError> {
	require_membership(&state, id, player.id).await?;
	if impersonation.is_some() {
		return Ok(StatusCode::NO_CONTENT);
	}

	// Clients may send an id that doesn't correspond to a real row (e.g. a client-local optimistic/
	// pending message id used before the server has acked a send). last_read_message_id has a FK to
	// group_messages, so inserting an unknown id would 500. Clamp to the newest real message in this
	// group instead of trusting the client-supplied id verbatim.
	let message_id = match entities::prelude::GroupMessages::find_by_id(message_id)
		.filter(entities::group_messages::Column::GroupId.eq(id))
		.one(&state.database)
		.await?
	{
		Some(_) => Some(message_id),
		None => {
			entities::prelude::GroupMessages::find()
				.filter(entities::group_messages::Column::GroupId.eq(id))
				.order_by_desc(entities::group_messages::Column::Id)
				.select_only()
				.column(entities::group_messages::Column::Id)
				.into_tuple::<i64>()
				.one(&state.database)
				.await?
		}
	};

	let Some(message_id) = message_id else {
		return Ok(StatusCode::NO_CONTENT);
	};

	mark_read_up_to(&state, id, &player, message_id).await?;

	Ok(StatusCode::NO_CONTENT)
}
