use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use entities::{
	blocks,
	daily_login,
	daily_playtime,
	event_claim,
	linked_account,
	monthly_active_login,
	play_session,
	player_owned_cosmetic,
	prelude::*,
	relationships,
	sea_orm_active_enums::{LinkProvider, PlayerStatus, TransactionStatus},
	transaction,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, Condition, EntityTrait, FromQueryResult, JoinType, PaginatorTrait, QueryFilter,
	QueryOrder, QuerySelect, RelationTrait,
	prelude::{Date, DateTimeWithTimeZone},
	sea_query::{Alias, Expr, Func},
};
use serde::Serialize;
use uuid::Uuid;

use super::{AdminPlayerError, find_player, purchases_of};
use crate::{
	api::{
		ApiState,
		permissions::{self, Require, perm},
		v0::social::invite_count,
		v1::roles::RoleInfo,
	},
	database::owned_cosmetic_key,
};

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerSummary")
		.summary("Summarise a player")
		.description(
			"Everything at a glance about one player: their account, roles, last login \
			 and sighting, country, client, linked accounts, playtime and how many \
			 cosmetics, friends, blocks, orders and event claims they have. \
			 `lifetime_spend` is null without `VIEW_REVENUE`. Requires `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PlayerSummary {
	uuid: Uuid,
	username: Option<String>,
	created_at: DateTimeWithTimeZone,
	first_login_at: Option<DateTimeWithTimeZone>,
	blacklisted: bool,
	status_override: Option<PlayerStatus>,
	refund_count: i32,
	chargeback_count: i32,
	invite_code: Option<String>,
	roles: Vec<RoleInfo>,
	/// Connected to the realtime socket right now.
	online: bool,
	last_login_day: Option<Date>,
	last_login_at: Option<DateTimeWithTimeZone>,
	/// The latest of any heartbeat, login, client report or geo sighting.
	last_seen_at: Option<DateTimeWithTimeZone>,
	geo: Option<Geo>,
	client: Option<ClientInfo>,
	linked_accounts: Vec<LinkedAccountView>,
	counts: Counts,
	playtime_seconds: i64,
	session_count: i64,
	/// Charged minus refunded per currency, chargebacks excluded, for orders
	/// they paid for. Null without `VIEW_REVENUE`.
	lifetime_spend: Option<Vec<Spend>>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Geo {
	country: String,
	first_seen_at: DateTimeWithTimeZone,
	last_seen_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ClientInfo {
	client_version: Option<String>,
	minecraft_version: Option<String>,
	loader: Option<String>,
	os: Option<String>,
	os_version: Option<String>,
	java_version: Option<String>,
	first_seen_at: DateTimeWithTimeZone,
	last_seen_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct LinkedAccountView {
	provider: LinkProvider,
	provider_user_id: String,
	username: Option<String>,
	linked_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Counts {
	/// Items, so a group's variants count once.
	owned_cosmetics: i64,
	friends: u64,
	/// Players they blocked.
	blocks: u64,
	/// Players who blocked them.
	blocked_by: u64,
	/// Purchases they received or paid for.
	orders: u64,
	/// Players who used their invite code, plus any staff adjustment.
	invites: u64,
	event_claims: u64,
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
struct Spend {
	currency: String,
	amount_minor: i64,
}

#[derive(Debug, Default, FromQueryResult)]
struct Playtime {
	seconds: Option<i64>,
	sessions: Option<i64>,
}

#[tracing::instrument(level = "debug", skip(state, granted))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	Require(_, granted): Require<{ perm::VIEW_PLAYERS }>,
	Path(uuid): Path<Uuid>,
) -> Result<Json<PlayerSummary>, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let id = player.id;

	let roles = permissions::roles_of(db, id).await?;
	let last_login_day = DailyLogin::find()
		.filter(daily_login::Column::PlayerId.eq(id))
		.order_by_desc(daily_login::Column::Day)
		.one(db)
		.await?
		.map(|row| row.day);
	let last_login_at = MonthlyActiveLogin::find()
		.filter(monthly_active_login::Column::PlayerId.eq(id))
		.order_by_desc(monthly_active_login::Column::Month)
		.one(db)
		.await?
		.map(|row| row.last_login_at);
	let last_heartbeat_at = PlaySession::find()
		.filter(play_session::Column::PlayerId.eq(id))
		.order_by_desc(play_session::Column::StartedAt)
		.one(db)
		.await?
		.map(|row| row.last_heartbeat_at);
	let geo = PlayerGeo::find_by_id(id).one(db).await?;
	let client = PlayerClientInfo::find_by_id(id).one(db).await?;
	let last_seen_at = [
		last_login_at,
		last_heartbeat_at,
		geo.as_ref().map(|row| row.last_seen_at),
		client.as_ref().map(|row| row.last_seen_at),
	]
	.into_iter()
	.flatten()
	.max();

	let linked_accounts = LinkedAccount::find()
		.filter(linked_account::Column::UserId.eq(id))
		.order_by_asc(linked_account::Column::LinkedAt)
		.all(db)
		.await?;

	let owned_cosmetics = PlayerOwnedCosmetic::find()
		.filter(player_owned_cosmetic::Column::PlayerId.eq(id))
		.join(JoinType::InnerJoin, player_owned_cosmetic::Relation::Cosmetic.def())
		.select_only()
		.column_as(Expr::expr(Func::count_distinct(owned_cosmetic_key())), "count")
		.into_tuple::<i64>()
		.one(db)
		.await?
		.unwrap_or_default();
	let counts = Counts {
		owned_cosmetics,
		friends: Relationships::find()
			.filter(
				Condition::any()
					.add(relationships::Column::UserAId.eq(id))
					.add(relationships::Column::UserBId.eq(id)),
			)
			.count(db)
			.await?,
		blocks: Blocks::find()
			.filter(blocks::Column::BlockerId.eq(id))
			.count(db)
			.await?,
		blocked_by: Blocks::find()
			.filter(blocks::Column::BlockedId.eq(id))
			.count(db)
			.await?,
		orders: Transaction::find()
			.filter(purchases_of(id))
			.count(db)
			.await?,
		invites: invite_count(db, id).await?,
		event_claims: EventClaim::find()
			.filter(event_claim::Column::UserId.eq(id))
			.count(db)
			.await?,
	};

	let playtime = DailyPlaytime::find()
		.select_only()
		.column_as(
			Expr::col(daily_playtime::Column::TotalSeconds)
				.sum()
				.cast_as(Alias::new("bigint")),
			"seconds",
		)
		.column_as(
			Expr::col(daily_playtime::Column::SessionCount)
				.sum()
				.cast_as(Alias::new("bigint")),
			"sessions",
		)
		.filter(daily_playtime::Column::PlayerId.eq(id))
		.into_model::<Playtime>()
		.one(db)
		.await?
		.unwrap_or_default();

	let lifetime_spend = if permissions::has(granted, perm::VIEW_REVENUE) {
		Some(lifetime_spend(&state, id).await?)
	} else {
		None
	};

	let online = state
		.realtime
		.player_runtime
		.read()
		.await
		.get(&uuid)
		.is_some_and(|runtime| runtime.live);

	Ok(Json(PlayerSummary {
		uuid,
		username: player.username,
		created_at: player.created_at,
		first_login_at: player.first_login_at,
		blacklisted: player.blacklisted,
		status_override: player.status_override,
		refund_count: player.refund_count,
		chargeback_count: player.chargeback_count,
		invite_code: player.invite_code,
		roles: roles.into_iter().map(RoleInfo::from).collect(),
		online,
		last_login_day,
		last_login_at,
		last_seen_at,
		geo: geo.map(|row| Geo {
			country: row.country,
			first_seen_at: row.first_seen_at,
			last_seen_at: row.last_seen_at,
		}),
		client: client.map(|row| ClientInfo {
			client_version: row.client_version,
			minecraft_version: row.minecraft_version,
			loader: row.loader,
			os: row.os,
			os_version: row.os_version,
			java_version: row.java_version,
			first_seen_at: row.first_seen_at,
			last_seen_at: row.last_seen_at,
		}),
		linked_accounts: linked_accounts
			.into_iter()
			.map(|row| LinkedAccountView {
				provider: row.provider,
				provider_user_id: row.provider_user_id,
				username: row.username,
				linked_at: row.linked_at,
			})
			.collect(),
		counts,
		playtime_seconds: playtime.seconds.unwrap_or_default(),
		session_count: playtime.sessions.unwrap_or_default(),
		lifetime_spend,
	}))
}

async fn lifetime_spend(state: &ApiState, player_id: i32) -> Result<Vec<Spend>, AdminPlayerError> {
	// The payer is the buyer, or the recipient when nobody else paid.
	let paid_by = Condition::any()
		.add(transaction::Column::Buyer.eq(player_id))
		.add(
			Condition::all()
				.add(transaction::Column::Buyer.is_null())
				.add(transaction::Column::PlayerId.eq(player_id)),
		);
	Ok(Transaction::find()
		.select_only()
		.column(transaction::Column::Currency)
		.column_as(
			Expr::expr(Func::sum(
				Expr::col(transaction::Column::AmountMinor)
					.sub(Expr::col(transaction::Column::RefundedMinor)),
			))
			.cast_as(Alias::new("bigint")),
			"amount_minor",
		)
		.filter(purchases_of(player_id))
		.filter(paid_by)
		.filter(transaction::Column::Status.is_in([
			TransactionStatus::Completed,
			TransactionStatus::PartiallyRefunded,
			TransactionStatus::Refunded,
		]))
		.filter(transaction::Column::ChargedBackAt.is_null())
		.filter(transaction::Column::AmountMinor.is_not_null())
		.filter(transaction::Column::Currency.is_not_null())
		.group_by(transaction::Column::Currency)
		.order_by_asc(transaction::Column::Currency)
		.into_model::<Spend>()
		.all(&state.database)
		.await?)
}
