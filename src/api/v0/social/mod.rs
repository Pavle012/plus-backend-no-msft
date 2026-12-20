pub(crate) mod activity;
mod block;
pub(crate) mod custom_status;
pub(crate) mod encounters;
mod friends;
pub(crate) mod presence;
mod referral;
mod relationship;
mod requests;
pub(crate) mod settings;

pub(crate) use referral::invite_count;
pub(crate) use settings::SocialSettingsView;

use std::{
	collections::{HashMap, HashSet},
	time::Duration,
};

use aide::{OperationIo, axum::ApiRouter};
use axum::{
	Json,
	http::{HeaderValue, StatusCode, header},
	response::{IntoResponse, Response},
};
use entities::{
	blocks,
	prelude::*,
	relationships,
	sea_orm_active_enums::{FriendRequestsFrom, GroupAddsFrom},
	user,
};
use sea_orm::{
	ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait,
	QueryFilter, QuerySelect, Statement,
	sea_query::{Query, UnionType, extension::postgres::PgFunc},
};
use uuid::Uuid;

use crate::api::{ApiState, error_response};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum SocialError {
	#[error("The requested player does not exist")]
	PlayerMissing,
	#[error("You cannot perform this action on yourself")]
	SelfTarget,
	#[error("You are not friends with that player")]
	NotFriends,
	#[error("You are already friends with that player")]
	AlreadyFriends,
	#[error("Couldn't send a friend request.")]
	Blocked,
	#[error("A pending friend request already exists between you and that player")]
	RequestAlreadyPending,
	#[error("No such friend request")]
	RequestMissing,
	#[error("You do not have permission to act on that request")]
	RequestForbidden,
	#[error("You are sending friend requests too quickly")]
	RateLimited(Duration),
	#[error("No player has that referral code")]
	ReferralCodeUnknown,
	#[error("You have already used a referral code")]
	AlreadyReferred,
	#[error("Referral codes can only be used shortly after first logging in")]
	ReferralWindowClosed,
	#[error("You have {0} friends, which is the limit")]
	FriendLimit(u64),
	#[error("That player has {0} friends and can't add more right now")]
	FriendLimitOther(u64),
	#[error("That player isn't accepting friend requests")]
	FriendRequestsClosed,
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr),
}

impl SocialError {
	fn status(&self) -> StatusCode {
		match self {
			Self::PlayerMissing | Self::RequestMissing | Self::ReferralCodeUnknown => StatusCode::NOT_FOUND,
			Self::SelfTarget
			| Self::NotFriends
			| Self::AlreadyFriends
			| Self::Blocked
			| Self::RequestAlreadyPending
			| Self::AlreadyReferred => StatusCode::CONFLICT,
			Self::FriendLimit(_) | Self::FriendLimitOther(_) => StatusCode::CONFLICT,
			Self::RequestForbidden
			| Self::ReferralWindowClosed
			| Self::FriendRequestsClosed => StatusCode::FORBIDDEN,
			Self::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
			Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
		}
	}

	fn code(&self) -> Option<&'static str> {
		match self {
			Self::FriendLimit(_) => Some("friend_limit"),
			Self::FriendLimitOther(_) => Some("friend_limit_other"),
			Self::FriendRequestsClosed => Some("friend_requests_closed"),
			_ => None,
		}
	}
}

impl IntoResponse for SocialError {
	fn into_response(self) -> Response {
		if let Some(code) = self.code() {
			let mut body =
				serde_json::json!({ "error": code, "message": self.to_string() });
			if let Self::FriendLimit(max) | Self::FriendLimitOther(max) = self {
				body["max"] = max.into();
			}
			return (self.status(), Json(body)).into_response();
		}
		let retry_after = match self {
			Self::RateLimited(wait) => {
				HeaderValue::from_str(&wait.as_secs().max(1).to_string()).ok()
			}
			_ => None,
		};
		let mut response = error_response(self.status(), self);
		if let Some(retry_after) = retry_after {
			response
				.headers_mut()
				.insert(header::RETRY_AFTER, retry_after);
		}
		response
	}
}

#[derive(thiserror::Error, Debug, OperationIo)]
pub(crate) enum SocialApiError {
	#[error("{0}")]
	Invalid(String),
	#[error("Not found")]
	NotFound,
	#[error("{message}")]
	Gone { code: &'static str, message: String },
	#[error("{message}")]
	RateLimited {
		message: String,
		retry_after: Duration,
	},
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr),
}

impl SocialApiError {
	pub(crate) fn invalid(message: impl Into<String>) -> Self {
		Self::Invalid(message.into())
	}

	fn status(&self) -> StatusCode {
		match self {
			Self::Invalid(_) => StatusCode::BAD_REQUEST,
			Self::NotFound => StatusCode::NOT_FOUND,
			Self::Gone { .. } => StatusCode::GONE,
			Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
			Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
		}
	}

	fn code(&self) -> &'static str {
		match self {
			Self::Invalid(_) => "invalid_request",
			Self::NotFound => "not_found",
			Self::Gone { code, .. } => code,
			Self::RateLimited { .. } => "rate_limited",
			Self::Database(_) => "internal",
		}
	}
}

impl IntoResponse for SocialApiError {
	fn into_response(self) -> Response {
		let status = self.status();
		let message = if status.is_server_error() {
			tracing::error!(%status, error = %self, "social request failed");
			crate::api::INTERNAL_MESSAGE.to_owned()
		} else {
			self.to_string()
		};
		let mut body = serde_json::json!({ "error": self.code(), "message": message });
		let retry_after = match &self {
			Self::RateLimited { retry_after, .. } => Some(retry_after.as_secs().max(1)),
			_ => None,
		};
		if let Some(seconds) = retry_after {
			body["retry_after"] = seconds.into();
		}
		let mut response = (status, Json(body)).into_response();
		if let Some(seconds) = retry_after
			&& let Ok(value) = HeaderValue::from_str(&seconds.to_string())
		{
			response.headers_mut().insert(header::RETRY_AFTER, value);
		}
		response
	}
}

pub(super) fn canonical_pair(a: i32, b: i32) -> (i32, i32) {
	if a <= b { (a, b) } else { (b, a) }
}

pub(super) async fn find_user_by_uuid(
	state: &ApiState,
	uuid: Uuid,
) -> Result<user::Model, SocialError> {
	User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(&state.database)
		.await?
		.ok_or(SocialError::PlayerMissing)
}

pub(crate) async fn are_friends(state: &ApiState, a: i32, b: i32) -> Result<bool, DbErr> {
	let (low, high) = canonical_pair(a, b);
	Ok(Relationships::find()
		.filter(relationships::Column::UserAId.eq(low))
		.filter(relationships::Column::UserBId.eq(high))
		.one(&state.database)
		.await?
		.is_some())
}

async fn user_ids(
	db: &impl ConnectionTrait,
	players: impl IntoIterator<Item = Uuid>,
) -> Result<HashMap<i32, Uuid>, DbErr> {
	let players = players.into_iter().collect::<HashSet<_>>();
	if players.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(User::find()
		.select_only()
		.column(user::Column::Id)
		.column(user::Column::MinecraftUuid)
		.filter(
			user::Column::MinecraftUuid
				.into_expr()
				.eq(PgFunc::any(players.into_iter().collect::<Vec<_>>())),
		)
		.into_tuple::<(i32, Uuid)>()
		.all(db)
		.await?
		.into_iter()
		.collect())
}

pub(crate) async fn friend_pairs_among(
	db: &impl ConnectionTrait,
	focus: &[Uuid],
	others: &[Uuid],
) -> Result<Vec<(Uuid, Uuid)>, DbErr> {
	let focus_set = focus.iter().copied().collect::<HashSet<_>>();
	let ids = user_ids(db, focus.iter().chain(others).copied()).await?;
	let focus_ids = ids
		.iter()
		.filter(|(_, uuid)| focus_set.contains(uuid))
		.map(|(id, _)| *id)
		.collect::<Vec<_>>();
	if focus_ids.is_empty() || ids.len() < 2 {
		return Ok(Vec::new());
	}
	let all_ids = ids.keys().copied().collect::<Vec<_>>();
	let a_in = |ids: &[i32]| {
		relationships::Column::UserAId.into_expr().eq(PgFunc::any(ids.to_vec()))
	};
	let b_in = |ids: &[i32]| {
		relationships::Column::UserBId.into_expr().eq(PgFunc::any(ids.to_vec()))
	};
	Ok(Relationships::find()
		.select_only()
		.columns([relationships::Column::UserAId, relationships::Column::UserBId])
		.filter(
			Condition::any()
				.add(a_in(&focus_ids).and(b_in(&all_ids)))
				.add(b_in(&focus_ids).and(a_in(&all_ids))),
		)
		.into_tuple::<(i32, i32)>()
		.all(db)
		.await?
		.into_iter()
		.filter_map(|(a, b)| Some((*ids.get(&a)?, *ids.get(&b)?)))
		.collect())
}

pub(crate) async fn friends_of(
	db: &impl ConnectionTrait,
	player: Uuid,
) -> Result<HashSet<Uuid>, DbErr> {
	let Some(player_id) = user_ids(db, [player]).await?.into_keys().next() else {
		return Ok(HashSet::new());
	};
	let others = |theirs, mine: relationships::Column| {
		Query::select()
			.column(theirs)
			.from(Relationships)
			.and_where(mine.eq(player_id))
			.to_owned()
	};
	Ok(User::find()
		.select_only()
		.column(user::Column::MinecraftUuid)
		.filter(
			user::Column::Id.in_subquery(
				others(relationships::Column::UserBId, relationships::Column::UserAId)
					.union(
						UnionType::All,
						others(
							relationships::Column::UserAId,
							relationships::Column::UserBId,
						),
					)
					.to_owned(),
			),
		)
		.into_tuple::<Uuid>()
		.all(db)
		.await?
		.into_iter()
		.collect())
}

fn involving(user_id: i32) -> Condition {
	Condition::any()
		.add(relationships::Column::UserAId.eq(user_id))
		.add(relationships::Column::UserBId.eq(user_id))
}

pub(crate) async fn friend_count(
	db: &impl ConnectionTrait,
	user_id: i32,
) -> Result<u64, DbErr> {
	Relationships::find()
		.filter(involving(user_id))
		.count(db)
		.await
}

pub(crate) async fn friend_ids(
	db: &impl ConnectionTrait,
	user_id: i32,
) -> Result<HashSet<i32>, DbErr> {
	Ok(Relationships::find()
		.filter(involving(user_id))
		.all(db)
		.await?
		.into_iter()
		.map(|row| {
			if row.user_a_id == user_id {
				row.user_b_id
			} else {
				row.user_a_id
			}
		})
		.collect())
}

pub(super) async fn check_friend_caps(
	state: &ApiState,
	db: &impl ConnectionTrait,
	own_id: i32,
	other_id: i32,
) -> Result<(), SocialError> {
	let max = state.settings.get().social.max_friends;
	if friend_count(db, own_id).await? >= max {
		return Err(SocialError::FriendLimit(max));
	}
	if friend_count(db, other_id).await? >= max {
		return Err(SocialError::FriendLimitOther(max));
	}
	Ok(())
}

pub(super) async fn lock_friend_lists(
	db: &impl ConnectionTrait,
	a: i32,
	b: i32,
) -> Result<(), DbErr> {
	let (low, high) = canonical_pair(a, b);
	for id in [low, high] {
		db.execute(Statement::from_sql_and_values(
			db.get_database_backend(),
			"SELECT pg_advisory_xact_lock(hashtext('friend_list'), $1)",
			[id.into()],
		))
		.await?;
	}
	Ok(())
}

pub(crate) async fn accepts_requests_from(
	state: &ApiState,
	sender_id: i32,
	target_id: i32,
) -> Result<bool, DbErr> {
	let settings = settings::load_social_settings(&state.database, target_id).await?;
	Ok(match settings.friend_requests_from {
		FriendRequestsFrom::Everyone => true,
		FriendRequestsFrom::Nobody => false,
		FriendRequestsFrom::FriendsOfFriends => {
			let senders = friend_ids(&state.database, sender_id).await?;
			!senders.is_empty()
				&& !friend_ids(&state.database, target_id)
					.await?
					.is_disjoint(&senders)
		}
	})
}

pub(crate) async fn group_adds_refused(
	state: &ApiState,
	adder_id: i32,
	target_id: i32,
) -> Result<Option<GroupAddsFrom>, DbErr> {
	let setting = settings::load_social_settings(&state.database, target_id)
		.await?
		.group_adds_from;
	let allowed = match setting {
		GroupAddsFrom::Nobody => false,
		GroupAddsFrom::Friends => are_friends(state, adder_id, target_id).await?,
		GroupAddsFrom::FriendsOfFriends => {
			let adders = friend_ids(&state.database, adder_id).await?;
			adders.contains(&target_id)
				|| (!adders.is_empty()
					&& !friend_ids(&state.database, target_id)
						.await?
						.is_disjoint(&adders))
		}
	};
	Ok((!allowed).then_some(setting))
}

pub(crate) async fn is_blocked_either_way(
	state: &ApiState,
	a: i32,
	b: i32,
) -> Result<bool, DbErr> {
	Ok(Blocks::find()
		.filter(
			blocks::Column::BlockerId
				.eq(a)
				.and(blocks::Column::BlockedId.eq(b))
				.or(blocks::Column::BlockerId
					.eq(b)
					.and(blocks::Column::BlockedId.eq(a))),
		)
		.one(&state.database)
		.await?
		.is_some())
}

/// The paged lists, served under `/v1/social`.
pub(crate) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.merge(friends::v1_router())
		.merge(requests::v1_router())
		.merge(block::v1_router())
		.merge(relationship::v1_router())
		.merge(referral::v1_router())
		.merge(settings::v1_router())
		.merge(encounters::v1_router())
}

pub(super) async fn setup_router() -> ApiRouter<ApiState> {
	ApiRouter::new().nest(
		"/social",
		ApiRouter::new()
			.merge(friends::router())
			.merge(requests::router())
			.merge(block::router()),
	)
}
