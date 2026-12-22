use std::collections::{BTreeSet, HashSet};

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	blocks, group_members, groups, linked_account, player_profiles,
	prelude::*,
	relationships,
	sea_orm_active_enums::{GroupKind, LinkProvider, PlayerStatus, ProfileVisibility},
	subscription, user, user_role,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::Set, ColumnTrait, Condition, EntityTrait, JoinType, PaginatorTrait,
	QueryFilter, QueryOrder, QuerySelect, QueryTrait, RelationDef,
	sea_query::OnConflict,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	state::{
		Activity, CustomStatus, PresenceView, effective_status, visible_custom_status,
	},
	v0::{
		account::AuthenticatedPlayer,
		social::{
			SocialApiError, accepts_requests_from, activity, custom_status, friend_ids,
			group_adds_refused,
		},
		websocket::{send_to_owner_connections, structs::ClientBoundPacket},
	},
};

const MUTUAL_FRIENDS_SHOWN: usize = 5;

#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	Eq,
	PartialOrd,
	Ord,
	Hash,
	Serialize,
	Deserialize,
	JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Pronoun {
	He,
	She,
	They,
	It,
	Any,
	Ask,
}

impl Pronoun {
	const ALL: [Self; 6] = [
		Self::He,
		Self::She,
		Self::They,
		Self::It,
		Self::Any,
		Self::Ask,
	];

	fn key(self) -> &'static str {
		match self {
			Self::He => "he",
			Self::She => "she",
			Self::They => "they",
			Self::It => "it",
			Self::Any => "any",
			Self::Ask => "ask",
		}
	}

	fn from_key(key: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|pronoun| pronoun.key() == key)
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProfileSettings {
	pronouns: Vec<Pronoun>,
	show_discord: bool,
	visibility: ProfileVisibility,
	friend_list_visibility: ProfileVisibility,
	show_in_mutual_friends: bool,
	show_recent_activity: bool,
}

impl ProfileSettings {
	fn of(row: Option<player_profiles::Model>) -> Self {
		match row {
			Some(row) => Self {
				pronouns: row
					.pronouns
					.iter()
					.filter_map(|key| Pronoun::from_key(key))
					.collect(),
				show_discord: row.show_discord,
				visibility: row.visibility,
				friend_list_visibility: row.friend_list_visibility,
				show_in_mutual_friends: row.show_in_mutual_friends,
				show_recent_activity: row.show_recent_activity,
			},
			None => Self {
				pronouns: Vec::new(),
				show_discord: false,
				visibility: ProfileVisibility::Everyone,
				friend_list_visibility: ProfileVisibility::Friends,
				show_in_mutual_friends: true,
				show_recent_activity: true,
			},
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ProfileUpdate {
	pronouns: Option<Vec<Pronoun>>,
	show_discord: Option<bool>,
	visibility: Option<ProfileVisibility>,
	friend_list_visibility: Option<ProfileVisibility>,
	show_in_mutual_friends: Option<bool>,
	show_recent_activity: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct MutualFriends {
	count: u64,
	heads: Vec<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SharedGroup {
	id: i32,
	name: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Profile {
	player: Uuid,
	name: Option<String>,
	member_since: DateTime<FixedOffset>,
	plus: bool,
	staff: bool,
	pronouns: Vec<Pronoun>,
	discord: Option<String>,
	status: PlayerStatus,
	custom_status: Option<CustomStatus>,
	activity: Option<Activity>,
	last_seen_at: Option<DateTime<FixedOffset>>,
	friends_since: Option<DateTime<FixedOffset>>,
	friend_count: Option<u64>,
	mutual_friends: Option<MutualFriends>,
	shared_groups: Vec<SharedGroup>,
	accepts_friend_requests: bool,
	accepts_group_adds: bool,
	settings: Option<ProfileSettings>,
}

fn view_doc(op: TransformOperation) -> TransformOperation {
	op.id("getPlayerProfile")
		.summary("Get a player's profile")
		.description(
			"Only the fields the caller may see. A profile hidden from the caller, a \
			 blocked player either way, a banned account, an unknown player and one who has \
			 never logged in all return the same 404. `settings` is only filled on your own profile. \
			 `accepts_friend_requests` is false when the player's friend request setting \
			 rules the caller out, and on your own profile or a friend's. \
			 `accepts_group_adds` is false when the player's group chat setting rules the \
			 caller out, and on your own profile.",
		)
		.tag("profiles")
}

fn own_doc(op: TransformOperation) -> TransformOperation {
	op.id("getOwnProfileSettings")
		.summary("Get your profile settings")
		.description("Your stored profile settings, the same object `PUT` returns.")
		.tag("profiles")
}

fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("putPlayerProfile")
		.summary("Change your profile")
		.description(
			"Fields left out keep their value. `pronouns` takes keys from `he`, `she`, \
			 `they`, `it`, `any` and `ask`. Limited to 10 saves an hour; the 429 carries \
			 `retry_after` in seconds. Pushes `ProfileSettingsChanged` with the same \
			 object to the account's connections.",
		)
		.tag("profiles")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/players/{player}/profile",
			get_with(self::view, self::view_doc),
		)
		.api_route(
			"/account/profile",
			get_with(self::own, self::own_doc).put_with(self::update, self::update_doc),
		)
}

fn allows(visibility: ProfileVisibility, is_self: bool, is_friend: bool) -> bool {
	is_self
		|| match visibility {
			ProfileVisibility::Everyone => true,
			ProfileVisibility::Friends => is_friend,
			ProfileVisibility::Nobody => false,
		}
}

#[tracing::instrument(level = "debug", skip(state))]
async fn view(
	State(state): State<ApiState>,
	AuthenticatedPlayer(viewer): AuthenticatedPlayer,
	Path(player): Path<Uuid>,
) -> Result<Json<Profile>, SocialApiError> {
	if let Some(wait) = state.profile_view_limit.check(viewer.id).await {
		return Err(SocialApiError::RateLimited {
			message: "You're opening profiles too quickly. Try again in a moment."
				.to_owned(),
			retry_after: wait,
		});
	}

	let db = &state.database;
	let (target, profile) = User::find()
		.select_also(PlayerProfiles)
		.join(JoinType::LeftJoin, profile_of_user())
		.filter(user::Column::MinecraftUuid.eq(player))
		.one(db)
		.await?
		.filter(|(target, _)| !target.blacklisted)
		.ok_or(SocialApiError::NotFound)?;
	let is_self = target.id == viewer.id;

	if !is_self {
		let blocked = Blocks::find()
			.filter(
				Condition::any()
					.add(
						blocks::Column::BlockerId
							.eq(viewer.id)
							.and(blocks::Column::BlockedId.eq(target.id)),
					)
					.add(
						blocks::Column::BlockerId
							.eq(target.id)
							.and(blocks::Column::BlockedId.eq(viewer.id)),
					),
			)
			.count(db)
			.await?;
		if blocked > 0 {
			return Err(SocialApiError::NotFound);
		}
	}

	let friendship = if is_self {
		None
	} else {
		Relationships::find()
			.filter(relationships::Column::UserAId.eq(viewer.id.min(target.id)))
			.filter(relationships::Column::UserBId.eq(viewer.id.max(target.id)))
			.one(db)
			.await?
	};
	let is_friend = friendship.is_some();

	// Everyone met in a lobby is stored, but not everyone has a profile.
	if target.first_login_at.is_none() && !is_self && !is_friend {
		return Err(SocialApiError::NotFound);
	}

	let settings = ProfileSettings::of(profile);
	if !allows(settings.visibility, is_self, is_friend) {
		return Err(SocialApiError::NotFound);
	}

	let discord = if settings.show_discord {
		LinkedAccount::find_by_id((target.id, LinkProvider::Discord))
			.one(db)
			.await?
			.and_then(|link: linked_account::Model| link.username)
	} else {
		None
	};

	let plus = Subscription::find()
		.filter(subscription::Column::PlayerId.eq(target.id))
		.filter(subscription::Column::CurrentPeriodEnd.gt(Utc::now()))
		.count(db)
		.await?
		> 0;
	let staff = UserRole::find()
		.filter(user_role::Column::UserId.eq(target.id))
		.count(db)
		.await?
		> 0;

	let (friend_count, mutual_friends) =
		if allows(settings.friend_list_visibility, is_self, is_friend) {
			let target_friends = friend_ids(db, target.id).await?;
			let mutual = if is_self {
				None
			} else {
				Some(mutual_friends(&state, viewer.id, &target_friends).await?)
			};
			(Some(target_friends.len() as u64), mutual)
		} else {
			(None, None)
		};

	let shared_groups = if is_self {
		Vec::new()
	} else {
		shared_groups(&state, viewer.id, target.id).await?
	};

	let accepts_friend_requests = !is_self
		&& !is_friend
		&& accepts_requests_from(&state, viewer.id, target.id).await?;
	let accepts_group_adds =
		!is_self && group_adds_refused(&state, viewer.id, target.id).await?.is_none();

	let connected = state
		.realtime
		.connections_by_owner
		.read()
		.await
		.contains_key(&target.minecraft_uuid);
	let status = effective_status(connected, target.status_override);
	let custom_status = if is_self || is_friend {
		let stored = custom_status::load(db, target.id).await?;
		if is_self {
			stored
		} else {
			visible_custom_status(status, stored.as_ref())
		}
	} else {
		None
	};
	let activity = if is_self || is_friend {
		PresenceView::of(
			connected,
			state
				.realtime
				.player_runtime
				.read()
				.await
				.get(&target.minecraft_uuid)
				.map(Box::as_ref),
		)
		.activity
		.map(|activity| Activity {
			joinable: activity.joinable && !is_self,
			..activity
		})
	} else {
		None
	};

	let last_seen_at = if (is_self || is_friend) && status == PlayerStatus::Offline {
		activity::last_seen_of(db, vec![target.id])
			.await?
			.remove(&target.id)
	} else {
		None
	};

	Ok(Json(Profile {
		player: target.minecraft_uuid,
		name: target.username,
		member_since: target.first_login_at.unwrap_or(target.created_at),
		plus,
		staff,
		pronouns: settings.pronouns.clone(),
		discord,
		status,
		custom_status,
		activity,
		last_seen_at,
		friends_since: friendship.map(|row| row.created_at),
		friend_count,
		mutual_friends,
		shared_groups,
		accepts_friend_requests,
		accepts_group_adds,
		settings: is_self.then_some(settings),
	}))
}

fn profile_of_user() -> RelationDef {
	User::belongs_to(PlayerProfiles)
		.from(user::Column::Id)
		.to(player_profiles::Column::UserId)
		.into()
}

async fn mutual_friends(
	state: &ApiState,
	viewer_id: i32,
	target_friends: &HashSet<i32>,
) -> Result<MutualFriends, SocialApiError> {
	let viewer_friends = friend_ids(&state.database, viewer_id).await?;
	let common = viewer_friends
		.intersection(target_friends)
		.copied()
		.collect::<Vec<_>>();
	if common.is_empty() {
		return Ok(MutualFriends {
			count: 0,
			heads: Vec::new(),
		});
	}

	let shown = User::find()
		.join(JoinType::LeftJoin, profile_of_user())
		.filter(user::Column::Id.is_in(common))
		.filter(
			player_profiles::Column::ShowInMutualFriends
				.is_null()
				.or(player_profiles::Column::ShowInMutualFriends.eq(true)),
		)
		.order_by_asc(user::Column::Id)
		.select_only()
		.column(user::Column::MinecraftUuid)
		.column(user::Column::Blacklisted)
		.into_tuple::<(Uuid, bool)>()
		.all(&state.database)
		.await?;

	let heads = shown
		.iter()
		.take(MUTUAL_FRIENDS_SHOWN)
		.filter(|(_, blacklisted)| !blacklisted)
		.map(|(player, _)| *player)
		.collect();
	Ok(MutualFriends {
		count: shown.len() as u64,
		heads,
	})
}

async fn shared_groups(
	state: &ApiState,
	viewer_id: i32,
	target_id: i32,
) -> Result<Vec<SharedGroup>, SocialApiError> {
	let groups_with = |user_id: i32| {
		GroupMembers::find()
			.filter(group_members::Column::UserId.eq(user_id))
			.select_only()
			.column(group_members::Column::GroupId)
			.into_query()
	};
	Ok(Groups::find()
		.filter(groups::Column::Id.in_subquery(groups_with(viewer_id)))
		.filter(groups::Column::Id.in_subquery(groups_with(target_id)))
		.filter(groups::Column::Kind.eq(GroupKind::Group))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|group| SharedGroup {
			id: group.id,
			name: group.name,
		})
		.collect())
}

#[tracing::instrument(level = "debug", skip(state))]
async fn own(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<ProfileSettings>, SocialApiError> {
	Ok(Json(ProfileSettings::of(
		PlayerProfiles::find_by_id(player.id)
			.one(&state.database)
			.await?,
	)))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn update(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Json(body): Json<ProfileUpdate>,
) -> Result<Json<ProfileSettings>, SocialApiError> {
	let current = ProfileSettings::of(
		PlayerProfiles::find_by_id(player.id)
			.one(&state.database)
			.await?,
	);
	let pronouns = match body.pronouns {
		Some(pronouns) => pronouns
			.into_iter()
			.collect::<BTreeSet<_>>()
			.into_iter()
			.collect(),
		None => current.pronouns,
	};
	let next = ProfileSettings {
		pronouns,
		show_discord: body.show_discord.unwrap_or(current.show_discord),
		visibility: body.visibility.unwrap_or(current.visibility),
		friend_list_visibility: body
			.friend_list_visibility
			.unwrap_or(current.friend_list_visibility),
		show_in_mutual_friends: body
			.show_in_mutual_friends
			.unwrap_or(current.show_in_mutual_friends),
		show_recent_activity: body
			.show_recent_activity
			.unwrap_or(current.show_recent_activity),
	};

	if let Some(wait) = state.profile_edit_limit.check(player.id).await {
		let minutes = wait.as_secs().div_ceil(60).max(1);
		return Err(SocialApiError::RateLimited {
			message: format!(
				"You can save your profile 10 times an hour. Try again in {minutes} minutes."
			),
			retry_after: wait,
		});
	}

	PlayerProfiles::insert(player_profiles::ActiveModel {
		user_id: Set(player.id),
		pronouns: Set(next
			.pronouns
			.iter()
			.map(|pronoun| pronoun.key().to_owned())
			.collect()),
		show_discord: Set(next.show_discord),
		visibility: Set(next.visibility),
		friend_list_visibility: Set(next.friend_list_visibility),
		show_in_mutual_friends: Set(next.show_in_mutual_friends),
		show_recent_activity: Set(next.show_recent_activity),
		updated_at: Set(Utc::now().into()),
	})
	.on_conflict(
		OnConflict::column(player_profiles::Column::UserId)
			.update_columns([
				player_profiles::Column::Pronouns,
				player_profiles::Column::ShowDiscord,
				player_profiles::Column::Visibility,
				player_profiles::Column::FriendListVisibility,
				player_profiles::Column::ShowInMutualFriends,
				player_profiles::Column::ShowRecentActivity,
				player_profiles::Column::UpdatedAt,
			])
			.to_owned(),
	)
	.exec_without_returning(&state.database)
	.await?;

	if next.show_recent_activity != current.show_recent_activity {
		activity::set_visible(&state, player.minecraft_uuid, next.show_recent_activity)
			.await;
	}

	send_to_owner_connections(&state.realtime, player.minecraft_uuid, || {
		ClientBoundPacket::ProfileSettingsChanged {
			settings: next.clone(),
		}
	})
	.await;

	Ok(Json(next))
}
