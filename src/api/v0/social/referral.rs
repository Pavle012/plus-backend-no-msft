use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{Json, extract::State};
use chrono::{DateTime, Duration, FixedOffset, Utc};
use entities::{
	friend_referral, prelude::*, relationship_requests, relationships,
	sea_orm_active_enums::RelationshipRequestStatus, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveEnum, ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
	PaginatorTrait, QueryFilter, QuerySelect, Set, SqlErr, TransactionTrait, sea_query::Expr,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		v0::{
			account::AuthenticatedPlayer,
			social::{
				SocialError, canonical_pair, check_friend_caps, is_blocked_either_way,
				lock_friend_lists, presence::forget_friends, requests::make_friends,
			},
			websocket::{send_to_owner, structs::ClientBoundPacket},
		},
	},
	store::pricing::normalise_code,
	utils::code::random_code,
};

const CODE_LENGTH: usize = 8;

#[derive(Debug, Serialize, JsonSchema)]
struct ReferralInfo {
	/// The player's own code, for others to use.
	code: String,
	/// How many players have used it, plus any staff adjustment.
	referrals: u64,
	/// Who referred the player, once they used a code.
	referred_by: Option<Uuid>,
	/// Until when the player may use someone's code. Null once they have used
	/// one, or if they never logged in to the game.
	redeemable_until: Option<DateTime<FixedOffset>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RedeemBody {
	/// Matched regardless of case.
	code: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Redeemed {
	/// The code's owner, now a friend.
	player: Uuid,
}

fn info_doc(op: TransformOperation) -> TransformOperation {
	op.id("getFriendReferral")
		.summary("Get your referral code")
		.description(
			"Gives the authenticated player's referral code, how many players \
			 used it, and whether they can still use someone else's.",
		)
		.tag("social")
}

fn redeem_doc(op: TransformOperation) -> TransformOperation {
	op.id("redeemFriendReferral")
		.summary("Use a referral code")
		.description(
			"Befriends the code's owner and counts towards their referrals. \
			 Each player can use one code, within a limited time of first \
			 logging in.",
		)
		.tag("social")
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/referral", get_with(self::info, self::info_doc))
		.api_route("/referral/redeem", post_with(self::redeem, self::redeem_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn info(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<ReferralInfo>, SocialError> {
	let referred_by = match FriendReferral::find_by_id(player.id)
		.one(&state.database)
		.await?
	{
		Some(referral) => User::find_by_id(referral.referrer_id)
			.one(&state.database)
			.await?
			.map(|referrer| referrer.minecraft_uuid),
		None => None,
	};
	let referrals = invite_count(&state.database, player.id).await?;
	let redeemable_until = match referred_by {
		Some(_) => None,
		None => redeemable_until(
			player.first_login_at,
			state.settings.get().referrals.redeem_window_secs,
		),
	};

	Ok(Json(ReferralInfo {
		code: ensure_code(&state.database, player).await?,
		referrals,
		referred_by,
		redeemable_until,
	}))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn redeem(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Json(body): Json<RedeemBody>,
) -> Result<Json<Redeemed>, SocialError> {
	if let Some(wait) = state.friend_request_limit.check(player.id).await {
		return Err(SocialError::RateLimited(wait));
	}

	let window_secs = state.settings.get().referrals.redeem_window_secs;
	if redeemable_until(player.first_login_at, window_secs)
		.is_none_or(|until| Utc::now() >= until)
	{
		return Err(SocialError::ReferralWindowClosed);
	}

	let owner = User::find()
		.filter(user::Column::InviteCode.eq(normalise_code(&body.code)))
		.filter(user::Column::Blacklisted.eq(false))
		.one(&state.database)
		.await?
		.ok_or(SocialError::ReferralCodeUnknown)?;
	if owner.id == player.id {
		return Err(SocialError::SelfTarget);
	}
	if is_blocked_either_way(&state, player.id, owner.id).await? {
		return Err(SocialError::ReferralCodeUnknown);
	}

	let txn = state.database.begin().await?;
	lock_friend_lists(&txn, player.id, owner.id).await?;
	FriendReferral::insert(friend_referral::ActiveModel {
		referred_id: Set(player.id),
		referrer_id: Set(owner.id),
		created_at: ActiveValue::NotSet,
	})
	.exec_without_returning(&txn)
	.await
	.map_err(|error| match error.sql_err() {
		Some(SqlErr::UniqueConstraintViolation(_)) => SocialError::AlreadyReferred,
		_ => error.into(),
	})?;
	let (low, high) = canonical_pair(player.id, owner.id);
	let already_friends = Relationships::find()
		.filter(relationships::Column::UserAId.eq(low))
		.filter(relationships::Column::UserBId.eq(high))
		.one(&txn)
		.await?
		.is_some();
	if !already_friends {
		check_friend_caps(&state, &txn, player.id, owner.id).await?;
	}
	make_friends(&txn, player.id, owner.id).await?;
	accept_pending_requests(&txn, player.id, owner.id).await?;
	txn.commit().await?;
	forget_friends(&state, &[player.minecraft_uuid, owner.minecraft_uuid]);

	send_to_owner(&state, owner.minecraft_uuid, || {
		ClientBoundPacket::ReferralRedeemed {
			player: player.minecraft_uuid,
		}
	})
	.await;

	Ok(Json(Redeemed {
		player: owner.minecraft_uuid,
	}))
}

fn redeemable_until(
	first_login_at: Option<DateTime<FixedOffset>>,
	window_secs: u64,
) -> Option<DateTime<FixedOffset>> {
	let window = Duration::try_seconds(i64::try_from(window_secs).ok()?)?;
	first_login_at?.checked_add_signed(window)
}

/// Players who used the player's code, plus what staff added or took off.
pub(crate) async fn invite_count(db: &impl ConnectionTrait, player_id: i32) -> Result<u64, DbErr> {
	let used = FriendReferral::find()
		.filter(friend_referral::Column::ReferrerId.eq(player_id))
		.count(db)
		.await?;
	let adjustment = User::find_by_id(player_id)
		.select_only()
		.column(user::Column::InviteAdjustment)
		.into_tuple::<i32>()
		.one(db)
		.await?
		.unwrap_or_default();
	Ok(used.saturating_add_signed(adjustment.into()))
}

/// The player's code, generated the first time it is asked for.
async fn ensure_code(
	db: &impl ConnectionTrait,
	player: user::Model,
) -> Result<String, SocialError> {
	if let Some(code) = player.invite_code {
		return Ok(code);
	}

	loop {
		let updated = User::update_many()
			.col_expr(user::Column::InviteCode, Expr::value(random_code(CODE_LENGTH)))
			.filter(user::Column::Id.eq(player.id))
			.filter(user::Column::InviteCode.is_null())
			.exec(db)
			.await;
		match updated {
			Ok(_) => break,
			Err(error) => match error.sql_err() {
				Some(SqlErr::UniqueConstraintViolation(_)) => {}
				_ => return Err(error.into()),
			},
		}
	}

	// Read back, as a concurrent request may have set it first.
	User::find_by_id(player.id)
		.one(db)
		.await?
		.and_then(|player| player.invite_code)
		.ok_or(SocialError::PlayerMissing)
}

async fn accept_pending_requests(
	db: &impl ConnectionTrait,
	a: i32,
	b: i32,
) -> Result<(), DbErr> {
	RelationshipRequests::update_many()
		.col_expr(
			relationship_requests::Column::Status,
			RelationshipRequestStatus::Accepted.as_enum(),
		)
		.col_expr(
			relationship_requests::Column::RespondedAt,
			Expr::current_timestamp().into(),
		)
		.filter(relationship_requests::Column::SenderId.is_in([a, b]))
		.filter(relationship_requests::Column::RecipientId.is_in([a, b]))
		.filter(
			relationship_requests::Column::Status.eq(RelationshipRequestStatus::Pending),
		)
		.exec(db)
		.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use chrono::{Duration, NaiveDate};

	use super::redeemable_until;
	use crate::utils::time::start_of_day;

	#[test]
	fn the_window_runs_from_the_first_login() {
		let login = start_of_day(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());

		assert_eq!(
			redeemable_until(Some(login), 72 * 60 * 60),
			Some(login + Duration::hours(72))
		);
		assert_eq!(redeemable_until(Some(login), 0), Some(login), "already closed");
		assert_eq!(redeemable_until(None, 72 * 60 * 60), None, "never logged in");
	}
}
