mod activity;
mod catalog;
mod clients;
mod countries;
mod daily;
mod engagement;
mod events;
mod gift_codes;
mod health;
mod linked_accounts;
mod links;
mod monetization;
mod mods;
mod notes;
mod orders;
mod overview;
mod perf;
mod realtime;
mod retention;
mod sessions;

use std::collections::HashMap;

use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
};
use axum::{http::StatusCode, response::IntoResponse};
use chrono::{Days, NaiveDate};
use entities::{cosmetic, cosmetic_group, prelude::*, transaction};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, DatabaseConnection, DbErr, EntityTrait, QueryFilter as _,
	QuerySelect as _, Select,
	prelude::DateTimeWithTimeZone,
	sea_query::{Alias, Expr, Func, SimpleExpr},
};
use serde::{Deserialize, Serialize};

use crate::{
	api::{
		ApiState,
		permissions::{Require, perm},
	},
	database::{PURCHASE_PROVIDERS, SALE_STATUSES},
	utils::time::start_of_day,
};

/// Days a single `/analytics/daily` response may cover.
const MAX_SERIES_DAYS: i64 = 1000;
/// Points a single hourly series may contain.
const MAX_SERIES_POINTS: i64 = 1000;
/// Days returned when the caller gives no `start`.
const DEFAULT_SERIES_DAYS: u64 = 89;

pub(super) type PrivateAnalyticsAuth = Require<{ perm::VIEW_ANALYTICS }>;

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum AnalyticsError {
	#[error("Unable to query analytics data: {0}")]
	Database(#[from] sea_orm::error::DbErr),
	#[error("Unable to query analytics data: {0}")]
	SharedDatabase(#[from] std::sync::Arc<sea_orm::error::DbErr>),
	#[error("`start` ({start}) is after `end` ({end})")]
	InvalidPeriod { start: NaiveDate, end: NaiveDate },
	#[error("Period spans {days} days, the maximum is {MAX_SERIES_DAYS}")]
	PeriodTooLong { days: i64 },
	#[error("Period covers {points} hourly points, the maximum is {MAX_SERIES_POINTS}")]
	TooManyPoints { points: i64 },
	#[error("Unable to read object storage: {0}")]
	Storage(#[from] s3::error::S3Error),
	#[error("Not found")]
	NotFound,
	#[error("{0}")]
	InvalidNote(&'static str),
}

impl IntoResponse for AnalyticsError {
	fn into_response(self) -> axum::response::Response {
		crate::api::error_response(
			match self {
				Self::Database(_) | Self::SharedDatabase(_) | Self::Storage(_) => {
					StatusCode::INTERNAL_SERVER_ERROR
				}
				Self::NotFound => StatusCode::NOT_FOUND,
				Self::InvalidPeriod { .. }
				| Self::PeriodTooLong { .. }
				| Self::TooManyPoints { .. }
				| Self::InvalidNote(_) => StatusCode::BAD_REQUEST,
			},
			self,
		)
	}
}

#[derive(
	Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, JsonSchema,
)]
pub struct AnalyticsPeriod {
	start: Option<NaiveDate>,
	end: Option<NaiveDate>,
}

impl AnalyticsPeriod {
	fn validate(self) -> Result<Self, AnalyticsError> {
		match (self.start, self.end) {
			(Some(start), Some(end)) if start > end => {
				Err(AnalyticsError::InvalidPeriod { start, end })
			}
			_ => Ok(self),
		}
	}

	fn start_timestamp(self) -> Option<DateTimeWithTimeZone> {
		self.start.map(start_of_day)
	}

	fn end_timestamp_exclusive(self) -> Option<DateTimeWithTimeZone> {
		self.end.and_then(|end| end.succ_opt()).map(start_of_day)
	}
}

fn filter_timestamp_period<E: EntityTrait>(
	mut select: Select<E>,
	column: E::Column,
	period: AnalyticsPeriod,
) -> Select<E> {
	if let Some(start) = period.start_timestamp() {
		select = select.filter(column.gte(start));
	}
	if let Some(end) = period.end_timestamp_exclusive() {
		select = select.filter(column.lt(end));
	}
	select
}

fn filter_date_period<E: EntityTrait>(
	mut select: Select<E>,
	column: E::Column,
	period: AnalyticsPeriod,
) -> Select<E> {
	if let Some(start) = period.start {
		select = select.filter(column.gte(start));
	}
	if let Some(end) = period.end {
		select = select.filter(column.lte(end));
	}
	select
}

/// Midnight UTC after `end`, the exclusive bound of a period ending on it.
fn end_exclusive(end: NaiveDate) -> DateTimeWithTimeZone {
	start_of_day(end.succ_opt().unwrap_or(end))
}

/// Every order a player placed through a storefront, refunded or not.
fn purchases() -> Select<Transaction> {
	Transaction::find()
		.filter(transaction::Column::Provider.is_in(PURCHASE_PROVIDERS))
		.filter(transaction::Column::Status.is_in(SALE_STATUSES))
}

/// When a sale is booked. Rows from before `completed_at` existed fall back
/// to creation.
fn booked_at() -> SimpleExpr {
	Func::coalesce([
		Expr::col((transaction::Entity, transaction::Column::CompletedAt)).into(),
		Expr::col((transaction::Entity, transaction::Column::CreatedAt)).into(),
	])
	.into()
}

fn utc_day(at: SimpleExpr) -> SimpleExpr {
	SimpleExpr::from(Func::cust(Alias::new("timezone")).arg("UTC").arg(at))
		.cast_as(Alias::new("date"))
}

/// Current names of these cosmetic groups and cosmetics.
async fn item_names(
	db: &DatabaseConnection,
	group_ids: impl IntoIterator<Item = i32>,
	cosmetic_ids: impl IntoIterator<Item = i32>,
) -> Result<(HashMap<i32, String>, HashMap<i32, Option<String>>), DbErr> {
	let groups = CosmeticGroup::find()
		.filter(cosmetic_group::Column::Id.is_in(group_ids))
		.select_only()
		.columns([cosmetic_group::Column::Id, cosmetic_group::Column::Name])
		.into_tuple::<(i32, String)>()
		.all(db)
		.await?;
	let cosmetics = Cosmetic::find()
		.filter(cosmetic::Column::Id.is_in(cosmetic_ids))
		.select_only()
		.columns([cosmetic::Column::Id, cosmetic::Column::Name])
		.into_tuple::<(i32, Option<String>)>()
		.all(db)
		.await?;

	Ok((groups.into_iter().collect(), cosmetics.into_iter().collect()))
}

pub(super) fn resolve_series_bounds(
	period: AnalyticsPeriod,
	today: NaiveDate,
) -> Result<(NaiveDate, NaiveDate), AnalyticsError> {
	let end = period.end.unwrap_or(today);
	let start = period.start.unwrap_or_else(|| {
		end.checked_sub_days(Days::new(DEFAULT_SERIES_DAYS))
			.unwrap_or(end)
	});

	if start > end {
		return Err(AnalyticsError::InvalidPeriod { start, end });
	}

	let days = end.signed_duration_since(start).num_days() + 1;
	if days > MAX_SERIES_DAYS {
		return Err(AnalyticsError::PeriodTooLong { days });
	}

	Ok((start, end))
}

pub(super) async fn setup_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/analytics/overview",
			get_with(overview::endpoint, overview::endpoint_doc),
		)
		.api_route(
			"/analytics/daily",
			get_with(daily::daily_endpoint, daily::daily_doc),
		)
		.api_route(
			"/analytics/retention",
			get_with(retention::retention_endpoint, retention::retention_doc),
		)
		.api_route(
			"/analytics/retention/engagement",
			get_with(engagement::engagement_endpoint, engagement::engagement_doc),
		)
		.api_route(
			"/analytics/countries",
			get_with(countries::countries_endpoint, countries::countries_doc),
		)
		.api_route(
			"/analytics/activity",
			get_with(activity::activity_endpoint, activity::activity_doc),
		)
		.api_route(
			"/analytics/sessions",
			get_with(sessions::sessions_endpoint, sessions::sessions_doc),
		)
		.api_route(
			"/analytics/catalog",
			get_with(catalog::catalog_endpoint, catalog::catalog_doc),
		)
		.api_route(
			"/analytics/monetization",
			get_with(
				monetization::monetization_endpoint,
				monetization::monetization_doc,
			),
		)
		.api_route("/analytics/mods", get_with(mods::mods_endpoint, mods::mods_doc))
		.api_route("/analytics/perf", get_with(perf::perf_endpoint, perf::perf_doc))
		.api_route(
			"/analytics/perf/daily",
			get_with(perf::perf_daily_endpoint, perf::perf_daily_doc),
		)
		.api_route("/analytics/perf/afk", get_with(perf::afk_endpoint, perf::afk_doc))
		.api_route(
			"/analytics/perf/profiles",
			get_with(perf::profiles_endpoint, perf::profiles_doc),
		)
		.api_route(
			"/analytics/perf/profiles/{id}",
			get_with(perf::profile_endpoint, perf::profile_doc),
		)
		.api_route(
			"/analytics/linked-accounts",
			get_with(
				linked_accounts::linked_accounts_endpoint,
				linked_accounts::linked_accounts_doc,
			),
		)
		.api_route(
			"/analytics/clients",
			get_with(clients::clients_endpoint, clients::clients_doc),
		)
		.api_route(
			"/analytics/health",
			get_with(health::health_endpoint, health::health_doc),
		)
		.api_route(
			"/analytics/realtime",
			get_with(realtime::realtime_endpoint, realtime::realtime_doc),
		)
		.api_route(
			"/analytics/orders",
			get_with(orders::orders_endpoint, orders::orders_doc),
		)
		.api_route(
			"/analytics/reward-events",
			get_with(events::events_endpoint, events::events_doc),
		)
		.api_route(
			"/analytics/reward-events/{id}",
			get_with(events::event_endpoint, events::event_doc),
		)
		.api_route(
			"/analytics/gift-codes",
			get_with(gift_codes::gift_codes_endpoint, gift_codes::gift_codes_doc),
		)
		.api_route(
			"/analytics/gift-codes/groups/{id}",
			get_with(
				gift_codes::gift_code_group_endpoint,
				gift_codes::gift_code_group_doc,
			),
		)
		.api_route("/analytics/links", get_with(links::links_endpoint, links::links_doc))
		.api_route(
			"/analytics/markers",
			get_with(notes::markers_endpoint, notes::markers_doc),
		)
		.api_route(
			"/analytics/notes",
			post_with(notes::create_note_endpoint, notes::create_note_doc),
		)
		.api_route(
			"/analytics/notes/{id}",
			post_with(notes::update_note_endpoint, notes::update_note_doc)
				.delete_with(notes::delete_note_endpoint, notes::delete_note_doc),
		)
		.api_route(
			"/analytics/note-tags",
			post_with(notes::create_tag_endpoint, notes::create_tag_doc),
		)
		.api_route(
			"/analytics/note-tags/{id}",
			post_with(notes::update_tag_endpoint, notes::update_tag_doc)
				.delete_with(notes::delete_tag_endpoint, notes::delete_tag_doc),
		)
}

#[cfg(test)]
mod tests {
	use chrono::NaiveDate;
	
	use super::{AnalyticsError, AnalyticsPeriod};

	fn date(year: i32, month: u32, day: u32) -> NaiveDate {
		NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
	}

	fn period(start: Option<NaiveDate>, end: Option<NaiveDate>) -> AnalyticsPeriod {
		AnalyticsPeriod { start, end }
	}

	#[test]
	fn period_rejects_start_after_end() {
		let invalid = period(Some(date(2026, 7, 2)), Some(date(2026, 7, 1)));
		assert!(matches!(
			invalid.validate(),
			Err(AnalyticsError::InvalidPeriod { .. })
		));

		for valid in [
			period(Some(date(2026, 7, 1)), Some(date(2026, 7, 1))),
			period(Some(date(2026, 7, 1)), None),
			period(None, Some(date(2026, 7, 1))),
			period(None, None),
		] {
			assert!(valid.validate().is_ok());
		}
	}

	#[test]
	fn period_bounds_cover_whole_days() {
		let period = period(Some(date(2026, 7, 1)), Some(date(2026, 7, 31)));

		assert_eq!(
			period.start_timestamp().map(|ts| ts.to_rfc3339()),
			Some("2026-07-01T00:00:00+00:00".to_string())
		);
		assert_eq!(
			period.end_timestamp_exclusive().map(|ts| ts.to_rfc3339()),
			Some("2026-08-01T00:00:00+00:00".to_string())
		);
	}

	#[test]
	fn missing_period_bounds_produce_no_timestamps() {
		let period = period(None, None);

		assert!(period.start_timestamp().is_none());
		assert!(period.end_timestamp_exclusive().is_none());
	}
}
