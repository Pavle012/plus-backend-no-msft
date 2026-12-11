use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{Json, extract::State};
use chrono::{DateTime, FixedOffset};
use schemars::JsonSchema;
use sea_orm::{ActiveValue, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::Serialize;

use crate::api::{
	ApiState,
	message_privacy::seal,
	v0::account::Impersonated,
	v0::groups::{
		ChatPlayer, GroupError, find_user_by_uuid, special_chat_cooldown_target, special_chat_cooldown_until,
		unread::push_for_group,
	},
	v0::social::is_blocked_either_way,
	v0::websocket::{send_to_owner, structs::ClientBoundPacket},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum SpecialChatError {
	#[error(transparent)]
	Group(#[from] GroupError),
}

impl axum::response::IntoResponse for SpecialChatError {
	fn into_response(self) -> axum::response::Response {
		match self {
			Self::Group(error) => error.into_response(),
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SpecialChatStatus {
	group_id: Option<i32>,
	cooldown_until: Option<DateTime<FixedOffset>>,
	is_special_chat_target: bool,
}

fn status_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSpecialChatStatus")
		.summary("Get (or eagerly create) the player's Special Chat group")
		.description(
			"Every configured Special Chat recipient is a member, alongside \
			 the authenticated player, of a single ordinary group chat that \
			 this endpoint eagerly creates (with its opening message from a \
			 recipient, if one is configured) the first time it's called. \
			 From then on it behaves exactly like any other group chat - \
			 message it via the normal /groups endpoints.",
		)
		.tag("special-chat")
}

pub(super) async fn setup_router() -> ApiRouter<ApiState> {
	ApiRouter::new().nest(
		"/special-chat",
		ApiRouter::new().api_route("/", get_with(self::status, self::status_doc)),
	)
}

async fn get_or_create_special_chat_group(
	state: &ApiState,
	player: &entities::user::Model,
	look_only: bool,
) -> Result<Option<(bool, entities::groups::Model, Vec<entities::user::Model>)>, SpecialChatError>
{
	use entities::{
		group_members, groups,
		prelude::*,
		sea_orm_active_enums::{GroupKind, GroupMemberRole},
	};
	use sea_orm::{ConnectionTrait, QueryOrder, Statement, TransactionTrait};

	let mut targets = Vec::new();
	let mut pending_target = false;
	for target_uuid in &state.special_chat_targets {
		if *target_uuid == player.minecraft_uuid {
			continue;
		}
		let Ok(target) = find_user_by_uuid(state, *target_uuid).await else {
			pending_target = true;
			continue;
		};
		if is_blocked_either_way(state, player.id, target.id)
			.await
			.map_err(GroupError::from)?
		{
			continue;
		}
		targets.push(target);
	}

	if targets.is_empty() {
		return Ok(None);
	}

	let txn = state.database.begin().await.map_err(GroupError::from)?;

	txn.execute(Statement::from_sql_and_values(
		txn.get_database_backend(),
		"SELECT pg_advisory_xact_lock(hashtext('special_chat'), $1)",
		[player.id.into()],
	))
	.await
	.map_err(GroupError::from)?;

	let existing_group_ids = GroupMembers::find()
		.filter(group_members::Column::UserId.eq(player.id))
		.inner_join(Groups)
		.filter(groups::Column::Kind.eq(GroupKind::Group))
		.filter(groups::Column::OwnerId.is_null())
		.filter(groups::Column::Name.is_null())
		.order_by_asc(group_members::Column::GroupId)
		.all(&txn)
		.await
		.map_err(GroupError::from)?
		.into_iter()
		.map(|member| member.group_id)
		.collect::<Vec<_>>();

	if let Some(&canonical_id) = existing_group_ids.first() {
		for group_id in &existing_group_ids {
			let existing_member_ids = GroupMembers::find()
				.filter(group_members::Column::GroupId.eq(*group_id))
				.all(&txn)
				.await
				.map_err(GroupError::from)?
				.into_iter()
				.map(|member| member.user_id)
				.collect::<Vec<_>>();

			for target in &targets {
				if !look_only && !existing_member_ids.contains(&target.id) {
					GroupMembers::insert(group_members::ActiveModel {
						group_id: Set(*group_id),
						user_id: Set(target.id),
						role: Set(GroupMemberRole::Member),
						joined_at: ActiveValue::NotSet,
						..Default::default()
					})
					.exec_without_returning(&txn)
					.await
					.map_err(GroupError::from)?;
				}
			}
		}

		let group = Groups::find_by_id(canonical_id)
			.one(&txn)
			.await
			.map_err(GroupError::from)?
			.ok_or(GroupError::GroupMissing)?;
		txn.commit().await.map_err(GroupError::from)?;
		return Ok(Some((false, group, targets)));
	}

	// A Special Chat converted to a normal chat stays the player's only chat with staff.
	let converted = GroupMembers::find()
		.filter(group_members::Column::UserId.eq(player.id))
		.inner_join(Groups)
		.filter(groups::Column::Kind.eq(GroupKind::Group))
		.filter(groups::Column::OwnerId.is_in(targets.iter().map(|target| target.id)))
		.one(&txn)
		.await
		.map_err(GroupError::from)?;

	if look_only || pending_target || converted.is_some() {
		txn.rollback().await.map_err(GroupError::from)?;
		return Ok(None);
	}

	let group = Groups::insert(groups::ActiveModel {
		kind: Set(GroupKind::Group),
		name: Set(None),
		owner_id: Set(None),
		created_at: ActiveValue::NotSet,
		..Default::default()
	})
	.exec_with_returning(&txn)
	.await
	.map_err(GroupError::from)?;

	for member_id in std::iter::once(player.id).chain(targets.iter().map(|target| target.id)) {
		GroupMembers::insert(group_members::ActiveModel {
			group_id: Set(group.id),
			user_id: Set(member_id),
			role: Set(GroupMemberRole::Member),
			joined_at: ActiveValue::NotSet,
			..Default::default()
		})
		.exec_without_returning(&txn)
		.await
		.map_err(GroupError::from)?;
	}

	txn.commit().await.map_err(GroupError::from)?;

	Ok(Some((true, group, targets)))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn status(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	Impersonated(impersonation): Impersonated,
) -> Result<Json<SpecialChatStatus>, SpecialChatError> {
	use entities::{group_messages, prelude::*};

	let is_special_chat_target = state.special_chat_targets.contains(&player.minecraft_uuid);

	if is_special_chat_target {
		return Ok(Json(SpecialChatStatus {
			group_id: None,
			cooldown_until: None,
			is_special_chat_target,
		}));
	}

	let Some((created, group, targets)) = get_or_create_special_chat_group(&state, &player, impersonation.is_some()).await?
	else {
		return Ok(Json(SpecialChatStatus { group_id: None, cooldown_until: None, is_special_chat_target }));
	};

	if created && let Some(opening_message) = state.special_chat_auto_reply.as_deref()
		&& let Some(sender) = targets.first()
	{
		let message = GroupMessages::insert(group_messages::ActiveModel {
			group_id: Set(group.id),
			sender_id: Set(sender.id),
			content: Set(seal(&state, opening_message)),
			sent_at: ActiveValue::NotSet,
			edited_at: Set(None),
			deleted_at: Set(None),
			idempotency_key: Set(None),
			..Default::default()
		})
		.exec_with_returning(&state.database)
		.await
		.map_err(GroupError::from)?;
		push_for_group(&state, group.id);

		send_to_owner(&state, player.minecraft_uuid, || {
			ClientBoundPacket::GroupMessageReceived {
				group_id: group.id,
				message_id: message.id,
				sender: sender.minecraft_uuid,
				content: opening_message.to_owned(),
				sent_at: message.sent_at,
				session_invite_id: None,
				session_invite_status: None,
				sent_by_staff: false,
			}
		})
		.await;
	}

	let cooldown_until = match special_chat_cooldown_target(&state, &group, player.id)
		.await
		.map_err(GroupError::from)?
	{
		Some(cooldown_target_id) => special_chat_cooldown_until(&state, player.id, cooldown_target_id)
			.await
			.map_err(GroupError::from)?,
		None => None,
	};

	Ok(Json(SpecialChatStatus { group_id: Some(group.id), cooldown_until, is_special_chat_target }))
}
