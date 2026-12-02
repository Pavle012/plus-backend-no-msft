use std::{cmp::Reverse, collections::HashMap};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
};
use chrono::{NaiveDate, Utc};
use entities::{analytics_country_daily, prelude::*};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait as _, EntityTrait, QueryFilter as _, QueryOrder as _};
use serde::{Deserialize, Serialize};

use super::{
	AnalyticsError, AnalyticsPeriod, PrivateAnalyticsAuth, resolve_series_bounds,
};
use crate::api::ApiState;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CountriesQuery {
	#[serde(flatten)]
	period: AnalyticsPeriod,
	/// ISO 3166-1 alpha-2 code; adds that country's daily series. An empty
	/// string is players with no known country.
	country: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CountriesResponse {
	start: NaiveDate,
	end: NaiveDate,
	countries: Vec<CountrySummary>,
	series: Vec<CountryDay>,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct CountrySummary {
	country: String,
	/// Active players summed over the days, a player counting once per day.
	active_player_days: i64,
	average_daily_active: f64,
	/// `active_player_days` over every country's.
	share_of_activity: f64,
	new_users: i64,
	playtime_seconds: i64,
	sessions: i64,
	average_session_seconds: Option<f64>,
	playtime_per_active_day_seconds: Option<f64>,
	/// The highest daily peak of concurrently online players from the country.
	peak_concurrent: i32,
	/// The UTC hour the country most often peaked in.
	usual_peak_hour: Option<i16>,
	/// Days the country's peak fell in each UTC hour, index 0 to 23.
	peak_hours: Vec<i32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CountryDay {
	day: NaiveDate,
	active_players: i32,
	new_users: i32,
	playtime_seconds: i64,
	sessions: i32,
	peak_concurrent: i32,
	peak_hour: Option<i16>,
}

pub(super) fn countries_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsCountries")
		.summary("Get activity and concurrency per country")
		.description(
			"Per country over the period. Each player is counted under the country \
			 their client reported that day, else their last known location; an empty \
			 code means unknown. Active means playtime that day, matching `dau` in \
			 `/analytics/daily`, so `active_player_days` summed over countries equals \
			 the period's summed DAU.\n\nPlaytime comes from daily playtime like \
			 `/analytics/daily`; sessions, peak concurrency and the peak hour come from \
			 play sessions, a player with two clients open counting once. Distinct \
			 players are only known per day, not over the whole period.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn countries_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Query(query): Query<CountriesQuery>,
) -> Result<Json<CountriesResponse>, AnalyticsError> {
	let (start, end) =
		resolve_series_bounds(query.period.validate()?, Utc::now().date_naive())?;

	let rows = AnalyticsCountryDaily::find()
		.filter(analytics_country_daily::Column::Day.between(start, end))
		.order_by_asc(analytics_country_daily::Column::Day)
		.all(&state.database)
		.await?;

	let days = end.signed_duration_since(start).num_days() + 1;
	let wanted = query.country.map(|country| country.to_ascii_uppercase());
	let series = rows
		.iter()
		.filter(|row| wanted.as_deref() == Some(row.country.as_str()))
		.map(|row| CountryDay {
			day: row.day,
			active_players: row.active_players,
			new_users: row.new_users,
			playtime_seconds: row.playtime_seconds,
			sessions: row.sessions,
			peak_concurrent: row.peak_concurrent,
			peak_hour: row.peak_hour,
		})
		.collect();

	Ok(Json(CountriesResponse {
		start,
		end,
		countries: summarise(&rows, days),
		series,
	}))
}

#[expect(
	clippy::cast_precision_loss,
	reason = "counts are far below the f64 mantissa"
)]
fn summarise(rows: &[analytics_country_daily::Model], days: i64) -> Vec<CountrySummary> {
	let mut summaries: HashMap<&str, CountrySummary> = HashMap::new();
	let mut peak_hours: HashMap<&str, HashMap<i16, i32>> = HashMap::new();

	for row in rows {
		let summary = summaries
			.entry(row.country.as_str())
			.or_insert_with(|| CountrySummary {
				country: row.country.clone(),
				..Default::default()
			});
		summary.active_player_days += i64::from(row.active_players);
		summary.new_users += i64::from(row.new_users);
		summary.playtime_seconds += row.playtime_seconds;
		summary.sessions += i64::from(row.sessions);
		summary.peak_concurrent = summary.peak_concurrent.max(row.peak_concurrent);
		if let Some(hour) = row.peak_hour {
			*peak_hours
				.entry(row.country.as_str())
				.or_default()
				.entry(hour)
				.or_default() += 1;
		}
	}

	let total: i64 = summaries.values().map(|summary| summary.active_player_days).sum();
	let mut summaries: Vec<CountrySummary> = summaries
		.into_values()
		.map(|mut summary| {
			summary.average_daily_active =
				summary.active_player_days as f64 / days.max(1) as f64;
			summary.share_of_activity = if total > 0 {
				summary.active_player_days as f64 / total as f64
			} else {
				0.0
			};
			summary.average_session_seconds = (summary.sessions > 0)
				.then(|| summary.playtime_seconds as f64 / summary.sessions as f64);
			summary.playtime_per_active_day_seconds = (summary.active_player_days > 0)
				.then(|| summary.playtime_seconds as f64 / summary.active_player_days as f64);
			let hours = peak_hours.get(summary.country.as_str());
			summary.usual_peak_hour = hours.and_then(|hours| {
				hours
					.iter()
					.max_by_key(|&(hour, count)| (*count, -hour))
					.map(|(hour, _)| *hour)
			});
			summary.peak_hours = (0..24)
				.map(|hour| hours.and_then(|hours| hours.get(&hour)).copied().unwrap_or(0))
				.collect();
			summary
		})
		.collect();
	summaries.sort_by_key(|summary| Reverse(summary.active_player_days));

	summaries
}
