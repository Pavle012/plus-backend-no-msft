use std::collections::HashMap;

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{
	gift_code, gift_code_redemption, prelude::*, sea_orm_active_enums::TransactionProvider,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
	PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, SqlErr, TransactionTrait,
	prelude::{DateTimeWithTimeZone, Expr},
};
use serde::{Deserialize, Serialize};
use serde_json::{from_value, json, to_value};
use uuid::Uuid;

use super::{
	EventError,
	rewards::{self, Granted, Reward, deliver, grant},
};
use crate::{
	api::{
		ApiState,
		permissions::{Require, perm},
		v0::account::AuthenticatedPlayer,
		v1::discounts::enabled_by_default,
	},
	store::pricing::normalise_code,
	utils::code::random_code,
};

const GENERATED_LENGTH: usize = 12;
const MAX_REWARDS: usize = 20;

#[derive(Debug, Deserialize, JsonSchema)]
struct GiftCodeBody {
	/// Generated when left out on create, kept when left out on update.
	#[serde(default)]
	code: Option<String>,
	name: String,
	rewards: Vec<Reward>,
	/// Across all players. Unlimited when left out.
	#[serde(default)]
	max_redemptions: Option<i32>,
	#[serde(default)]
	starts_at: Option<DateTimeWithTimeZone>,
	#[serde(default)]
	ends_at: Option<DateTimeWithTimeZone>,
	#[serde(default = "enabled_by_default")]
	enabled: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GiftCodeView {
	id: i32,
	code: String,
	name: String,
	rewards: Vec<Reward>,
	max_redemptions: Option<i32>,
	starts_at: Option<DateTimeWithTimeZone>,
	ends_at: Option<DateTimeWithTimeZone>,
	enabled: bool,
	redemptions: i64,
	created_at: DateTimeWithTimeZone,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RedeemBody {
	code: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RedemptionView {
	player: Uuid,
	username: Option<String>,
	granted: Vec<Granted>,
	redeemed_at: DateTimeWithTimeZone,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/gift-codes",
			get_with(self::list, self::list_doc).post_with(self::create, self::create_doc),
		)
		.api_route(
			"/admin/gift-codes/{id}",
			post_with(self::update, self::update_doc).delete_with(self::remove, self::remove_doc),
		)
		.api_route(
			"/admin/gift-codes/{id}/redemptions",
			get_with(self::redemptions, self::redemptions_doc),
		)
		.api_route("/gift-codes/redeem", post_with(self::redeem, self::redeem_doc))
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGiftCodes")
		.summary("List gift codes")
		.description("Lists every gift code, newest first, with how often each was redeemed. Requires `MANAGE_EVENTS`.")
		.tag("gift codes")
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createGiftCode")
		.summary("Create a gift code")
		.description(
			"Creates a code that grants every one of its `rewards`, the same \
			 rewards an event hands out, once per player. A `code` of 4 to 32 \
			 letters, digits or hyphens is stored uppercase; left out, one is \
			 generated. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateGiftCode")
		.summary("Replace a gift code")
		.description(
			"Replaces a gift code's settings. Leaving `code` out keeps it. \
			 Redemptions already made are kept. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteGiftCode")
		.summary("Delete a gift code")
		.description(
			"Deletes a gift code and its redemptions. What was already granted \
			 is kept. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn redemptions_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGiftCodeRedemptions")
		.summary("List a gift code's redemptions")
		.description("Lists who redeemed a gift code and what they received, oldest first. Requires `MANAGE_EVENTS`.")
		.tag("gift codes")
}

fn redeem_doc(op: TransformOperation) -> TransformOperation {
	op.id("redeemGiftCode")
		.summary("Redeem a gift code")
		.description(
			"Grants the caller every reward of the gift code, returning what \
			 was granted. Each player can redeem a code once. Limited to 10 \
			 attempts per player every 15 minutes.",
		)
		.tag("gift codes")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
) -> Result<Json<Vec<GiftCodeView>>, EventError> {
	let counts: HashMap<i32, i64> = GiftCodeRedemption::find()
		.select_only()
		.column(gift_code_redemption::Column::GiftCodeId)
		.column_as(Expr::col(gift_code_redemption::Column::UserId).count(), "redemptions")
		.group_by(gift_code_redemption::Column::GiftCodeId)
		.into_tuple::<(i32, i64)>()
		.all(&state.database)
		.await?
		.into_iter()
		.collect();

	GiftCode::find()
		.order_by_desc(gift_code::Column::CreatedAt)
		.all(&state.database)
		.await?
		.into_iter()
		.map(|code| {
			let redemptions = counts.get(&code.id).copied().unwrap_or_default();
			view(code, redemptions)
		})
		.collect::<Result<_, _>>()
		.map(Json)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn create(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Json(body): Json<GiftCodeBody>,
) -> Result<Json<GiftCodeView>, EventError> {
	let mut row = checked_row(&state.database, &body, ActiveValue::NotSet).await?;
	if body.code.is_none() {
		row.code = Set(random_code(GENERATED_LENGTH));
	}
	let code = row.insert(&state.database).await.map_err(code_conflict)?;

	Ok(Json(view(code, 0)?))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn update(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
	Json(body): Json<GiftCodeBody>,
) -> Result<Json<GiftCodeView>, EventError> {
	let row = checked_row(&state.database, &body, ActiveValue::Unchanged(id)).await?;
	let code = GiftCode::update(row)
		.exec(&state.database)
		.await
		.map_err(|error| match error {
			DbErr::RecordNotUpdated => EventError::NotFound,
			error => code_conflict(error),
		})?;
	let redemptions = GiftCodeRedemption::find()
		.filter(gift_code_redemption::Column::GiftCodeId.eq(id))
		.count(&state.database)
		.await?;

	Ok(Json(view(code, i64::try_from(redemptions).unwrap_or(i64::MAX))?))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn remove(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
) -> Result<StatusCode, EventError> {
	let result = GiftCode::delete_by_id(id).exec(&state.database).await?;
	if result.rows_affected == 0 {
		return Err(EventError::NotFound);
	}

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn redemptions(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
) -> Result<Json<Vec<RedemptionView>>, EventError> {
	GiftCodeRedemption::find()
		.filter(gift_code_redemption::Column::GiftCodeId.eq(id))
		.find_also_related(User)
		.order_by_asc(gift_code_redemption::Column::RedeemedAt)
		.all(&state.database)
		.await?
		.into_iter()
		.filter_map(|(redemption, player)| Some((redemption, player?)))
		.map(|(redemption, player)| {
			Ok(RedemptionView {
				player: player.minecraft_uuid,
				username: player.username,
				granted: from_value(redemption.granted)?,
				redeemed_at: redemption.redeemed_at,
			})
		})
		.collect::<Result<_, _>>()
		.map(Json)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn redeem(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Json(body): Json<RedeemBody>,
) -> Result<Json<Vec<Granted>>, EventError> {
	if let Some(wait) = state.gift_code_limit.check(player.id).await {
		return Err(EventError::RateLimited(wait));
	}

	let txn = state.database.begin().await?;
	// Locked so concurrent redemptions cannot overshoot `max_redemptions`.
	let code = GiftCode::find()
		.filter(gift_code::Column::Code.eq(normalise_code(&body.code)))
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(EventError::UnknownCode)?;
	let now = Utc::now().fixed_offset();
	if !code.enabled || code.ends_at.is_some_and(|ends_at| now >= ends_at) {
		return Err(EventError::Expired);
	}
	if code.starts_at.is_some_and(|starts_at| now < starts_at) {
		return Err(EventError::NotYetAvailable);
	}
	let redeemed = GiftCodeRedemption::find()
		.filter(gift_code_redemption::Column::GiftCodeId.eq(code.id));
	if redeemed
		.clone()
		.filter(gift_code_redemption::Column::UserId.eq(player.id))
		.count(&txn)
		.await?
		> 0
	{
		return Err(EventError::AlreadyClaimed);
	}
	if let Some(max) = code.max_redemptions
		&& redeemed.count(&txn).await? >= u64::try_from(max).unwrap_or_default()
	{
		return Err(EventError::UsedUp);
	}

	let rewards: Vec<Reward> = from_value(code.rewards)?;
	let metadata = json!({ "reason": "gift_code", "gift_code_id": code.id });
	let mut granted = Vec::with_capacity(rewards.len());
	for reward in &rewards {
		granted.push(
			grant(&txn, &player, reward, TransactionProvider::GiftCode, metadata.clone()).await?,
		);
	}
	GiftCodeRedemption::insert(gift_code_redemption::ActiveModel {
		gift_code_id: Set(code.id),
		user_id: Set(player.id),
		granted: Set(to_value(&granted)?),
		redeemed_at: ActiveValue::NotSet,
	})
	.exec_without_returning(&txn)
	.await
	.map_err(|error| match error.sql_err() {
		Some(SqlErr::UniqueConstraintViolation(_)) => EventError::AlreadyClaimed,
		_ => error.into(),
	})?;
	txn.commit().await?;

	for (reward, granted) in rewards.iter().zip(&granted) {
		deliver(&state, player.minecraft_uuid, reward, granted).await;
	}

	Ok(Json(granted))
}

fn view(code: gift_code::Model, redemptions: i64) -> Result<GiftCodeView, EventError> {
	Ok(GiftCodeView {
		id: code.id,
		code: code.code,
		name: code.name,
		rewards: from_value(code.rewards)?,
		max_redemptions: code.max_redemptions,
		starts_at: code.starts_at,
		ends_at: code.ends_at,
		enabled: code.enabled,
		redemptions,
		created_at: code.created_at,
	})
}

fn code_conflict(error: DbErr) -> EventError {
	match error.sql_err() {
		Some(SqlErr::UniqueConstraintViolation(_)) => EventError::CodeTaken,
		_ => error.into(),
	}
}

fn valid_code(code: &str) -> bool {
	(4..=32).contains(&code.len())
		&& code.chars().all(|char| char.is_ascii_alphanumeric() || char == '-')
}

async fn checked_row(
	db: &impl ConnectionTrait,
	body: &GiftCodeBody,
	id: ActiveValue<i32>,
) -> Result<gift_code::ActiveModel, EventError> {
	if body.name.trim().is_empty() {
		return Err(EventError::Invalid("Name must not be empty"));
	}
	let code = body.code.as_deref().map(normalise_code);
	if code.as_deref().is_some_and(|code| !valid_code(code)) {
		return Err(EventError::Invalid(
			"A code must be 4 to 32 letters, digits or hyphens",
		));
	}
	if body.rewards.is_empty() || body.rewards.len() > MAX_REWARDS {
		return Err(EventError::Invalid("A gift code needs 1 to 20 rewards"));
	}
	if body.max_redemptions.is_some_and(|max| max < 1) {
		return Err(EventError::Invalid("Max redemptions must be at least 1"));
	}
	if let (Some(starts_at), Some(ends_at)) = (body.starts_at, body.ends_at)
		&& ends_at <= starts_at
	{
		return Err(EventError::Invalid("A gift code must end after it starts"));
	}
	rewards::validate(db, &body.rewards).await?;

	Ok(gift_code::ActiveModel {
		id,
		code: code.map_or(ActiveValue::NotSet, Set),
		name: Set(body.name.trim().to_owned()),
		rewards: Set(to_value(&body.rewards)?),
		max_redemptions: Set(body.max_redemptions),
		starts_at: Set(body.starts_at),
		ends_at: Set(body.ends_at),
		enabled: Set(body.enabled),
		created_at: ActiveValue::NotSet,
	})
}
