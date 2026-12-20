use std::str::FromStr;

use chrono::{DateTime, Days, NaiveDate, Utc};
use entities::{
	cosmetic, cosmetic_ownership_event, daily_login, daily_playtime, monthly_active_login,
	ownership_grant, player_client_daily, player_client_info, player_geo,
	prelude::*,
	sea_orm_active_enums::{OwnershipEventKind, TransactionProvider, TransactionStatus},
	transaction, user,
};
use sea_orm::{
	ActiveValue, DbErr, EntityTrait, JoinType, QueryFilter, QuerySelect, RelationTrait,
	Set, Statement,
	prelude::*,
	sea_query::{Alias, Expr, Func, OnConflict, SimpleExpr},
};
use uuid::Uuid;

use crate::{paynow::models::Order, utils::time::current_utc_month};

pub(crate) trait DatabaseUserExt {
	/// Gets a [user::Model] given a specific Minecraft UUID, or else inserts a
	/// new user into the database.
	async fn get_or_create(
		db: &impl ConnectionTrait,
		minecraft_uuid: Uuid,
	) -> Result<user::Model, DbErr>;

	async fn set_username(
		db: &impl ConnectionTrait,
		player_id: i32,
		username: &str,
	) -> Result<(), DbErr>;
}

/// What the storefront reported for an order, in the currency's minor units.
#[derive(Debug, Default, Clone)]
pub(crate) struct OrderCharge {
	pub amount_minor: Option<i64>,
	pub currency: Option<String>,
	pub discount_minor: Option<i64>,
	pub subtotal_minor: Option<i64>,
	pub tax_minor: Option<i64>,
	pub tax_inclusive: Option<bool>,
	pub billing_email: Option<String>,
	pub billing_name: Option<String>,
	pub billing_country: Option<String>,
	pub applied_coupons: Option<serde_json::Value>,
	pub ordered_at: Option<DateTime<Utc>>,
	pub completed_at: Option<DateTime<Utc>>,
}

impl OrderCharge {
	pub(crate) fn apply(self, model: &mut transaction::ActiveModel) {
		model.amount_minor = Set(self.amount_minor);
		model.currency = Set(self.currency);
		model.discount_minor = Set(self.discount_minor);
		model.subtotal_minor = Set(self.subtotal_minor);
		model.tax_minor = Set(self.tax_minor);
		model.tax_inclusive = Set(self.tax_inclusive);
		model.billing_email = Set(self.billing_email);
		model.billing_name = Set(self.billing_name);
		model.billing_country = Set(self.billing_country);
		model.applied_coupons = Set(self.applied_coupons);
		model.ordered_at = Set(self.ordered_at.map(|at| at.fixed_offset()));
		model.completed_at = Set(self.completed_at.map(|at| at.fixed_offset()));
	}
}

impl From<&Order> for OrderCharge {
	fn from(order: &Order) -> Self {
		OrderCharge {
			amount_minor: Some(order.total_amount),
			currency: order.currency.clone(),
			discount_minor: Some(order.discount_amount),
			subtotal_minor: order.subtotal_amount,
			tax_minor: order.tax_amount,
			tax_inclusive: order.tax_inclusive,
			billing_email: non_empty(order.billing_email.as_deref()),
			billing_name: non_empty(order.billing_name.as_deref()),
			billing_country: non_empty(order.billing_address_country.as_deref()),
			applied_coupons: serde_json::to_value(&order.applied_coupons).ok(),
			ordered_at: parse_time(order.created_at.as_deref()),
			completed_at: parse_time(order.completed_at.as_deref()),
		}
	}
}

fn non_empty(value: Option<&str>) -> Option<String> {
	value
		.map(str::trim)
		.filter(|value| !value.is_empty())
		.map(str::to_owned)
}

/// Lenient, so a malformed timestamp cannot fail a webhook.
pub(crate) fn parse_time<T: FromStr>(value: Option<&str>) -> Option<T> {
	value?.parse().ok()
}

pub(crate) trait DatabaseTransactionExt {
	#[expect(clippy::too_many_arguments, reason = "one column each")]
	async fn get_or_create_order(
		db: &impl ConnectionTrait,
		provider: TransactionProvider,
		player_id: i32,
		buyer_id: Option<i32>,
		order_id: &str,
		raw_metadata: serde_json::Value,
		charged: OrderCharge,
		referral_code: Option<String>,
	) -> Result<transaction::Model, DbErr>;
}

impl DatabaseUserExt for User {
	async fn get_or_create(
		db: &impl ConnectionTrait,
		minecraft_uuid: Uuid,
	) -> Result<user::Model, DbErr> {
		let existing = User::find()
			.filter(user::Column::MinecraftUuid.eq(minecraft_uuid))
			.one(db)
			.await?;

		Ok(match existing {
			Some(model) => model,
			None => {
				User::insert(user::ActiveModel {
					minecraft_uuid: ActiveValue::Set(minecraft_uuid),
					..Default::default()
				})
				// Somebody else may have created them since the lookup.
				.on_conflict(
					OnConflict::column(user::Column::MinecraftUuid)
						.update_column(user::Column::MinecraftUuid)
						.to_owned(),
				)
				.exec_with_returning(db)
				.await?
			}
		})
	}

	async fn set_username(
		db: &impl ConnectionTrait,
		player_id: i32,
		username: &str,
	) -> Result<(), DbErr> {
		User::update_many()
			.col_expr(user::Column::Username, Expr::value(username.to_string()))
			.filter(user::Column::Id.eq(player_id))
			.filter(
				user::Column::Username
					.ne(username)
					.or(user::Column::Username.is_null()),
			)
			.exec(db)
			.await?;
		Ok(())
	}
}

impl DatabaseTransactionExt for Transaction {
	async fn get_or_create_order(
		db: &impl ConnectionTrait,
		provider: TransactionProvider,
		player_id: i32,
		buyer_id: Option<i32>,
		order_id: &str,
		raw_metadata: serde_json::Value,
		charged: OrderCharge,
		referral_code: Option<String>,
	) -> Result<transaction::Model, DbErr> {
		// Insert first rather than find-then-insert: two deliveries for the
		// same order can both miss the find.
		let mut insert = transaction::ActiveModel {
			player_id: ActiveValue::Set(player_id),
			provider: ActiveValue::Set(provider.clone()),
			provider_transaction_id: ActiveValue::Set(Some(order_id.to_string())),
			status: ActiveValue::Set(TransactionStatus::Completed),
			buyer: ActiveValue::Set(buyer_id),
			raw_metadata: ActiveValue::Set(raw_metadata),
			referral_code: ActiveValue::Set(referral_code.clone()),
			..Default::default()
		};
		charged.clone().apply(&mut insert);

		Transaction::insert(insert)
		.on_conflict(
			OnConflict::column(transaction::Column::ProviderTransactionId)
				.do_nothing()
				.to_owned(),
		)
		.do_nothing()
		.exec_without_returning(db)
		.await?;

		let existing = Transaction::find()
			.filter(transaction::Column::Provider.eq(provider))
			.filter(transaction::Column::ProviderTransactionId.eq(order_id))
			.one(db)
			.await?
			.ok_or_else(|| {
				DbErr::RecordNotFound(format!("transaction for order {order_id}"))
			})?;

		// A refund arriving first creates the row with no amount.
		if existing.amount_minor.is_some() || charged.amount_minor.is_none() {
			return Ok(existing);
		}

		let mut update: transaction::ActiveModel = existing.into();
		charged.apply(&mut update);
		update.referral_code = Set(referral_code);

		update.update(db).await
	}
}

/// Not `created_at`: gifts, role grants and lookups create players who have
/// never logged in.
pub(crate) async fn record_first_login(
	db: &impl ConnectionTrait,
	player: &user::Model,
) -> Result<(), DbErr> {
	if player.first_login_at.is_some() {
		return Ok(());
	}

	User::update_many()
		.col_expr(user::Column::FirstLoginAt, Expr::current_timestamp().into())
		.filter(user::Column::Id.eq(player.id))
		.filter(user::Column::FirstLoginAt.is_null())
		.exec(db)
		.await?;
	Ok(())
}

pub(crate) async fn record_monthly_active_login(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<(), DbErr> {
	MonthlyActiveLogin::insert(monthly_active_login::ActiveModel {
		player_id: Set(player_id),
		month: Set(current_utc_month()),
		first_login_at: ActiveValue::NotSet,
		last_login_at: ActiveValue::NotSet,
		login_count: Set(1),
	})
	.on_conflict(
		OnConflict::columns([
			monthly_active_login::Column::PlayerId,
			monthly_active_login::Column::Month,
		])
		.value(
			monthly_active_login::Column::LastLoginAt,
			Expr::current_timestamp(),
		)
		.value(
			monthly_active_login::Column::LoginCount,
			Expr::col((
				monthly_active_login::Entity,
				monthly_active_login::Column::LoginCount,
			))
			.add(1),
		)
		.to_owned(),
	)
	.exec_without_returning(db)
	.await?;

	Ok(())
}

pub(crate) async fn record_daily_login(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<(), DbErr> {
	DailyLogin::insert(daily_login::ActiveModel {
		player_id: Set(player_id),
		day: Set(Utc::now().date_naive()),
	})
	.on_conflict(
		OnConflict::columns([daily_login::Column::PlayerId, daily_login::Column::Day])
			.do_nothing()
			.to_owned(),
	)
	.exec_without_returning(db)
	.await?;

	Ok(())
}

/// `player_id` of every player whose first login falls in `[start, end)`.
/// Lookups, gifts and grants create users too, so `user.created_at`
/// overcounts real players and misdates their start.
pub(crate) fn first_logins(
	start: Option<DateTimeWithTimeZone>,
	end: Option<DateTimeWithTimeZone>,
) -> Select<User> {
	let mut query = User::find()
		.select_only()
		.column_as(user::Column::Id, "player_id")
		.filter(user::Column::FirstLoginAt.is_not_null());
	if let Some(start) = start {
		query = query.filter(user::Column::FirstLoginAt.gte(start));
	}
	if let Some(end) = end {
		query = query.filter(user::Column::FirstLoginAt.lt(end));
	}
	query
}

pub(crate) async fn count_first_logins(
	db: &impl ConnectionTrait,
	start: Option<DateTimeWithTimeZone>,
	end: Option<DateTimeWithTimeZone>,
) -> Result<u64, DbErr> {
	first_logins(start, end).count(db).await
}

/// Days before the last one in a monthly active window, so 30 in all.
pub(crate) const MONTHLY_WINDOW: u64 = 29;

/// Transactions that are purchases rather than grants or event rewards.
pub(crate) const PURCHASE_PROVIDERS: [TransactionProvider; 3] = [
	TransactionProvider::Stripe,
	TransactionProvider::Paynow,
	TransactionProvider::Polyfrost,
];

/// Statuses of a transaction that went through, refunded or not.
pub(crate) const SALE_STATUSES: [TransactionStatus; 4] = [
	TransactionStatus::Completed,
	TransactionStatus::Refunded,
	TransactionStatus::PartiallyRefunded,
	TransactionStatus::Chargeback,
];

/// `player_id` of every player with playtime on a day in `[from, to]`.
pub(crate) fn active_players(
	from: Option<NaiveDate>,
	to: Option<NaiveDate>,
) -> Select<DailyPlaytime> {
	let mut query = DailyPlaytime::find()
		.filter(daily_playtime::Column::TotalSeconds.gt(0))
		.select_only()
		.column(daily_playtime::Column::PlayerId)
		.group_by(daily_playtime::Column::PlayerId);
	if let Some(from) = from {
		query = query.filter(daily_playtime::Column::Day.gte(from));
	}
	if let Some(to) = to {
		query = query.filter(daily_playtime::Column::Day.lte(to));
	}
	query
}

/// What an owned cosmetic counts as: its variant group, else itself. Ids are
/// positive, so negating keeps the two apart. Needs `cosmetic` joined.
pub(crate) fn owned_cosmetic_key() -> SimpleExpr {
	Func::coalesce([
		Expr::col((cosmetic::Entity, cosmetic::Column::GroupId)).into(),
		Expr::col((cosmetic::Entity, cosmetic::Column::Id)).mul(-1),
	])
	.into()
}

/// Distinct (player, [owned_cosmetic_key]) pairs, for a select joined to `cosmetic`.
pub(crate) fn acquired_count() -> SimpleExpr {
	Expr::expr(Func::count_distinct(Expr::tuple([
		Expr::col((ownership_grant::Entity, ownership_grant::Column::PlayerId)).into(),
		owned_cosmetic_key(),
	])))
	.into()
}

/// Distinct (player, [owned_cosmetic_key]) pairs granted, so a group's variants
/// count once. Grants are kept after a refund, so a sale stays counted.
pub(crate) async fn count_acquired(
	db: &impl ConnectionTrait,
	select: Select<OwnershipGrant>,
) -> Result<i64, DbErr> {
	let count = select
		.join(JoinType::InnerJoin, ownership_grant::Relation::Cosmetic.def())
		.select_only()
		.column_as(acquired_count(), "count")
		.into_tuple::<i64>()
		.one(db)
		.await?;

	Ok(count.unwrap_or_default())
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ClientInfo {
	pub client_version: Option<String>,
	pub minecraft_version: Option<String>,
	pub loader: Option<String>,
	pub os: Option<String>,
	pub os_version: Option<String>,
	pub java_version: Option<String>,
}

impl ClientInfo {
	pub(crate) fn is_empty(&self) -> bool {
		self.client_version.is_none()
			&& self.minecraft_version.is_none()
			&& self.loader.is_none()
			&& self.os.is_none()
			&& self.os_version.is_none()
			&& self.java_version.is_none()
	}
}

pub(crate) async fn record_client_info(
	db: &impl ConnectionTrait,
	player_id: i32,
	info: ClientInfo,
) -> Result<(), DbErr> {
	if info.is_empty() {
		return Ok(());
	}

	PlayerClientInfo::insert(player_client_info::ActiveModel {
		player_id: Set(player_id),
		client_version: Set(info.client_version),
		minecraft_version: Set(info.minecraft_version),
		loader: Set(info.loader),
		os: Set(info.os),
		os_version: Set(info.os_version),
		java_version: Set(info.java_version),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(player_client_info::Column::PlayerId)
			.update_columns([
				player_client_info::Column::ClientVersion,
				player_client_info::Column::MinecraftVersion,
				player_client_info::Column::Loader,
				player_client_info::Column::Os,
				player_client_info::Column::OsVersion,
				player_client_info::Column::JavaVersion,
			])
			.value(
				player_client_info::Column::LastSeenAt,
				Expr::current_timestamp(),
			)
			.to_owned(),
	)
	.exec_without_returning(db)
	.await?;

	Ok(())
}

pub(crate) async fn record_player_geo(
	db: &impl ConnectionTrait,
	player_id: i32,
	country: &str,
) -> Result<(), DbErr> {
	PlayerGeo::insert(player_geo::ActiveModel {
		player_id: Set(player_id),
		country: Set(country.to_owned()),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(player_geo::Column::PlayerId)
			.update_column(player_geo::Column::Country)
			.value(player_geo::Column::LastSeenAt, Expr::current_timestamp())
			.to_owned(),
	)
	.exec_without_returning(db)
	.await?;

	Ok(())
}

/// What the player ran today, so past days keep the client they were played on.
pub(crate) async fn record_client_day(
	db: &impl ConnectionTrait,
	player_id: i32,
	info: &ClientInfo,
	country: Option<&str>,
) -> Result<(), DbErr> {
	if info.is_empty() {
		return Ok(());
	}

	PlayerClientDaily::insert(player_client_daily::ActiveModel {
		player_id: Set(player_id),
		day: Set(Utc::now().date_naive()),
		client_version: Set(info.client_version.clone()),
		minecraft_version: Set(info.minecraft_version.clone()),
		loader: Set(info.loader.clone()),
		os: Set(info.os.clone()),
		country: Set(country.map(str::to_owned)),
	})
	.on_conflict(
		OnConflict::columns([
			player_client_daily::Column::PlayerId,
			player_client_daily::Column::Day,
		])
		.update_columns([
			player_client_daily::Column::ClientVersion,
			player_client_daily::Column::MinecraftVersion,
			player_client_daily::Column::Loader,
			player_client_daily::Column::Os,
		])
		.value(
			player_client_daily::Column::Country,
			Func::coalesce([
				Expr::col((Alias::new("excluded"), player_client_daily::Column::Country))
					.into(),
				Expr::col((
					player_client_daily::Entity,
					player_client_daily::Column::Country,
				))
				.into(),
			]),
		)
		.to_owned(),
	)
	.exec_without_returning(db)
	.await?;

	Ok(())
}

#[expect(clippy::too_many_arguments, reason = "one column each")]
pub(crate) async fn record_ownership_events(
	db: &impl ConnectionTrait,
	player_id: i32,
	cosmetic_ids: &[i32],
	kind: OwnershipEventKind,
	provider: TransactionProvider,
	transaction_id: Option<i32>,
	transaction_line_id: Option<i64>,
	expires_at: Option<DateTimeWithTimeZone>,
) -> Result<(), DbErr> {
	if cosmetic_ids.is_empty() {
		return Ok(());
	}

	CosmeticOwnershipEvent::insert_many(cosmetic_ids.iter().map(|&cosmetic_id| {
		cosmetic_ownership_event::ActiveModel {
			player_id: Set(player_id),
			cosmetic_id: Set(cosmetic_id),
			kind: Set(kind.clone()),
			provider: Set(provider.clone()),
			transaction_id: Set(transaction_id),
			transaction_line_id: Set(transaction_line_id),
			expires_at: Set(expires_at),
			..Default::default()
		}
	}))
	.exec_without_returning(db)
	.await?;

	Ok(())
}

/// Splits each `[from, to)` window at UTC midnight and sums the seconds falling
/// on each day, merging windows that land on the same `(player_id, day)`.
pub(crate) fn coalesce_playtime_windows(
	windows: &[(i32, DateTime<Utc>, DateTime<Utc>)],
) -> Vec<(i32, NaiveDate, i64)> {
	let mut totals: std::collections::HashMap<(i32, NaiveDate), i64> =
		std::collections::HashMap::new();

	for &(player_id, from, to) in windows {
		let mut cursor = from;
		while cursor < to {
			let day = cursor.date_naive();
			let next_midnight = (day + Days::new(1))
				.and_hms_opt(0, 0, 0)
				.expect("midnight is a valid time")
				.and_utc();
			let segment_end = next_midnight.min(to);

			*totals.entry((player_id, day)).or_default() +=
				(segment_end - cursor).num_seconds().max(0);
			cursor = segment_end;
		}
	}

	let mut buckets: Vec<(i32, NaiveDate, i64)> = totals
		.into_iter()
		.map(|((player_id, day), seconds)| (player_id, day, seconds))
		.collect();

	// Deterministic order keeps the row locks in a consistent sequence.
	buckets.sort_unstable();

	buckets
}

/// Commits every pending playtime window in one statement.
pub(crate) async fn flush_playtime_windows(
	db: &impl ConnectionTrait,
	windows: &[(i32, DateTime<Utc>, DateTime<Utc>)],
) -> Result<(), DbErr> {
	let buckets = coalesce_playtime_windows(windows);
	if buckets.is_empty() {
		return Ok(());
	}

	let (players, days, seconds): (Vec<i32>, Vec<NaiveDate>, Vec<i64>) =
		buckets.into_iter().collect();

	// Arrays, as a row of binds per player runs into Postgres' 65,535 limit.
	// Only the `end_session` path may bump `session_count`.
	db.execute(Statement::from_sql_and_values(
		db.get_database_backend(),
		"INSERT INTO daily_playtime (player_id, day, total_seconds, session_count) \
		 SELECT player_id, day, seconds, 0 FROM unnest($1::int4[], $2::date[], $3::int8[]) \
		 AS bucket(player_id, day, seconds) ON CONFLICT (player_id, day) DO UPDATE SET \
		 total_seconds = daily_playtime.total_seconds + excluded.total_seconds",
		[players.into(), days.into(), seconds.into()],
	))
	.await?;

	Ok(())
}

pub(crate) async fn accrue_playtime(
	db: &impl ConnectionTrait,
	player_id: i32,
	from: DateTime<Utc>,
	to: DateTime<Utc>,
	end_session: bool,
) -> Result<(), DbErr> {
	let mut cursor = from;
	while cursor < to {
		let day = cursor.date_naive();
		let next_midnight = (day + Days::new(1))
			.and_hms_opt(0, 0, 0)
			.expect("midnight is a valid time")
			.and_utc();
		let segment_end = next_midnight.min(to);
		let seconds = (segment_end - cursor).num_seconds().max(0);
		let is_final = segment_end >= to;
		upsert_daily_playtime(db, player_id, day, seconds, end_session && is_final)
			.await?;
		cursor = segment_end;
	}

	if end_session && from >= to {
		upsert_daily_playtime(db, player_id, to.date_naive(), 0, true).await?;
	}

	Ok(())
}

async fn upsert_daily_playtime(
	db: &impl ConnectionTrait,
	player_id: i32,
	day: NaiveDate,
	seconds: i64,
	increment_session: bool,
) -> Result<(), DbErr> {
	let session_delta = i32::from(increment_session);

	DailyPlaytime::insert(daily_playtime::ActiveModel {
		player_id: Set(player_id),
		day: Set(day),
		total_seconds: Set(seconds),
		session_count: Set(session_delta),
	})
	.on_conflict(
		OnConflict::columns([
			daily_playtime::Column::PlayerId,
			daily_playtime::Column::Day,
		])
		.value(
			daily_playtime::Column::TotalSeconds,
			Expr::col((daily_playtime::Entity, daily_playtime::Column::TotalSeconds))
				.add(seconds),
		)
		.value(
			daily_playtime::Column::SessionCount,
			Expr::col((daily_playtime::Entity, daily_playtime::Column::SessionCount))
				.add(session_delta),
		)
		.to_owned(),
	)
	.exec_without_returning(db)
	.await?;

	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn blank_and_malformed_order_details_are_dropped() {
		let order: Order = serde_json::from_value(serde_json::json!({
			"id": "1",
			"status": "completed",
			"billing_name": " ",
			"created_at": "2026-11-01T10:00:00Z",
			"completed_at": "not a date",
			"applied_coupons": [{ "coupon_id": "c1", "usage_amount": 100 }],
		}))
		.expect("webhook order parses");

		let charge = OrderCharge::from(&order);
		assert_eq!(charge.billing_name, None);
		assert!(charge.ordered_at.is_some());
		assert_eq!(charge.completed_at, None);
		assert_eq!(
			charge.applied_coupons,
			Some(serde_json::json!([{ "coupon_id": "c1", "usage_amount": 100 }]))
		);
	}
}
