use std::{
	collections::{HashMap, HashSet},
	time::Duration,
};

use aide::{
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
};
use chrono::{SubsecRound as _, TimeDelta, Utc};
use entities::{
	discount, discount_redemption, gift_code, gift_code_redemption, ownership_grant,
	player_owned_cosmetic,
	prelude::*,
	sea_orm_active_enums::{OwnershipEventKind, TransactionProvider},
	transaction, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbBackend, DbErr, EntityTrait,
	Order, QueryFilter, QueryOrder, QuerySelect, QueryTrait, Statement, TransactionTrait,
	prelude::Expr,
	sea_query::{SimpleExpr, extension::postgres::PgExpr as _},
};
use serde::{Deserialize, Serialize};
use serde_json::from_value;
use uuid::Uuid;

use super::{
	EventError,
	rewards::{Granted, push_coupon},
};
use crate::{
	api::{
		ApiState,
		permissions::{Caller, Require, perm},
		v0::{cosmetics::grant::notify, websocket::unequip_revoked},
		v1::discounts::enabled_by_default,
	},
	database::record_ownership_events,
	store::ownership::{self, Settled},
};

const COUPON_CHUNK: usize = 10_000;
const SWEEP_EVERY: Duration = Duration::from_secs(5 * 60);
const SWEEP_GRACE: TimeDelta = TimeDelta::minutes(2);
const SWEEP_BATCH: u64 = 500;

#[derive(Debug, Deserialize, JsonSchema)]
struct RevokeBody {
	#[serde(default)]
	players: Option<Vec<Uuid>>,
	#[serde(default = "enabled_by_default")]
	disable: bool,
}

#[derive(Debug, Default, Clone, Copy, Serialize, JsonSchema)]
pub(super) struct RevokeSummary {
	redemptions: u64,
	cosmetics_removed: u64,
	coupons_disabled: u64,
	coupons_already_used: u64,
	coupons_not_synced: u64,
	external_rewards: u64,
}

#[derive(Default)]
struct Removed {
	player_id: i32,
	cosmetics: Vec<i32>,
	emotes: Vec<i32>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/admin/gift-codes/{id}/revoke",
		post_with(self::revoke, self::revoke_doc),
	)
}

fn revoke_doc(op: TransformOperation) -> TransformOperation {
	op.id("revokeGiftCode")
		.summary("Take back what a gift code granted")
		.description(
			"Takes back what the code granted from each player who redeemed it, \
			 or only from `players` when given. Only this code's grants are \
			 removed, so a cosmetic the player also got another way stays. \
			 Coupons it gave out are switched off here and on PayNow; \
			 `coupons_not_synced` counts those PayNow didn't take yet. The \
			 server keeps retrying those, and unequipping, every few minutes \
			 until they go through. External rewards are \
			 counted but kept. Redemptions stay on record, marked revoked, and \
			 the player can't redeem the code again. `disable` (on by default) \
			 also switches the code off. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

#[tracing::instrument(level = "debug", skip(state, auth))]
async fn revoke(
	State(state): State<ApiState>,
	auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
	Json(body): Json<RevokeBody>,
) -> Result<Json<RevokeSummary>, EventError> {
	if GiftCode::find_by_id(id)
		.one(&state.database)
		.await?
		.is_none()
	{
		return Err(EventError::NotFound);
	}
	let staff = match auth.0 {
		Caller::Player(player) => Some(player.id),
		Caller::Key { .. } => None,
	};

	Ok(Json(
		revoke_codes(&state, &[id], body.players.as_deref(), body.disable, staff)
			.await?
			.0,
	))
}

pub(super) async fn revoke_codes(
	state: &ApiState,
	code_ids: &[i32],
	players: Option<&[Uuid]>,
	disable: bool,
	staff: Option<i32>,
) -> Result<(RevokeSummary, usize), EventError> {
	let mut summary = RevokeSummary::default();
	let mut removed: HashMap<Uuid, Removed> = HashMap::new();
	let mut coupons = Vec::new();

	let txn = state.database.begin().await?;
	let codes = GiftCode::find()
		.select_only()
		.column(gift_code::Column::Id)
		.filter(gift_code::Column::Id.is_in(code_ids.to_vec()))
		.order_by_asc(gift_code::Column::Id)
		.lock_exclusive()
		.into_tuple::<i32>()
		.all(&txn)
		.await?
		.len();
	let mut redeemed = GiftCodeRedemption::find()
		.filter(gift_code_redemption::Column::GiftCodeId.is_in(code_ids.to_vec()))
		.filter(gift_code_redemption::Column::RevokedAt.is_null());
	if let Some(players) = players {
		redeemed = redeemed.filter(
			gift_code_redemption::Column::UserId.in_subquery(
				User::find()
					.select_only()
					.column(user::Column::Id)
					.filter(user::Column::MinecraftUuid.is_in(players.to_vec()))
					.into_query(),
			),
		);
	}
	let now = Utc::now().trunc_subsecs(6).fixed_offset();
	let redeemed = redeemed
		.order_by_asc(gift_code_redemption::Column::UserId)
		.order_by_asc(gift_code_redemption::Column::GiftCodeId)
		.find_also_related(User)
		.all(&txn)
		.await?;
	ownership::lock_players(
		&txn,
		redeemed
			.iter()
			.filter_map(|(_, player)| player.as_ref().map(|player| player.id)),
	)
	.await?;
	for (redemption, player) in redeemed {
		let Some(player) = player else { continue };
		let granted: Vec<Granted> = from_value(redemption.granted)?;

		let mut cosmetic_ids = Vec::new();
		let mut emote_ids = HashSet::new();
		for entry in &granted {
			match entry {
				Granted::Cosmetic {
					cosmetic_ids: cosmetics,
					emote_ids: emotes,
				} => {
					cosmetic_ids.extend(cosmetics.iter().chain(emotes));
					emote_ids.extend(emotes.iter().copied());
				}
				Granted::Coupon { discount_id, .. } => coupons.push(*discount_id),
				Granted::External { .. } => summary.external_rewards += 1,
			}
		}

		if !cosmetic_ids.is_empty() {
			let from_this_code = Transaction::find()
				.select_only()
				.column(transaction::Column::Id)
				.filter(transaction::Column::PlayerId.eq(player.id))
				.filter(transaction::Column::Provider.eq(TransactionProvider::GiftCode))
				.filter(
					Expr::col((transaction::Entity, transaction::Column::RawMetadata))
						.cast_json_field("gift_code_id")
						.eq(redemption.gift_code_id.to_string()),
				)
				.into_query();
			// Includes variants added to a group after the code was redeemed.
			cosmetic_ids.extend(
				OwnershipGrant::update_many()
					.col_expr(ownership_grant::Column::Active, Expr::value(false))
					.filter(ownership_grant::Column::PlayerId.eq(player.id))
					.filter(ownership_grant::Column::Provider.eq(TransactionProvider::GiftCode))
					.filter(ownership_grant::Column::Active.eq(true))
					.filter(ownership_grant::Column::TransactionId.in_subquery(from_this_code))
					.exec_with_returning(&txn)
					.await?
					.into_iter()
					.map(|grant| grant.cosmetic_id),
			);
			cosmetic_ids.sort_unstable();
			cosmetic_ids.dedup();

			let mut gone: Vec<i32> = ownership::settle(&txn, player.id, &cosmetic_ids)
				.await?
				.into_iter()
				.filter(|(_, settled)| *settled == Settled::Removed)
				.map(|(id, _)| id)
				.collect();
			gone.sort_unstable();
			record_ownership_events(
				&txn,
				player.id,
				&gone,
				OwnershipEventKind::Revoked,
				TransactionProvider::GiftCode,
				None,
				None,
				None,
			)
			.await?;
			summary.cosmetics_removed += u64::try_from(gone.len()).unwrap_or_default();
			let lost = removed.entry(player.minecraft_uuid).or_default();
			lost.player_id = player.id;
			for id in gone {
				if emote_ids.contains(&id) {
					lost.emotes.push(id);
				} else {
					lost.cosmetics.push(id);
				}
			}
		}

		GiftCodeRedemption::update_many()
			.col_expr(gift_code_redemption::Column::RevokedAt, Expr::value(now))
			.col_expr(gift_code_redemption::Column::RevokedBy, Expr::value(staff))
			.col_expr(
				gift_code_redemption::Column::RevokePending,
				Expr::value(true),
			)
			.filter(gift_code_redemption::Column::GiftCodeId.eq(redemption.gift_code_id))
			.filter(gift_code_redemption::Column::UserId.eq(redemption.user_id))
			.exec(&txn)
			.await?;
		summary.redemptions += 1;
	}
	coupons.sort_unstable();
	coupons.dedup();
	for chunk in coupons.chunks(COUPON_CHUNK) {
		summary.coupons_disabled += Discount::update_many()
			.col_expr(discount::Column::Enabled, Expr::value(false))
			.filter(discount::Column::Id.is_in(chunk.to_vec()))
			.exec(&txn)
			.await?
			.rows_affected;
		summary.coupons_already_used += u64::try_from(
			DiscountRedemption::find()
				.select_only()
				.column(discount_redemption::Column::DiscountId)
				.distinct()
				.filter(discount_redemption::Column::DiscountId.is_in(chunk.to_vec()))
				.into_tuple::<i32>()
				.all(&txn)
				.await?
				.len(),
		)
		.unwrap_or_default();
	}
	if disable {
		GiftCode::update_many()
			.col_expr(gift_code::Column::Enabled, Expr::value(false))
			.filter(gift_code::Column::Id.is_in(code_ids.to_vec()))
			.exec(&txn)
			.await?;
	}
	txn.commit().await?;

	for discount_id in coupons {
		if let Err(error) = push_coupon(state, discount_id).await {
			tracing::warn!(%error, discount_id, "revoked gift code coupon still on at PayNow");
			summary.coupons_not_synced += 1;
		}
	}

	let mut unequipped = true;
	for (player, lost) in removed {
		match take_back(
			state,
			lost.player_id,
			player,
			&lost.cosmetics,
			&lost.emotes,
			true,
		)
		.await
		{
			Ok(saved) => unequipped &= saved,
			Err(error) => {
				tracing::warn!(%error, "could not unequip a revoked player's cosmetics");
				unequipped = false;
			}
		}
	}

	if summary.coupons_not_synced == 0
		&& unequipped
		&& let Err(error) = GiftCodeRedemption::update_many()
			.col_expr(
				gift_code_redemption::Column::RevokePending,
				Expr::value(false),
			)
			.filter(gift_code_redemption::Column::GiftCodeId.is_in(code_ids.to_vec()))
			.filter(gift_code_redemption::Column::RevokedAt.eq(now))
			.filter(gift_code_redemption::Column::RevokePending.eq(true))
			.exec(&state.database)
			.await
	{
		tracing::warn!(%error, "could not mark revoked gift code rewards as done");
	}

	Ok((summary, codes))
}

pub(in crate::api) fn spawn_revoke_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut every = tokio::time::interval(SWEEP_EVERY);
		loop {
			every.tick().await;
			if let Err(error) = finish_revokes(&state).await {
				tracing::warn!(%error, "could not finish taking back gift code rewards");
			}
		}
	});
}

async fn finish_revokes(state: &ApiState) -> Result<(), DbErr> {
	let settled = Utc::now().fixed_offset() - SWEEP_GRACE;
	let pending = GiftCodeRedemption::find()
		.filter(gift_code_redemption::Column::RevokePending.eq(true))
		.filter(gift_code_redemption::Column::RevokedAt.lt(settled))
		.order_by(Expr::cust("random()"), Order::Asc)
		.limit(SWEEP_BATCH)
		.find_also_related(User)
		.all(&state.database)
		.await?;
	for (redemption, player) in pending {
		if finish_revoke(state, &redemption, player.as_ref()).await? {
			GiftCodeRedemption::update_many()
				.col_expr(
					gift_code_redemption::Column::RevokePending,
					Expr::value(false),
				)
				.filter(gift_code_redemption::Column::GiftCodeId.eq(redemption.gift_code_id))
				.filter(gift_code_redemption::Column::UserId.eq(redemption.user_id))
				.exec(&state.database)
				.await?;
		}
	}
	Ok(())
}

async fn finish_revoke(
	state: &ApiState,
	redemption: &gift_code_redemption::Model,
	player: Option<&user::Model>,
) -> Result<bool, DbErr> {
	let Some(player) = player else {
		return Ok(true);
	};
	let granted: Vec<Granted> = match from_value(redemption.granted.clone()) {
		Ok(granted) => granted,
		Err(error) => {
			tracing::warn!(%error, gift_code_id = redemption.gift_code_id, "unreadable gift code grant");
			return Ok(true);
		}
	};

	let mut done = true;
	let mut cosmetic_ids = Vec::new();
	for entry in &granted {
		match entry {
			Granted::Cosmetic {
				cosmetic_ids: cosmetics,
				emote_ids: emotes,
			} => cosmetic_ids.extend(cosmetics.iter().chain(emotes)),
			Granted::Coupon { discount_id, .. } => {
				if let Err(error) = push_coupon(state, *discount_id).await {
					tracing::warn!(%error, discount_id, "revoked gift code coupon still on at PayNow");
					done = false;
				}
			}
			Granted::External { .. } => {}
		}
	}

	if !take_back(
		state,
		player.id,
		player.minecraft_uuid,
		&cosmetic_ids,
		&[],
		false,
	)
	.await?
	{
		done = false;
	}

	Ok(done)
}

async fn take_back(
	state: &ApiState,
	player_id: i32,
	player: Uuid,
	cosmetics: &[i32],
	emotes: &[i32],
	announce: bool,
) -> Result<bool, DbErr> {
	if cosmetics.is_empty() && emotes.is_empty() {
		return Ok(true);
	}
	let txn = state.database.begin().await?;
	ownership::lock_players(&txn, [player_id]).await?;
	let cosmetics = not_owned(&txn, player_id, cosmetics).await?;
	let emotes = not_owned(&txn, player_id, emotes).await?;
	let saved = cosmetics.is_empty()
		|| unequip_revoked(state, &HashMap::from([(player, cosmetics.clone())])).await;
	txn.commit().await?;
	if announce && (!cosmetics.is_empty() || !emotes.is_empty()) {
		notify(state, player, &cosmetics, &emotes, true).await;
	}
	Ok(saved)
}

async fn not_owned(
	db: &impl ConnectionTrait,
	player_id: i32,
	cosmetic_ids: &[i32],
) -> Result<Vec<i32>, DbErr> {
	if cosmetic_ids.is_empty() {
		return Ok(Vec::new());
	}
	let now = Utc::now().fixed_offset();
	let owned: HashSet<i32> = PlayerOwnedCosmetic::find()
		.select_only()
		.column(player_owned_cosmetic::Column::CosmeticId)
		.filter(player_owned_cosmetic::Column::PlayerId.eq(player_id))
		.filter(player_owned_cosmetic::Column::CosmeticId.is_in(cosmetic_ids.to_vec()))
		.filter(
			Condition::any()
				.add(player_owned_cosmetic::Column::ExpiresAt.is_null())
				.add(player_owned_cosmetic::Column::ExpiresAt.gt(now)),
		)
		.into_tuple::<i32>()
		.all(db)
		.await?
		.into_iter()
		.collect();
	Ok(cosmetic_ids
		.iter()
		.copied()
		.filter(|id| !owned.contains(id))
		.collect())
}

pub(super) async fn delete_codes(
	db: &DatabaseConnection,
	codes: SimpleExpr,
) -> Result<u64, EventError> {
	let txn = db.begin().await?;
	let ids = GiftCode::find()
		.select_only()
		.column(gift_code::Column::Id)
		.filter(codes)
		.order_by_asc(gift_code::Column::Id)
		.lock_exclusive()
		.into_tuple::<i32>()
		.all(&txn)
		.await?;
	if ids.is_empty() {
		return Ok(0);
	}
	if revoking(
		&txn,
		gift_code_redemption::Column::GiftCodeId.is_in(ids.clone()),
	)
	.await?
	{
		return Err(EventError::StillRevoking);
	}
	let deleted = GiftCode::delete_many()
		.filter(gift_code::Column::Id.is_in(ids))
		.exec(&txn)
		.await?
		.rows_affected;
	txn.commit().await?;
	Ok(deleted)
}

pub(super) async fn delete_group(
	db: &DatabaseConnection,
	group_id: i32,
) -> Result<bool, EventError> {
	let txn = db.begin().await?;
	if GiftCodeGroup::find_by_id(group_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.is_none()
	{
		return Ok(false);
	}
	txn.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT count(*) FROM (SELECT 1 FROM gift_code WHERE group_id = $1 ORDER BY id FOR UPDATE) locked",
		[group_id.into()],
	))
	.await?;
	let in_group = GiftCode::find()
		.select_only()
		.column(gift_code::Column::Id)
		.filter(gift_code::Column::GroupId.eq(group_id))
		.into_query();
	if revoking(
		&txn,
		gift_code_redemption::Column::GiftCodeId.in_subquery(in_group),
	)
	.await?
	{
		return Err(EventError::StillRevoking);
	}
	GiftCodeGroup::delete_by_id(group_id).exec(&txn).await?;
	txn.commit().await?;
	Ok(true)
}

async fn revoking(db: &impl ConnectionTrait, redemptions: SimpleExpr) -> Result<bool, DbErr> {
	Ok(GiftCodeRedemption::find()
		.select_only()
		.column(gift_code_redemption::Column::GiftCodeId)
		.filter(gift_code_redemption::Column::RevokePending.eq(true))
		.filter(redemptions)
		.into_tuple::<i32>()
		.one(db)
		.await?
		.is_some())
}
