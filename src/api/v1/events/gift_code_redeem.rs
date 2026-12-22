use std::time::Duration;

use aide::{
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{Json, extract::State};
use chrono::Utc;
use entities::{
	gift_code, gift_code_attempt, gift_code_group_claim, gift_code_redemption, prelude::*,
	sea_orm_active_enums::TransactionProvider, user,
};
use futures::future::join_all;
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
	PaginatorTrait, QueryFilter, QuerySelect, RuntimeErr, Set, SqlErr, Statement,
	TransactionTrait, sea_query::OnConflict,
};
use serde::Deserialize;
use serde_json::{from_value, json, to_value};
use tokio::sync::Semaphore;

use super::{
	EventError,
	gift_codes::Settings,
	rewards::{Granted, Reward, deliver, grant},
};
use crate::{
	api::{
		ApiState,
		rate_limit::{ClientOrPeerAddress, address_key},
		v0::account::{AuthenticatedPlayer, ClientKind},
	},
	store::pricing::normalise_code,
	utils::hash::sha256_hex_parts,
};

const MAX_LOGGED_INPUT: usize = 64;
const GUESSES_PER_HOUR: i64 = 20;
const ADDRESS_LOCK_TIMEOUT_MS: u64 = 3_000;
const CODE_LOCK_TIMEOUT_MS: u64 = 3_000;
/// Redemptions of one popular code queue here instead of holding every
/// pooled connection while they wait for its row.
static REDEEMING: Semaphore = Semaphore::const_new(6);
const LOCK_NOT_AVAILABLE: &str = "55P03";
const BUSY_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize, JsonSchema)]
struct RedeemBody {
	code: String,
}

#[derive(Debug, Clone, Copy)]
enum Outcome {
	Redeemed,
	UnknownCode,
	Disabled,
	Ended,
	NotStarted,
	AlreadyRedeemed,
	GroupLimit,
	UsedUp,
	RateLimited,
	Error,
}

impl Outcome {
	fn label(self) -> &'static str {
		match self {
			Self::Redeemed => "redeemed",
			Self::UnknownCode => "unknown_code",
			Self::Disabled => "disabled",
			Self::Ended => "ended",
			Self::NotStarted => "not_started",
			Self::AlreadyRedeemed => "already_redeemed",
			Self::GroupLimit => "group_limit",
			Self::UsedUp => "used_up",
			Self::RateLimited => "rate_limited",
			Self::Error => "error",
		}
	}
}

struct Rejection {
	outcome: Outcome,
	error: EventError,
}

impl Rejection {
	fn new(outcome: Outcome, error: EventError) -> Self {
		Self { outcome, error }
	}
}

impl From<EventError> for Rejection {
	fn from(error: EventError) -> Self {
		Self::new(Outcome::Error, error)
	}
}

impl From<DbErr> for Rejection {
	fn from(error: DbErr) -> Self {
		Self::new(Outcome::Error, error.into())
	}
}

#[derive(Default)]
struct Target {
	code_id: Option<i32>,
	group_id: Option<i32>,
}

struct Caller<'a> {
	player: &'a user::Model,
	in_game: bool,
	ip_hash: Option<String>,
	input: String,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/gift-codes/redeem",
		post_with(self::redeem, self::redeem_doc),
	)
}

fn redeem_doc(op: TransformOperation) -> TransformOperation {
	op.id("redeemGiftCode")
		.summary("Redeem a gift code")
		.description(
			"Grants the caller every reward of the gift code, returning what \
			 was granted. Each player can redeem a code once, and only one code \
			 from a group that allows one per player. Limited to 10 attempts \
			 per player every 15 minutes. An address that tried 20 codes that \
			 don't exist in the last hour is locked out for every player on it.",
		)
		.tag("gift codes")
}

#[tracing::instrument(level = "debug", skip(state))]
async fn redeem(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	client: ClientKind,
	ClientOrPeerAddress(address): ClientOrPeerAddress,
	Json(body): Json<RedeemBody>,
) -> Result<Json<Vec<Granted>>, EventError> {
	let caller = Caller {
		player: &player,
		in_game: client == ClientKind::Game,
		ip_hash: address.map(|ip| {
			sha256_hex_parts(&[
				state.link_hash_salt.as_bytes(),
				b"gift-code",
				address_key(ip).to_string().as_bytes(),
			])
		}),
		input: normalise_code(&body.code)
			.chars()
			.take(MAX_LOGGED_INPUT)
			.collect(),
	};

	let redeeming = REDEEMING.acquire().await;
	let txn = state.database.begin().await?;
	let address_wait = match &caller.ip_hash {
		Some(hash) => address_wait(&txn, hash).await?,
		None => None,
	};
	let wait = match address_wait {
		Some(wait) => Some(wait),
		None => state.gift_code_limit.check(player.id).await,
	};
	let mut target = Target::default();
	let result = match wait {
		Some(wait) => Err(Rejection::new(
			Outcome::RateLimited,
			EventError::RateLimited(wait),
		)),
		None => {
			let savepoint = txn.begin().await?;
			match attempt(&savepoint, &caller, &mut target).await {
				Ok(done) => {
					savepoint.commit().await?;
					Ok(done)
				}
				Err(rejection) => {
					savepoint.rollback().await?;
					Err(rejection)
				}
			}
		}
	};
	match &result {
		Ok(_) => record(&txn, &caller, &target, Outcome::Redeemed).await?,
		Err(rejection) => record_failure(&txn, &caller, &target, rejection.outcome).await?,
	}
	txn.commit().await?;
	drop(redeeming);

	let (rewards, granted) = result.map_err(|rejection| rejection.error)?;
	// All at once: awaited in turn, a dropped request would lose the later ones.
	join_all(
		rewards
			.iter()
			.zip(&granted)
			.map(|(reward, granted)| deliver(&state, player.minecraft_uuid, reward, granted)),
	)
	.await;
	Ok(Json(granted))
}

async fn address_wait(txn: &DatabaseTransaction, hash: &str) -> Result<Option<Duration>, DbErr> {
	let backend = txn.get_database_backend();
	let lock = txn.begin().await?;
	let locked = async {
		lock.execute_unprepared(&format!(
			"SET LOCAL lock_timeout = '{ADDRESS_LOCK_TIMEOUT_MS}ms'"
		))
		.await?;
		lock.execute(Statement::from_sql_and_values(
			backend,
			"SELECT pg_advisory_xact_lock(hashtext('gift_code_address:' || $1))",
			[hash.into()],
		))
		.await?;
		lock.execute_unprepared("SET LOCAL lock_timeout = DEFAULT")
			.await
	}
	.await;
	if let Err(error) = locked {
		tracing::warn!(%error, "gift code address lock busy");
		lock.rollback().await?;
		return Ok(Some(BUSY_WAIT));
	}
	lock.commit().await?;
	let oldest_counted = txn
		.query_one(Statement::from_sql_and_values(
			backend,
			"SELECT EXTRACT(EPOCH FROM attempted_at + INTERVAL '1 hour' - now())::bigint AS wait \
			 FROM gift_code_attempt \
			 WHERE ip_hash = $1 AND outcome = 'unknown_code' \
			 AND attempted_at > now() - INTERVAL '1 hour' \
			 ORDER BY attempted_at DESC OFFSET $2 LIMIT 1",
			[hash.into(), (GUESSES_PER_HOUR - 1).into()],
		))
		.await?;
	let wait = match oldest_counted {
		Some(row) => {
			let seconds: i64 = row.try_get("", "wait")?;
			Some(Duration::from_secs(
				u64::try_from(seconds).unwrap_or_default().max(1),
			))
		}
		None => None,
	};
	Ok(wait)
}

async fn attempt(
	txn: &DatabaseTransaction,
	caller: &Caller<'_>,
	target: &mut Target,
) -> Result<(Vec<Reward>, Vec<Granted>), Rejection> {
	let player = caller.player;
	let unknown = || Rejection::new(Outcome::UnknownCode, EventError::UnknownCode);
	let found = GiftCode::find()
		.filter(gift_code::Column::Code.eq(caller.input.as_str()))
		.one(txn)
		.await?
		.ok_or_else(unknown)?;
	target.code_id = Some(found.id);
	target.group_id = found.group_id;
	let group = match found.group_id {
		Some(group_id) => Some(
			GiftCodeGroup::find_by_id(group_id)
				.lock_shared()
				.one(txn)
				.await?
				.ok_or_else(unknown)?,
		),
		None => None,
	};
	txn.execute_unprepared(&format!(
		"SET LOCAL lock_timeout = '{CODE_LOCK_TIMEOUT_MS}ms'"
	))
	.await?;
	let code = GiftCode::find_by_id(found.id)
		.lock_exclusive()
		.one(txn)
		.await
		.map_err(|error| {
			if lock_timed_out(&error) {
				Rejection::new(Outcome::RateLimited, EventError::RateLimited(BUSY_WAIT))
			} else {
				error.into()
			}
		})?
		.ok_or_else(unknown)?;
	txn.execute_unprepared("SET LOCAL lock_timeout = DEFAULT")
		.await?;
	let settings = Settings::of(&code, group.as_ref());

	let now = Utc::now().fixed_offset();
	if !settings.enabled {
		return Err(Rejection::new(Outcome::Disabled, EventError::Expired));
	}
	if settings.ends_at.is_some_and(|ends_at| now >= ends_at) {
		return Err(Rejection::new(Outcome::Ended, EventError::Expired));
	}
	if settings.starts_at.is_some_and(|starts_at| now < starts_at) {
		return Err(Rejection::new(
			Outcome::NotStarted,
			EventError::NotYetAvailable,
		));
	}
	if GiftCodeRedemption::find()
		.filter(gift_code_redemption::Column::GiftCodeId.eq(code.id))
		.filter(gift_code_redemption::Column::UserId.eq(player.id))
		.count(txn)
		.await?
		> 0
	{
		return Err(Rejection::new(
			Outcome::AlreadyRedeemed,
			EventError::AlreadyClaimed,
		));
	}
	if let Some(group) = &group {
		let claimed = GiftCodeGroupClaim::insert(gift_code_group_claim::ActiveModel {
			group_id: Set(group.id),
			user_id: Set(player.id),
			claimed_at: ActiveValue::NotSet,
		})
		.on_conflict(
			OnConflict::columns([
				gift_code_group_claim::Column::GroupId,
				gift_code_group_claim::Column::UserId,
			])
			.do_nothing()
			.to_owned(),
		)
		.exec_without_returning(txn)
		.await?;
		if claimed == 0 && group.one_per_player {
			return Err(Rejection::new(Outcome::GroupLimit, EventError::GroupLimit));
		}
	}
	if settings
		.max_redemptions
		.is_some_and(|max| code.redemptions >= max)
	{
		return Err(Rejection::new(Outcome::UsedUp, EventError::UsedUp));
	}

	let rewards: Vec<Reward> = from_value(settings.rewards).map_err(EventError::from)?;
	let metadata = json!({
		"reason": "gift_code",
		"gift_code_id": code.id,
		"gift_code_group_id": code.group_id,
	});
	let mut granted = Vec::with_capacity(rewards.len());
	for reward in &rewards {
		granted.push(
			grant(
				txn,
				player,
				reward,
				TransactionProvider::GiftCode,
				metadata.clone(),
			)
			.await
			.map_err(EventError::from)?,
		);
	}
	let country = PlayerGeo::find_by_id(player.id)
		.one(txn)
		.await?
		.map(|geo| geo.country);
	let client_version = PlayerClientInfo::find_by_id(player.id)
		.one(txn)
		.await?
		.and_then(|info| info.client_version);
	GiftCodeRedemption::insert(gift_code_redemption::ActiveModel {
		gift_code_id: Set(code.id),
		user_id: Set(player.id),
		granted: Set(to_value(&granted).map_err(EventError::from)?),
		redeemed_at: ActiveValue::NotSet,
		group_id: Set(code.group_id),
		country: Set(country),
		client_version: Set(client_version),
		in_game: Set(Some(caller.in_game)),
		ip_hash: Set(caller.ip_hash.clone()),
		revoked_at: ActiveValue::NotSet,
		revoked_by: ActiveValue::NotSet,
		revoke_pending: ActiveValue::NotSet,
	})
	.exec_without_returning(txn)
	.await
	.map_err(|error| match error.sql_err() {
		Some(SqlErr::UniqueConstraintViolation(_)) => {
			Rejection::new(Outcome::AlreadyRedeemed, EventError::AlreadyClaimed)
		}
		_ => error.into(),
	})?;

	Ok((rewards, granted))
}

fn lock_timed_out(error: &DbErr) -> bool {
	let DbErr::Query(RuntimeErr::SqlxError(error)) = error else {
		return false;
	};
	error
		.as_database_error()
		.and_then(|error| error.code())
		.is_some_and(|code| code == LOCK_NOT_AVAILABLE)
}

async fn record(
	db: &impl ConnectionTrait,
	caller: &Caller<'_>,
	target: &Target,
	outcome: Outcome,
) -> Result<(), DbErr> {
	GiftCodeAttempt::insert(gift_code_attempt::ActiveModel {
		id: ActiveValue::NotSet,
		user_id: Set(caller.player.id),
		input: Set(caller.input.clone()),
		gift_code_id: Set(target.code_id),
		group_id: Set(target.group_id),
		outcome: Set(outcome.label().to_owned()),
		ip_hash: Set(caller.ip_hash.clone()),
		attempted_at: ActiveValue::NotSet,
	})
	.exec_without_returning(db)
	.await
	.map(|_| ())
}

async fn record_failure(
	txn: &DatabaseTransaction,
	caller: &Caller<'_>,
	target: &Target,
	outcome: Outcome,
) -> Result<(), DbErr> {
	for target in [target, &Target::default()] {
		let savepoint = txn.begin().await?;
		match record(&savepoint, caller, target, outcome).await {
			Ok(()) => return savepoint.commit().await,
			Err(error) => {
				savepoint.rollback().await?;
				if !matches!(
					error.sql_err(),
					Some(SqlErr::ForeignKeyConstraintViolation(_))
				) {
					tracing::error!(%error, outcome = outcome.label(), "failed to record a gift code attempt");
					return Ok(());
				}
			}
		}
	}
	Ok(())
}
