mod create;
mod members;
pub(crate) mod messages;
mod mute;
pub(crate) mod unread;

pub(crate) use create::get_or_create_dm_group;

use std::{collections::HashMap, time::Duration};

use aide::{OperationInput, OperationIo, axum::ApiRouter};
use axum::{
	extract::FromRequestParts,
	http::{StatusCode, request::Parts},
	response::{IntoResponse, Response},
};
use entities::{
	dm_delegates, group_members, groups,
	prelude::*,
	role,
	sea_orm_active_enums::{GroupAddsFrom, GroupKind, ImpersonationMode},
	user, user_role,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect,
	sea_query::extension::postgres::PgFunc,
};
use serde::Serialize;
use uuid::Uuid;

use crate::api::{
	ApiState,
	impersonation::Impersonation,
	permissions::{self, perm},
	text_filter,
	v0::{
		account::{AuthenticatedPlayer, TokenAccess},
		websocket::{send_to_owner, structs::ClientBoundPacket},
	},
};

pub(crate) const ACT_AS_HEADER: &str = "x-polyplus-act-as";

/// A Special Chat group: a plain group nobody owns or named.
pub(crate) fn is_special(group: &groups::Model) -> bool {
	group.kind == GroupKind::Group && group.owner_id.is_none() && group.name.is_none()
}

#[derive(Debug)]
pub(super) struct ChatPlayer {
	pub player: user::Model,
	pub actual_id: i32,
	pub impersonation: Option<Uuid>,
}

impl OperationInput for ChatPlayer {
	fn operation_input(
		ctx: &mut aide::generate::GenContext,
		operation: &mut aide::openapi::Operation,
	) {
		AuthenticatedPlayer::operation_input(ctx, operation);
	}
}

impl FromRequestParts<ApiState> for ChatPlayer {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState,
	) -> Result<Self, Self::Rejection> {
		let caller = AuthenticatedPlayer::from_request_parts(parts, state)
			.await?
			.0;
		let actual_id = caller.id;
		let Some(header) = parts.headers.get(ACT_AS_HEADER) else {
			let staff = parts
				.extensions
				.get::<Impersonation>()
				.filter(|impersonation| impersonation.mode == ImpersonationMode::Full);
			return Ok(Self {
				player: caller,
				actual_id: staff.map_or(actual_id, |impersonation| impersonation.staff_id),
				impersonation: staff.map(|impersonation| impersonation.id),
			});
		};

		let uuid = header
			.to_str()
			.ok()
			.and_then(|value| Uuid::parse_str(value).ok())
			.ok_or_else(not_a_delegate)?;
		let access = TokenAccess::from_request_parts(parts, state).await?;
		let owner = delegated_owner(state, access, actual_id, uuid).await?;

		Ok(Self {
			player: owner,
			actual_id,
			impersonation: None,
		})
	}
}

fn not_a_delegate() -> Response {
	(StatusCode::FORBIDDEN, "Not a delegate of that player").into_response()
}

/// Whether `user_id` may act as their delegators: only from a dashboard
/// session, and only with a role holding `ACT_AS_DELEGATE`.
pub(crate) async fn may_act_as_delegate(
	state: &ApiState,
	access: TokenAccess,
	user_id: i32,
) -> Result<bool, sea_orm::DbErr> {
	Ok(access == TokenAccess::Dashboard && holds_delegate_permission(state, user_id).await?)
}

async fn holds_delegate_permission(state: &ApiState, user_id: i32) -> Result<bool, sea_orm::DbErr> {
	let roles = permissions::roles_of(&state.database, user_id).await?;
	Ok(permissions::has(permissions::union(&roles), perm::ACT_AS_DELEGATE))
}

/// The player `uuid`, if they delegated their chats to `actual_id` and
/// `actual_id` [may act as a delegate](may_act_as_delegate).
pub(crate) async fn delegated_owner(
	state: &ApiState,
	access: TokenAccess,
	actual_id: i32,
	uuid: Uuid,
) -> Result<user::Model, Response> {
	use entities::prelude::*;

	let internal = |e: sea_orm::DbErr| GroupError::Database(e).into_response();
	if !may_act_as_delegate(state, access, actual_id).await.map_err(internal)? {
		return Err((
			StatusCode::FORBIDDEN,
			"Acting as a delegate needs a dashboard session and the ACT_AS_DELEGATE permission",
		)
			.into_response());
	}
	let owner = User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(&state.database)
		.await
		.map_err(internal)?
		.filter(|owner| !owner.blacklisted)
		.ok_or_else(not_a_delegate)?;
	DmDelegates::find_by_id((owner.id, actual_id))
		.one(&state.database)
		.await
		.map_err(internal)?
		.ok_or_else(not_a_delegate)?;
	Ok(owner)
}

#[derive(Debug)]
pub(super) struct OwnPlayer(pub user::Model);

impl OperationInput for OwnPlayer {
	fn operation_input(
		ctx: &mut aide::generate::GenContext,
		operation: &mut aide::openapi::Operation,
	) {
		AuthenticatedPlayer::operation_input(ctx, operation);
	}
}

impl FromRequestParts<ApiState> for OwnPlayer {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState,
	) -> Result<Self, Self::Rejection> {
		let player = AuthenticatedPlayer::from_request_parts(parts, state)
			.await?
			.0;
		if parts.headers.contains_key(ACT_AS_HEADER) {
			return Err((
				StatusCode::BAD_REQUEST,
				"This route doesn't support x-polyplus-act-as",
			)
				.into_response());
		}
		Ok(Self(player))
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RefusedAdd {
	pub player: Uuid,
	pub group_adds_from: GroupAddsFrom,
	pub message: String,
}

impl RefusedAdd {
	pub(super) fn new(player: &user::Model, setting: GroupAddsFrom) -> Self {
		let name = player.username.as_deref().unwrap_or("This player");
		let message = match setting {
			GroupAddsFrom::Friends => {
				format!("{name} only lets friends add them to group chats.")
			}
			GroupAddsFrom::FriendsOfFriends => format!(
				"{name} only lets friends and friends of friends add them to group chats."
			),
			GroupAddsFrom::Nobody => {
				format!("{name} doesn't let people add them to group chats.")
			}
		};
		Self {
			player: player.minecraft_uuid,
			group_adds_from: setting,
			message,
		}
	}
}

pub(super) const MAX_DM_MEMBERS: usize = 2;
pub(super) const MAX_GROUP_MEMBERS: usize = 50;
pub(super) const MAX_PARTY_GROUP_MEMBERS: usize = 8;

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum GroupError {
	#[error("The requested player does not exist")]
	PlayerMissing,
	#[error("You cannot perform this action on yourself")]
	SelfTarget,
	#[error("Couldn't do that with this player.")]
	Blocked,
	#[error("You must be friends with a player to start a direct message")]
	NotFriends,
	#[error("You're not friends with this player anymore.")]
	NoLongerFriends,
	#[error("You can't message this player anymore.")]
	AccountUnavailable,
	#[error("No such group")]
	GroupMissing,
	#[error("You are not a member of that group")]
	NotAMember,
	#[error("Only the group owner may perform this action")]
	NotOwner,
	#[error("Direct messages cannot be renamed or have members added or removed")]
	DmImmutable,
	#[error("The Special Chat group cannot be left or renamed")]
	SpecialChatImmutable,
	#[error(
		"Party chat members follow the party, leave or kick through the party instead"
	)]
	PartyManaged,
	#[error("That group is full")]
	GroupFull,
	#[error("That player is already a member of this group")]
	AlreadyMember,
	#[error("No such message")]
	MessageMissing,
	#[error("Group names must be between 1 and 64 characters")]
	InvalidName,
	#[error("That group name isn't allowed. Try another one.")]
	NameNotAllowed,
	#[error("Message content must be between 1 and {0} characters")]
	InvalidContent(usize),
	#[error("You may only edit or delete your own messages")]
	MessageForbidden,
	#[error(
		"You may only send one message to the Special Chat group every 72 \
		 hours"
	)]
	RateLimited,
	#[error("You are sending messages too quickly, please slow down")]
	TooManyMessages,
	#[error("Only the eagerly-created Special Chat group can be converted this way")]
	NotSpecialChatGroup,
	#[error("Only Special Chat accounts may convert this group")]
	NotSpecialChatAccount,
	#[error("You can only edit a message for {0} min after sending it.")]
	EditWindowClosed(u64),
	#[error("{}", .0.message)]
	GroupAddsClosed(RefusedAdd),
	#[error("They aren't in this group anymore.")]
	TargetNotMember,
	#[error("This player can't be the group owner.")]
	OwnerUnavailable,
	#[error("You're changing this too quickly. Try again in a moment.")]
	TooManyChanges,
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for GroupError {
	fn into_response(self) -> axum::response::Response {
		if let Self::EditWindowClosed(minutes) = self {
			let body = serde_json::json!({
				"error": "edit_window_closed",
				"message": self.to_string(),
				"window_minutes": minutes,
			});
			return (StatusCode::CONFLICT, axum::Json(body)).into_response();
		}
		if let Self::GroupAddsClosed(refused) = self {
			let body = serde_json::json!({
				"error": "group_adds_closed",
				"message": refused.message,
				"player": refused.player,
				"group_adds_from": refused.group_adds_from,
			});
			return (StatusCode::FORBIDDEN, axum::Json(body)).into_response();
		}
		let code = match self {
			Self::Blocked => Some("unavailable"),
			Self::NoLongerFriends => Some("not_friends"),
			Self::AccountUnavailable | Self::OwnerUnavailable => Some("account_unavailable"),
			Self::TargetNotMember => Some("not_member"),
			_ => None,
		};
		if let Some(code) = code {
			let body = serde_json::json!({ "error": code, "message": self.to_string() });
			return (StatusCode::CONFLICT, axum::Json(body)).into_response();
		}
		crate::api::error_response(
			match self {
				Self::PlayerMissing | Self::GroupMissing | Self::MessageMissing => {
					StatusCode::NOT_FOUND
				}
				Self::SelfTarget
				| Self::Blocked
				| Self::NotFriends
				| Self::NoLongerFriends
				| Self::AccountUnavailable
				| Self::TargetNotMember
				| Self::OwnerUnavailable
				| Self::DmImmutable
				| Self::SpecialChatImmutable
				| Self::PartyManaged
				| Self::GroupFull
				| Self::AlreadyMember
				| Self::NotSpecialChatGroup
				| Self::NotSpecialChatAccount
				| Self::EditWindowClosed(_) => StatusCode::CONFLICT,
				Self::InvalidContent(_) | Self::InvalidName | Self::NameNotAllowed => {
					StatusCode::BAD_REQUEST
				}
				Self::NotAMember
				| Self::NotOwner
				| Self::MessageForbidden
				| Self::GroupAddsClosed(_) => StatusCode::FORBIDDEN,
				Self::RateLimited | Self::TooManyMessages | Self::TooManyChanges => {
					StatusCode::TOO_MANY_REQUESTS
				}
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

pub(super) fn check_group_name(state: &ApiState, name: &str) -> Result<(), GroupError> {
	text_filter::check(&state.settings.get().text_filter, name)
		.map_err(|_| GroupError::NameNotAllowed)
}

pub(crate) async fn find_user_by_uuid(
	state: &ApiState,
	uuid: uuid::Uuid,
) -> Result<entities::user::Model, GroupError> {
	use entities::{prelude::*, user};

	User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(&state.database)
		.await?
		.ok_or(GroupError::PlayerMissing)
}

pub(crate) async fn announce_owner_change(
	state: &ApiState,
	group_id: i32,
	previous: Option<Uuid>,
) -> Result<(), sea_orm::DbErr> {
	use entities::prelude::*;

	let Some(owner_id) = Groups::find_by_id(group_id)
		.one(&state.database)
		.await?
		.filter(|group| group.kind == GroupKind::Group)
		.and_then(|group| group.owner_id)
	else {
		return Ok(());
	};
	let Some(owner) = User::find_by_id(owner_id).one(&state.database).await? else {
		return Ok(());
	};
	if Some(owner.minecraft_uuid) == previous {
		return Ok(());
	}
	messages::notify_members(state, group_id, None, || {
		ClientBoundPacket::GroupOwnerChanged {
			group_id,
			owner: owner.minecraft_uuid,
			previous,
		}
	})
	.await
}

pub(crate) async fn announce_member_left(
	state: &ApiState,
	group_id: i32,
	player: Uuid,
	removed_by: Option<Uuid>,
	was_owner: bool,
) -> Result<(), sea_orm::DbErr> {
	let packet = || ClientBoundPacket::GroupMemberLeft {
		group_id,
		player,
		removed_by,
	};
	if was_owner {
		announce_owner_change(state, group_id, Some(player)).await?;
	}
	messages::notify_members(state, group_id, None, packet).await?;
	send_to_owner(state, player, packet).await;
	Ok(())
}

pub(crate) async fn load_group(
	state: &ApiState,
	group_id: i32,
) -> Result<entities::groups::Model, GroupError> {
	use entities::prelude::*;

	Groups::find_by_id(group_id)
		.one(&state.database)
		.await?
		.ok_or(GroupError::GroupMissing)
}

pub(super) async fn require_membership(
	state: &ApiState,
	group_id: i32,
	user_id: i32,
) -> Result<entities::group_members::Model, GroupError> {
	use entities::{group_members, prelude::*};

	GroupMembers::find()
		.filter(group_members::Column::GroupId.eq(group_id))
		.filter(group_members::Column::UserId.eq(user_id))
		.one(&state.database)
		.await?
		.ok_or(GroupError::NotAMember)
}

pub(super) async fn load_members(
	db: &impl ConnectionTrait,
	group_id: i32,
) -> Result<Vec<user::Model>, DbErr> {
	Ok(GroupMembers::find()
		.filter(group_members::Column::GroupId.eq(group_id))
		.find_also_related(User)
		.all(db)
		.await?
		.into_iter()
		.filter_map(|(_, user)| user)
		.collect())
}

/// Delegates of `members` who aren't members themselves.
pub(super) async fn outside_delegates(
	db: &impl ConnectionTrait,
	members: &[user::Model],
) -> Result<Vec<user::Model>, DbErr> {
	let member_ids = members.iter().map(|member| member.id).collect::<Vec<_>>();
	let delegates = DmDelegates::find()
		.select_only()
		.column(dm_delegates::Column::DelegateId)
		.filter(dm_delegates::Column::OwnerId.into_expr().eq(PgFunc::any(member_ids.clone())))
		.into_tuple::<i32>()
		.all(db)
		.await?
		.into_iter()
		.filter(|id| !member_ids.contains(id))
		.collect::<Vec<_>>();
	if delegates.is_empty() {
		return Ok(Vec::new());
	}
	let mut roles: HashMap<i32, Vec<role::Model>> = HashMap::new();
	for (link, role) in UserRole::find()
		.filter(user_role::Column::UserId.into_expr().eq(PgFunc::any(delegates)))
		.find_also_related(Role)
		.all(db)
		.await?
	{
		roles.entry(link.user_id).or_default().extend(role);
	}
	// Delegates who lost the permission no longer hear their delegators' chats.
	let allowed = roles
		.into_iter()
		.filter(|(_, roles)| permissions::has(permissions::union(roles), perm::ACT_AS_DELEGATE))
		.map(|(id, _)| id)
		.collect::<Vec<_>>();
	User::find()
		.filter(user::Column::Id.into_expr().eq(PgFunc::any(allowed)))
		.all(db)
		.await
}

pub(super) async fn member_ids(
	state: &ApiState,
	group_id: i32,
) -> Result<Vec<i32>, sea_orm::DbErr> {
	use entities::{group_members, prelude::*};

	Ok(GroupMembers::find()
		.filter(group_members::Column::GroupId.eq(group_id))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|member| member.user_id)
		.collect())
}

pub(super) fn member_cap(kind: &GroupKind) -> usize {
	match kind {
		GroupKind::Dm => MAX_DM_MEMBERS,
		GroupKind::Group | GroupKind::Support => MAX_GROUP_MEMBERS,
		GroupKind::Party => MAX_PARTY_GROUP_MEMBERS,
	}
}

pub(super) async fn try_consume_special_chat_cooldown(
	state: &ApiState,
	sender_id: i32,
	target_id: i32,
) -> Result<bool, sea_orm::DbErr> {
	use sea_orm::{ConnectionTrait, Statement};

	let result = state
		.database
		.query_one(Statement::from_sql_and_values(
			state.database.get_database_backend(),
			r#"
			INSERT INTO special_chat_cooldowns (sender_id, target_id, last_sent_at)
			VALUES ($1, $2, now())
			ON CONFLICT (sender_id, target_id) DO UPDATE
				SET last_sent_at = now()
				WHERE special_chat_cooldowns.last_sent_at <= now() - make_interval(secs => $3)
			RETURNING last_sent_at
			"#,
			[
				sender_id.into(),
				target_id.into(),
				(state.settings.get().chat.special_chat_cooldown_secs as f64).into(),
			],
		))
		.await?;

	Ok(result.is_some())
}

pub(super) async fn special_chat_cooldown_target(
	state: &ApiState,
	group: &groups::Model,
	sender_id: i32,
) -> Result<Option<i32>, DbErr> {
	let members = load_members(&state.database, group.id).await?;
	Ok(cooldown_target(&state.special_chat_targets, group, &members, sender_id))
}

/// The Special Chat account `sender_id`'s messages are limited towards, if any.
fn cooldown_target(
	targets: &[Uuid],
	group: &groups::Model,
	members: &[user::Model],
	sender_id: i32,
) -> Option<i32> {
	let accounts = members
		.iter()
		.filter(|member| targets.contains(&member.minecraft_uuid))
		.map(|member| member.id);
	if !is_special(group) || accounts.clone().any(|id| id == sender_id) {
		return None;
	}
	accounts.min()
}

pub(super) async fn enforce_special_chat_cooldown(
	state: &ApiState,
	group: &groups::Model,
	members: &[user::Model],
	sender_id: i32,
) -> Result<(), GroupError> {
	let Some(cooldown_target_id) =
		cooldown_target(&state.special_chat_targets, group, members, sender_id)
	else {
		return Ok(());
	};

	if !try_consume_special_chat_cooldown(state, sender_id, cooldown_target_id).await? {
		return Err(GroupError::RateLimited);
	}

	Ok(())
}

pub(super) async fn special_chat_cooldown_until(
	state: &ApiState,
	sender_id: i32,
	target_id: i32,
) -> Result<Option<chrono::DateTime<chrono::FixedOffset>>, sea_orm::DbErr> {
	use entities::{prelude::*, special_chat_cooldowns};

	let row = SpecialChatCooldowns::find()
		.filter(special_chat_cooldowns::Column::SenderId.eq(sender_id))
		.filter(special_chat_cooldowns::Column::TargetId.eq(target_id))
		.one(&state.database)
		.await?;

	let cooldown = state.settings.get().chat.special_chat_cooldown_secs;
	Ok(row.map(|row| row.last_sent_at + Duration::from_secs(cooldown)))
}

pub(crate) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.merge(create::v1_router())
		.merge(members::v1_router())
		.merge(messages::v1_router())
		.merge(mute::v1_router())
		.merge(unread::v1_router())
}

pub(super) async fn setup_router() -> ApiRouter<ApiState> {
	ApiRouter::new().nest(
		"/groups",
		ApiRouter::new()
			.merge(create::router())
			.merge(members::router())
			.merge(messages::router()),
	)
}
