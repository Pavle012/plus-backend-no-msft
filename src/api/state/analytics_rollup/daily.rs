use std::collections::HashMap;

use chrono::{Days, NaiveDate, Utc};
use entities::{
	analytics_daily, blocks, daily_login, daily_playtime, game_sessions, group_messages,
	ownership_grant,
	prelude::*,
	relationship_requests, relationships,
	sea_orm_active_enums::{
		RelationshipRequestStatus, SessionInviteStatus, TransactionProvider,
		TransactionStatus,
	},
	session_invites, tracked_link_hits, transaction, transaction_line,
};
use sea_orm::{
	ActiveValue, ColumnTrait as _, DatabaseTransaction, DbErr, EntityTrait, JoinType,
	FromQueryResult, PaginatorTrait as _, QueryFilter as _, QuerySelect as _,
	QueryTrait as _, RelationTrait as _, Select,
	prelude::{DateTimeWithTimeZone, Json},
	sea_query::{Alias, Expr, Func},
};

use serde_json::to_value;

use crate::database::{
	MONTHLY_WINDOW, PURCHASE_PROVIDERS, SALE_STATUSES, acquired_count, active_players, count_acquired, count_first_logins, first_logins,
};

use super::{CountValue, count_in_day, day_bounds};

const WEEKLY_WINDOW: u64 = 6;

#[derive(Debug, Default, FromQueryResult)]
struct PlaytimeTotals {
	seconds: Option<i64>,
	sessions: Option<i64>,
}

/// Overwritten on conflict, so a re-run replaces rather than accumulates.
pub(super) fn rolled_up_columns() -> [analytics_daily::Column; 34] {
	use analytics_daily::Column as C;

	[
		C::ComputedAt,
		C::Dau,
		C::Wau,
		C::Mau,
		C::NewUsers,
		C::ReturningUsers,
		C::TotalUsers,
		C::PlaytimeSeconds,
		C::Sessions,
		C::CosmeticsAcquired,
		C::CosmeticsAcquiredPaid,
		C::CosmeticsAcquiredFree,
		C::CosmeticsAcquiredGranted,
		C::CosmeticsAcquiredByProvider,
		C::TransactionsCompleted,
		C::TransactionsRefunded,
		C::GiftTransactions,
		C::FriendRequestsSent,
		C::FriendRequestsAccepted,
		C::FriendshipsCreated,
		C::BlocksCreated,
		C::MessagesSent,
		C::GameSessionsCreated,
		C::SessionInvitesSent,
		C::SessionInvitesAccepted,
		C::TrackedLinkHits,
		C::GrossRevenueMinor,
		C::RefundAmountMinor,
		C::DiscountAmountMinor,
		C::PayingUsers,
		C::ChargebackAmountMinor,
		C::TransactionsChargedBack,
		C::TransactionsPartiallyRefunded,
		C::Logins,
	]
}

pub(super) async fn collect_day(
	txn: &DatabaseTransaction,
	day: NaiveDate,
	sessions_started: i32,
	full: bool,
) -> Result<analytics_daily::ActiveModel, DbErr> {
	let bounds = day_bounds(day);
	let (day_start, day_end) = bounds;
	let playtime = playtime_totals(txn, day).await?;
	let (paid_cosmetics, free_cosmetics) = paid_acquisitions(txn, bounds).await?;
	let (wau, mau) = trailing_active(txn, day, full).await?;

	Ok(analytics_daily::ActiveModel {
		day: ActiveValue::Set(day),
		computed_at: ActiveValue::Set(Utc::now().into()),

		dau: ActiveValue::Set(count_active(txn, day, day).await?),
		wau: ActiveValue::Set(wau),
		mau: ActiveValue::Set(mau),
		logins: ActiveValue::Set(
			DailyLogin::find()
				.filter(daily_login::Column::Day.eq(day))
				.count(txn)
				.await?
				.try_into()
				.unwrap_or(i32::MAX),
		),
		new_users: ActiveValue::Set(
			count_first_logins(txn, Some(day_start), Some(day_end))
				.await?
				.try_into()
				.unwrap_or(i32::MAX),
		),
		returning_users: ActiveValue::Set(returning_players(txn, day, day_start).await?),
		total_users: ActiveValue::Set(
			count_first_logins(txn, None, Some(day_end))
				.await?
				.try_into()
				.unwrap_or(i32::MAX),
		),
		playtime_seconds: ActiveValue::Set(playtime.seconds.unwrap_or_default()),
		// `play_session` only exists from 2026-08-15; before that a day with
		// none falls back to the counter kept alongside playtime.
		sessions: ActiveValue::Set(if sessions_started > 0 {
			sessions_started
		} else {
			playtime
				.sessions
				.unwrap_or_default()
				.try_into()
				.unwrap_or(i32::MAX)
		}),

		cosmetics_acquired: ActiveValue::Set(
			acquired_in_day(txn, OwnershipGrant::find(), bounds).await?,
		),
		cosmetics_acquired_paid: ActiveValue::Set(paid_cosmetics),
		cosmetics_acquired_by_provider: ActiveValue::Set(acquired_by_provider(txn, bounds).await?),
		cosmetics_acquired_free: ActiveValue::Set(free_cosmetics),
		cosmetics_acquired_granted: ActiveValue::Set(
			acquired_in_day(
				txn,
				OwnershipGrant::find().filter(
					ownership_grant::Column::Provider.eq(TransactionProvider::AdminGrant),
				),
				bounds,
			)
			.await?,
		),
		transactions_completed: ActiveValue::Set(
			sales_on_day(bounds)
				.count(txn)
				.await?
				.try_into()
				.unwrap_or(i32::MAX),
		),
		// Booked on the day of the refund, like `refund_amount_minor`: a sale's
		// own day is final before most refunds arrive.
		transactions_refunded: ActiveValue::Set(
			refunds_on_day(bounds)
				.filter(
					Expr::col(transaction::Column::RefundedMinor)
						.gte(Expr::col(transaction::Column::AmountMinor)),
				)
				.count(txn)
				.await?
				.try_into()
				.unwrap_or(i32::MAX),
		),
		gift_transactions: ActiveValue::Set(
			sales_on_day(bounds)
				.filter(transaction::Column::Buyer.is_not_null())
				.count(txn)
				.await?
				.try_into()
				.unwrap_or(i32::MAX),
		),

		friend_requests_sent: ActiveValue::Set(
			count_in_day(
				txn,
				RelationshipRequests::find(),
				relationship_requests::Column::CreatedAt,
				bounds,
			)
			.await?,
		),
		// Booked on the day it was answered, not the day it was sent.
		friend_requests_accepted: ActiveValue::Set(
			count_in_day(
				txn,
				RelationshipRequests::find().filter(
					relationship_requests::Column::Status
						.eq(RelationshipRequestStatus::Accepted),
				),
				relationship_requests::Column::RespondedAt,
				bounds,
			)
			.await?,
		),
		friendships_created: ActiveValue::Set(
			count_in_day(
				txn,
				Relationships::find(),
				relationships::Column::CreatedAt,
				bounds,
			)
			.await?,
		),
		blocks_created: ActiveValue::Set(
			count_in_day(txn, Blocks::find(), blocks::Column::CreatedAt, bounds).await?,
		),
		messages_sent: ActiveValue::Set(
			count_in_day(
				txn,
				GroupMessages::find().filter(group_messages::Column::DeletedAt.is_null()),
				group_messages::Column::SentAt,
				bounds,
			)
			.await?,
		),
		game_sessions_created: ActiveValue::Set(
			count_in_day(
				txn,
				GameSessions::find(),
				game_sessions::Column::CreatedAt,
				bounds,
			)
			.await?,
		),
		session_invites_sent: ActiveValue::Set(
			count_in_day(
				txn,
				SessionInvites::find(),
				session_invites::Column::CreatedAt,
				bounds,
			)
			.await?,
		),
		session_invites_accepted: ActiveValue::Set(
			count_in_day(
				txn,
				SessionInvites::find().filter(
					session_invites::Column::Status.eq(SessionInviteStatus::Accepted),
				),
				session_invites::Column::RespondedAt,
				bounds,
			)
			.await?,
		),
		gross_revenue_minor: ActiveValue::Set(
			minor_sum(txn, sales_on_day(bounds), transaction::Column::AmountMinor)
				.await?,
		),
		// The refunded amount, not the order total: a partial refund must not
		// book the whole sale as returned.
		refund_amount_minor: ActiveValue::Set(
			minor_sum(
				txn,
				refunds_on_day(bounds),
				transaction::Column::RefundedMinor,
			)
			.await?,
		),
		// Net of anything already refunded, so a partial refund followed by a
		// dispute is not subtracted twice.
		chargeback_amount_minor: ActiveValue::Set(
			sum_expr(
				txn,
				chargebacks_on_day(bounds),
				Expr::col(transaction::Column::AmountMinor)
					.sub(Expr::col(transaction::Column::RefundedMinor)),
			)
			.await?,
		),
		transactions_charged_back: ActiveValue::Set(
			chargebacks_on_day(bounds)
				.count(txn)
				.await?
				.try_into()
				.unwrap_or(i32::MAX),
		),
		transactions_partially_refunded: ActiveValue::Set(
			count_in_day(
				txn,
				refunds_on_day(bounds).filter(
					Expr::col(transaction::Column::RefundedMinor)
						.lt(Expr::col(transaction::Column::AmountMinor)),
				),
				transaction::Column::RefundedAt,
				bounds,
			)
			.await?,
		),
		discount_amount_minor: ActiveValue::Set(
			minor_sum(
				txn,
				sales_on_day(bounds),
				transaction::Column::DiscountMinor,
			)
			.await?,
		),
		paying_users: ActiveValue::Set(
			paying_users(
				txn,
				sales_on_day(bounds).filter(transaction::Column::AmountMinor.gt(0)),
			)
			.await?,
		),
		tracked_link_hits: ActiveValue::Set(
			count_in_day(
				txn,
				TrackedLinkHits::find(),
				tracked_link_hits::Column::CreatedAt,
				bounds,
			)
			.await?,
		),
	})
}

/// Splits the day's purchases into paid and free, a free one being something
/// like a fully discounted basket.
async fn paid_acquisitions(
	txn: &DatabaseTransaction,
	bounds: (DateTimeWithTimeZone, DateTimeWithTimeZone),
) -> Result<(i32, i32), DbErr> {
	let purchased = OwnershipGrant::find()
		.filter(ownership_grant::Column::Provider.is_in(PURCHASE_PROVIDERS));

	let total = acquired_in_day(txn, purchased.clone(), bounds).await?;

	// Priced from its own line where one exists, falling back to the order
	// total for rows that predate lines. No amount at all counts as free.
	let paid = acquired_in_day(
		txn,
		purchased
			.join(JoinType::LeftJoin, ownership_grant::Relation::Transaction.def())
			.join(JoinType::LeftJoin, ownership_grant::Relation::TransactionLine.def())
			.filter(
				Expr::expr(Func::coalesce([
					Expr::col((
						transaction_line::Entity,
						transaction_line::Column::TotalMinor,
					))
					.into(),
					Expr::col((transaction::Entity, transaction::Column::AmountMinor))
						.into(),
					Expr::value(0i64),
				]))
				.gt(0),
			),
		bounds,
	)
	.await?;

	Ok((paid, total - paid))
}

/// `{provider: count}`, counted like `count_acquired`.
async fn acquired_by_provider(
	txn: &DatabaseTransaction,
	(start, end): (DateTimeWithTimeZone, DateTimeWithTimeZone),
) -> Result<Json, DbErr> {
	let counts: HashMap<TransactionProvider, i64> = OwnershipGrant::find()
		.filter(ownership_grant::Column::GrantedAt.gte(start))
		.filter(ownership_grant::Column::GrantedAt.lt(end))
		.join(JoinType::InnerJoin, ownership_grant::Relation::Cosmetic.def())
		.select_only()
		.column(ownership_grant::Column::Provider)
		.column_as(acquired_count(), "count")
		.group_by(ownership_grant::Column::Provider)
		.into_tuple::<(TransactionProvider, i64)>()
		.all(txn)
		.await?
		.into_iter()
		.collect();

	to_value(counts).map_err(|error| DbErr::Json(error.to_string()))
}

async fn acquired_in_day(
	txn: &DatabaseTransaction,
	select: Select<OwnershipGrant>,
	(start, end): (DateTimeWithTimeZone, DateTimeWithTimeZone),
) -> Result<i32, DbErr> {
	let count = count_acquired(
		txn,
		select
			.filter(ownership_grant::Column::GrantedAt.gte(start))
			.filter(ownership_grant::Column::GrantedAt.lt(end)),
	)
	.await?;

	Ok(count.try_into().unwrap_or(i32::MAX))
}

#[derive(Debug, Default, FromQueryResult)]
struct MoneyTotal {
	total: Option<i64>,
}

/// Orders only: admin grants and event rewards also write transactions.
fn sales_on_day(
	(start, end): (DateTimeWithTimeZone, DateTimeWithTimeZone),
) -> Select<Transaction> {
	Transaction::find()
		.filter(transaction::Column::CreatedAt.gte(start))
		.filter(transaction::Column::CreatedAt.lt(end))
		.filter(transaction::Column::Status.is_in(SALE_STATUSES))
		.filter(transaction::Column::Provider.is_in(PURCHASE_PROVIDERS))
}

/// Matched on the refund, not the row's current status: a later chargeback
/// moves the status on, and the money still went back.
fn refunds_on_day(
	(start, end): (DateTimeWithTimeZone, DateTimeWithTimeZone),
) -> Select<Transaction> {
	Transaction::find()
		.filter(transaction::Column::RefundedAt.gte(start))
		.filter(transaction::Column::RefundedAt.lt(end))
		.filter(transaction::Column::RefundedMinor.gt(0))
}

/// Booked on the day the dispute landed, not the day of the sale.
fn chargebacks_on_day(
	(start, end): (DateTimeWithTimeZone, DateTimeWithTimeZone),
) -> Select<Transaction> {
	Transaction::find()
		.filter(transaction::Column::ChargedBackAt.gte(start))
		.filter(transaction::Column::ChargedBackAt.lt(end))
		.filter(transaction::Column::Status.eq(TransactionStatus::Chargeback))
}

async fn minor_sum(
	txn: &DatabaseTransaction,
	select: Select<Transaction>,
	column: transaction::Column,
) -> Result<i64, DbErr> {
	sum_expr(txn, select, Expr::col(column)).await
}

async fn sum_expr(
	txn: &DatabaseTransaction,
	select: Select<Transaction>,
	expression: impl Into<sea_orm::sea_query::SimpleExpr>,
) -> Result<i64, DbErr> {
	Ok(select
		.select_only()
		.column_as(
			Expr::expr(expression).sum().cast_as(Alias::new("bigint")),
			"total",
		)
		.into_model::<MoneyTotal>()
		.one(txn)
		.await?
		.unwrap_or_default()
		.total
		.unwrap_or_default())
}

async fn paying_users(
	txn: &DatabaseTransaction,
	select: Select<Transaction>,
) -> Result<i32, DbErr> {
	let value = select
		.select_only()
		.column_as(
			Expr::expr(Func::count_distinct(Expr::col(
				transaction::Column::PlayerId,
			))),
			"value",
		)
		.into_model::<CountValue>()
		.one(txn)
		.await?
		.unwrap_or_default();

	Ok(value
		.value
		.unwrap_or_default()
		.try_into()
		.unwrap_or(i32::MAX))
}

fn window_start(day: NaiveDate, back: u64) -> NaiveDate {
	day.checked_sub_days(Days::new(back)).unwrap_or(day)
}

async fn count_active(
	txn: &DatabaseTransaction,
	from: NaiveDate,
	to: NaiveDate,
) -> Result<i32, DbErr> {
	let count = active_players(Some(from), Some(to)).count(txn).await?;

	Ok(count.try_into().unwrap_or(i32::MAX))
}

/// WAU and MAU. Only a full run recounts them; the runs between keep what is
/// stored, unless the day has no row yet.
async fn trailing_active(
	txn: &DatabaseTransaction,
	day: NaiveDate,
	full: bool,
) -> Result<(i32, i32), DbErr> {
	if !full {
		let stored = AnalyticsDaily::find_by_id(day)
			.select_only()
			.column(analytics_daily::Column::Wau)
			.column(analytics_daily::Column::Mau)
			.into_tuple::<(i32, i32)>()
			.one(txn)
			.await?;
		if let Some(stored) = stored {
			return Ok(stored);
		}
	}

	Ok((
		count_active(txn, window_start(day, WEEKLY_WINDOW), day).await?,
		count_active(txn, window_start(day, MONTHLY_WINDOW), day).await?,
	))
}

/// Active on `day` and first logged in before it, the same split `new_users`
/// makes.
async fn returning_players(
	txn: &DatabaseTransaction,
	day: NaiveDate,
	day_start: DateTimeWithTimeZone,
) -> Result<i32, DbErr> {
	let count = active_players(Some(day), Some(day))
		.filter(
			daily_playtime::Column::PlayerId
				.in_subquery(first_logins(None, Some(day_start)).into_query()),
		)
		.count(txn)
		.await?;

	Ok(count.try_into().unwrap_or(i32::MAX))
}

async fn playtime_totals(
	txn: &DatabaseTransaction,
	day: NaiveDate,
) -> Result<PlaytimeTotals, DbErr> {
	Ok(DailyPlaytime::find()
		.filter(daily_playtime::Column::Day.eq(day))
		.select_only()
		.column_as(
			daily_playtime::Column::TotalSeconds
				.sum()
				.cast_as(Alias::new("bigint")),
			"seconds",
		)
		.column_as(
			daily_playtime::Column::SessionCount
				.sum()
				.cast_as(Alias::new("bigint")),
			"sessions",
		)
		.into_model::<PlaytimeTotals>()
		.one(txn)
		.await?
		.unwrap_or_default())
}
