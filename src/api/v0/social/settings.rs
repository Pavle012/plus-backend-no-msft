use std::collections::HashMap;

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, put_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
};
use chrono::Utc;
use entities::{
	friend_settings,
	prelude::*,
	sea_orm_active_enums::{FriendRequestsFrom, GroupAddsFrom},
	social_settings, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter,
	sea_query::{OnConflict, extension::postgres::PgFunc},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	v0::{
		account::AuthenticatedPlayer,
		social::{
			SocialError, are_friends, encounters::forget_accrual, find_user_by_uuid,
		},
		websocket::{send_to_owner_connections, structs::ClientBoundPacket},
	},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SocialSettingsView {
	pub notify_friends_online: bool,
	pub notify_best_friends_only: bool,
	pub record_encounters: bool,
	pub friend_requests_from: FriendRequestsFrom,
	pub group_adds_from: GroupAddsFrom,
}

impl Default for SocialSettingsView {
	fn default() -> Self {
		Self {
			notify_friends_online: true,
			notify_best_friends_only: false,
			record_encounters: true,
			friend_requests_from: FriendRequestsFrom::Everyone,
			group_adds_from: GroupAddsFrom::Friends,
		}
	}
}

impl From<social_settings::Model> for SocialSettingsView {
	fn from(row: social_settings::Model) -> Self {
		Self {
			notify_friends_online: row.notify_friends_online,
			notify_best_friends_only: row.notify_best_friends_only,
			record_encounters: row.record_encounters,
			friend_requests_from: row.friend_requests_from,
			group_adds_from: row.group_adds_from,
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SocialSettingsUpdate {
	notify_friends_online: Option<bool>,
	notify_best_friends_only: Option<bool>,
	record_encounters: Option<bool>,
	friend_requests_from: Option<FriendRequestsFrom>,
	group_adds_from: Option<GroupAddsFrom>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FriendSettingsView {
	pub friend: Uuid,
	pub notify_online: bool,
	pub best_friend: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NotifyUpdate {
	notify_online: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BestFriendUpdate {
	best_friend: bool,
}

pub(crate) async fn load_social_settings(
	db: &impl ConnectionTrait,
	user_id: i32,
) -> Result<SocialSettingsView, DbErr> {
	Ok(SocialSettings::find_by_id(user_id)
		.one(db)
		.await?
		.map(SocialSettingsView::from)
		.unwrap_or_default())
}

pub(crate) async fn load_social_settings_for(
	db: &impl ConnectionTrait,
	user_ids: impl IntoIterator<Item = i32>,
) -> Result<HashMap<i32, SocialSettingsView>, DbErr> {
	let user_ids = user_ids.into_iter().collect::<Vec<_>>();
	if user_ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(SocialSettings::find()
		.filter(
			social_settings::Column::UserId
				.into_expr()
				.eq(PgFunc::any(user_ids)),
		)
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.user_id, row.into()))
		.collect())
}

pub(crate) async fn load_friend_settings(
	db: &impl ConnectionTrait,
	user_id: i32,
	friend_ids: impl IntoIterator<Item = i32>,
) -> Result<HashMap<i32, (bool, bool)>, DbErr> {
	let friend_ids = friend_ids.into_iter().collect::<Vec<_>>();
	if friend_ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(FriendSettings::find()
		.filter(friend_settings::Column::UserId.eq(user_id))
		.filter(friend_settings::Column::FriendId.is_in(friend_ids))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.friend_id, (row.notify_online, row.best_friend)))
		.collect())
}

fn account_view_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSocialSettings")
		.summary("Get your social settings")
		.description(
			"Online notification switches, whether encounters are recorded, who may send \
			 friend requests and who may add the player to group chats. Defaults apply \
			 until the player changes one.",
		)
		.tag("account")
}

fn account_update_doc(op: TransformOperation) -> TransformOperation {
	op.id("putSocialSettings")
		.summary("Change your social settings")
		.description(
			"Fields left out keep their value. Returns every value and pushes \
			 `SocialSettingsChanged` with the same object to the account's connections.",
		)
		.tag("account")
}

fn notify_doc(op: TransformOperation) -> TransformOperation {
	op.id("putFriendNotify")
		.summary("Turn online notifications for one friend on or off")
		.description(
			"Changes only the caller's setting. Pushes `FriendSettingsChanged` to the \
			 account's connections.",
		)
		.tag("social")
}

fn best_friend_doc(op: TransformOperation) -> TransformOperation {
	op.id("putBestFriend")
		.summary("Mark or unmark a friend as a best friend")
		.description(
			"Changes only the caller's setting. Pushes `FriendSettingsChanged` to the \
			 account's connections.",
		)
		.tag("social")
}

pub(crate) fn account_router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/account/social-settings",
		get_with(self::view_account, self::account_view_doc)
			.put_with(self::update_account, self::account_update_doc),
	)
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/friends/{player}/notify",
			put_with(self::put_notify, self::notify_doc),
		)
		.api_route(
			"/friends/{player}/best-friend",
			put_with(self::put_best_friend, self::best_friend_doc),
		)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn view_account(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<SocialSettingsView>, SocialError> {
	Ok(Json(
		load_social_settings(&state.database, player.id).await?,
	))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn update_account(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Json(body): Json<SocialSettingsUpdate>,
) -> Result<Json<SocialSettingsView>, SocialError> {
	if let Some(wait) = state.social_settings_limit.check(player.id).await {
		return Err(SocialError::RateLimited(wait));
	}

	let current = load_social_settings(&state.database, player.id).await?;
	let next = SocialSettingsView {
		notify_friends_online: body
			.notify_friends_online
			.unwrap_or(current.notify_friends_online),
		notify_best_friends_only: body
			.notify_best_friends_only
			.unwrap_or(current.notify_best_friends_only),
		record_encounters: body.record_encounters.unwrap_or(current.record_encounters),
		friend_requests_from: body
			.friend_requests_from
			.unwrap_or(current.friend_requests_from),
		group_adds_from: body.group_adds_from.unwrap_or(current.group_adds_from),
	};

	SocialSettings::insert(social_settings::ActiveModel {
		user_id: Set(player.id),
		notify_friends_online: Set(next.notify_friends_online),
		notify_best_friends_only: Set(next.notify_best_friends_only),
		record_encounters: Set(next.record_encounters),
		friend_requests_from: Set(next.friend_requests_from),
		group_adds_from: Set(next.group_adds_from),
		updated_at: Set(Utc::now().into()),
	})
	.on_conflict(
		OnConflict::column(social_settings::Column::UserId)
			.update_columns([
				social_settings::Column::NotifyFriendsOnline,
				social_settings::Column::NotifyBestFriendsOnly,
				social_settings::Column::RecordEncounters,
				social_settings::Column::FriendRequestsFrom,
				social_settings::Column::GroupAddsFrom,
				social_settings::Column::UpdatedAt,
			])
			.to_owned(),
	)
	.exec_without_returning(&state.database)
	.await?;

	if next.record_encounters != current.record_encounters {
		forget_accrual(&state, player.minecraft_uuid);
	}

	send_to_owner_connections(&state.realtime, player.minecraft_uuid, || {
		ClientBoundPacket::SocialSettingsChanged { settings: next }
	})
	.await;

	Ok(Json(next))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn put_notify(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Path(friend): Path<Uuid>,
	Json(body): Json<NotifyUpdate>,
) -> Result<Json<FriendSettingsView>, SocialError> {
	change_friend_setting(
		&state,
		&player,
		friend,
		FriendChange::Notify(body.notify_online),
	)
	.await
	.map(Json)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn put_best_friend(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Path(friend): Path<Uuid>,
	Json(body): Json<BestFriendUpdate>,
) -> Result<Json<FriendSettingsView>, SocialError> {
	change_friend_setting(
		&state,
		&player,
		friend,
		FriendChange::BestFriend(body.best_friend),
	)
	.await
	.map(Json)
}

#[derive(Debug, Clone, Copy)]
enum FriendChange {
	Notify(bool),
	BestFriend(bool),
}

async fn change_friend_setting(
	state: &ApiState,
	player: &user::Model,
	friend: Uuid,
	change: FriendChange,
) -> Result<FriendSettingsView, SocialError> {
	if let Some(wait) = state.social_settings_limit.check(player.id).await {
		return Err(SocialError::RateLimited(wait));
	}
	let friend = find_user_by_uuid(state, friend).await?;
	if !are_friends(state, player.id, friend.id).await? {
		return Err(SocialError::NotFriends);
	}

	let column = match change {
		FriendChange::Notify(_) => friend_settings::Column::NotifyOnline,
		FriendChange::BestFriend(_) => friend_settings::Column::BestFriend,
	};
	let mut row = friend_settings::ActiveModel {
		user_id: Set(player.id),
		friend_id: Set(friend.id),
		updated_at: Set(Utc::now().into()),
		..Default::default()
	};
	match change {
		FriendChange::Notify(value) => row.notify_online = Set(value),
		FriendChange::BestFriend(value) => row.best_friend = Set(value),
	}
	let saved = FriendSettings::insert(row)
		.on_conflict(
			OnConflict::columns([
				friend_settings::Column::UserId,
				friend_settings::Column::FriendId,
			])
			.update_columns([column, friend_settings::Column::UpdatedAt])
			.to_owned(),
		)
		.exec_with_returning(&state.database)
		.await?;

	let view = FriendSettingsView {
		friend: friend.minecraft_uuid,
		notify_online: saved.notify_online,
		best_friend: saved.best_friend,
	};
	send_to_owner_connections(&state.realtime, player.minecraft_uuid, || {
		ClientBoundPacket::FriendSettingsChanged {
			friend: view.friend,
			notify_online: view.notify_online,
			best_friend: view.best_friend,
		}
	})
	.await;
	Ok(view)
}
