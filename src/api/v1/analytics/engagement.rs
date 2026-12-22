use std::{
	cmp::Reverse,
	collections::{BTreeMap, HashMap},
	sync::LazyLock,
	time::Duration,
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
};
use chrono::{Days, NaiveDate, Utc};
use entities::{daily_playtime, player_geo, prelude::*, user};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, DatabaseConnection, DbErr, EntityTrait, FromQueryResult,
	QueryFilter as _, QuerySelect as _, QueryTrait as _,
	prelude::DateTimeWithTimeZone,
};
use serde::Serialize;

use super::{
	AnalyticsError, AnalyticsPeriod, PrivateAnalyticsAuth, end_exclusive,
	resolve_series_bounds,
};
use crate::{api::ApiState, database::first_logins, utils::time::start_of_day};

/// Days after the first login that retention is measured on.
const OFFSETS: [i64; 4] = [1, 7, 14, 30];
const FIRST_WEEK: i64 = 7;
const LAST_OFFSET: u64 = 30;

/// Inclusive lower bounds in seconds; the last bucket is open ended.
const PLAYTIME_BUCKETS: [i64; 6] = [0, 900, 3600, 3 * 3600, 10 * 3600, 25 * 3600];
const SESSION_BUCKETS: [i64; 6] = [0, 300, 900, 1800, 3600, 2 * 3600];

static ENGAGEMENT: LazyLock<Cache<(NaiveDate, NaiveDate), EngagementResponse>> =
	LazyLock::new(|| {
		Cache::builder()
			.max_capacity(64)
			.time_to_live(Duration::from_secs(15 * 60))
			.build()
	});

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct EngagementResponse {
	start: NaiveDate,
	end: NaiveDate,
	/// Players whose first login fell in the period and whose first week is over.
	players: i64,
	by_first_week_playtime: Vec<Bucket>,
	by_first_week_session_length: Vec<Bucket>,
	by_country: Vec<Bucket>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Bucket {
	/// Seconds for the numeric breakdowns, a country code for `by_country`.
	from: String,
	/// Exclusive upper bound in seconds; null on the last bucket and for countries.
	to: Option<String>,
	players: i64,
	retention: Vec<Retention>,
	/// Played again on any day 7 to 13 days after the first login.
	week_2: Retention,
}

#[derive(Debug, Default, Clone, Copy, Serialize, JsonSchema)]
pub(super) struct Retention {
	/// Days after the first login; 0 for `week_2`.
	day_offset: i64,
	/// Players for whom that day is over, the denominator.
	eligible: i64,
	retained: i64,
	rate: Option<f64>,
}

#[derive(Debug, FromQueryResult)]
struct Activity {
	player_id: i32,
	day: NaiveDate,
	total_seconds: i64,
	session_count: i32,
}

/// One cohort member's first month, as the aggregation needs it.
#[derive(Debug, Default, Clone)]
struct Journey {
	first_day: NaiveDate,
	first_week_seconds: i64,
	first_week_sessions: i64,
	active_offsets: Vec<i64>,
	country: String,
}

pub(super) fn engagement_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsEngagementRetention")
		.summary("Get retention by early engagement and country")
		.description(
			"Splits the players whose first login fell in the period by how much they \
			 played in their first week (days 0 to 6), by their average session length \
			 in that week, and by country, and reports how many came back.\n\nOnly \
			 players whose first week is over are included, so the buckets are \
			 comparable. A player is retained on day N when they had playtime exactly N \
			 days after the day of their first login, the definition \
			 `/analytics/retention` uses; `week_2` is playtime on any of days 7 to 13. \
			 A retention figure only counts players for whom that day has passed, so \
			 `eligible` shrinks for recent cohorts. Country is the player's last known \
			 location. `start` and `end` bound the first-login days and default like \
			 `/analytics/daily`. Results are cached for 15 minutes.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn engagement_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Query(period): Query<AnalyticsPeriod>,
) -> Result<Json<EngagementResponse>, AnalyticsError> {
	let today = Utc::now().date_naive();
	let (start, end) = resolve_series_bounds(period.validate()?, today)?;

	Ok(Json(
		ENGAGEMENT
			.try_get_with((start, end), load(&state.database, start, end, today))
			.await?,
	))
}

async fn load(
	database: &DatabaseConnection,
	start: NaiveDate,
	end: NaiveDate,
	today: NaiveDate,
) -> Result<EngagementResponse, DbErr> {
	let cohort = first_logins(Some(start_of_day(start)), Some(end_exclusive(end)));

	let members = cohort
		.clone()
		.column(user::Column::FirstLoginAt)
		.into_tuple::<(i32, DateTimeWithTimeZone)>()
		.all(database)
		.await?;
	let activity = DailyPlaytime::find()
		.filter(daily_playtime::Column::PlayerId.in_subquery(cohort.clone().into_query()))
		.filter(daily_playtime::Column::Day.gte(start))
		.filter(
			daily_playtime::Column::Day
				.lte(end.checked_add_days(Days::new(LAST_OFFSET)).unwrap_or(end)),
		)
		.filter(daily_playtime::Column::TotalSeconds.gt(0))
		.select_only()
		.column(daily_playtime::Column::PlayerId)
		.column(daily_playtime::Column::Day)
		.column(daily_playtime::Column::TotalSeconds)
		.column(daily_playtime::Column::SessionCount)
		.into_model::<Activity>()
		.all(database)
		.await?;
	let countries: HashMap<i32, String> = PlayerGeo::find()
		.filter(player_geo::Column::PlayerId.in_subquery(cohort.into_query()))
		.select_only()
		.column(player_geo::Column::PlayerId)
		.column(player_geo::Column::Country)
		.into_tuple::<(i32, String)>()
		.all(database)
		.await?
		.into_iter()
		.collect();

	let mut journeys: HashMap<i32, Journey> = members
		.into_iter()
		.map(|(player_id, first_login_at)| {
			(player_id, Journey {
				first_day: first_login_at.naive_utc().date(),
				country: countries.get(&player_id).cloned().unwrap_or_default(),
				..Default::default()
			})
		})
		.collect();
	for row in activity {
		let Some(journey) = journeys.get_mut(&row.player_id) else {
			continue;
		};
		let offset = row.day.signed_duration_since(journey.first_day).num_days();
		if (0..FIRST_WEEK).contains(&offset) {
			journey.first_week_seconds += row.total_seconds;
			journey.first_week_sessions += i64::from(row.session_count);
		}
		journey.active_offsets.push(offset);
	}

	// Only days that are over count, so a player cannot miss a day still running.
	let journeys: Vec<Journey> = journeys
		.into_values()
		.filter(|journey| elapsed(journey.first_day, today) >= FIRST_WEEK)
		.collect();

	Ok(EngagementResponse {
		start,
		end,
		players: journeys.len().try_into().unwrap_or(i64::MAX),
		by_first_week_playtime: by_bounds(&journeys, today, &PLAYTIME_BUCKETS, |journey| {
			journey.first_week_seconds
		}),
		by_first_week_session_length: by_bounds(&journeys, today, &SESSION_BUCKETS, |journey| {
			if journey.first_week_sessions > 0 {
				journey.first_week_seconds / journey.first_week_sessions
			} else {
				0
			}
		}),
		by_country: by_country(&journeys, today),
	})
}

/// Whole days between the first login's day and today, today excluded.
fn elapsed(first_day: NaiveDate, today: NaiveDate) -> i64 {
	today.signed_duration_since(first_day).num_days()
}

fn by_bounds(
	journeys: &[Journey],
	today: NaiveDate,
	bounds: &[i64],
	value: fn(&Journey) -> i64,
) -> Vec<Bucket> {
	let mut groups: Vec<Vec<&Journey>> = vec![Vec::new(); bounds.len()];
	for journey in journeys {
		let index = bounds
			.iter()
			.rposition(|&lower| value(journey) >= lower)
			.unwrap_or(0);
		groups[index].push(journey);
	}

	groups
		.iter()
		.enumerate()
		.map(|(index, group)| {
			bucket(
				bounds[index].to_string(),
				bounds.get(index + 1).map(i64::to_string),
				group,
				today,
			)
		})
		.collect()
}

fn by_country(journeys: &[Journey], today: NaiveDate) -> Vec<Bucket> {
	let mut groups: BTreeMap<&str, Vec<&Journey>> = BTreeMap::new();
	for journey in journeys {
		groups.entry(journey.country.as_str()).or_default().push(journey);
	}

	let mut buckets: Vec<Bucket> = groups
		.into_iter()
		.map(|(country, group)| bucket(country.to_owned(), None, &group, today))
		.collect();
	buckets.sort_by_key(|bucket| Reverse(bucket.players));
	buckets
}

fn bucket(from: String, to: Option<String>, group: &[&Journey], today: NaiveDate) -> Bucket {
	let retention = OFFSETS
		.iter()
		.map(|&offset| {
			rate(offset, group.iter().filter(|journey| elapsed(journey.first_day, today) > offset).map(
				|journey| journey.active_offsets.contains(&offset),
			))
		})
		.collect();
	let week_2 = rate(
		0,
		group
			.iter()
			.filter(|journey| elapsed(journey.first_day, today) >= 2 * FIRST_WEEK)
			.map(|journey| {
				journey
					.active_offsets
					.iter()
					.any(|offset| (FIRST_WEEK..2 * FIRST_WEEK).contains(offset))
			}),
	);

	Bucket {
		from,
		to,
		players: group.len().try_into().unwrap_or(i64::MAX),
		retention,
		week_2,
	}
}

#[expect(
	clippy::cast_precision_loss,
	reason = "counts are far below the f64 mantissa"
)]
fn rate(day_offset: i64, retained: impl Iterator<Item = bool>) -> Retention {
	let (eligible, retained) = retained.fold((0, 0), |(eligible, kept), came_back| {
		(eligible + 1, kept + i64::from(came_back))
	});

	Retention {
		day_offset,
		eligible,
		retained,
		rate: (eligible > 0).then(|| retained as f64 / eligible as f64),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn day(offset: u64) -> NaiveDate {
		NaiveDate::from_ymd_opt(2026, 11, 1)
			.and_then(|day| day.checked_add_days(Days::new(offset)))
			.expect("valid date")
	}

	fn journey(first: u64, seconds: i64, offsets: &[i64]) -> Journey {
		Journey {
			first_day: day(first),
			first_week_seconds: seconds,
			first_week_sessions: 1,
			active_offsets: offsets.to_vec(),
			country: "DE".to_owned(),
		}
	}

	#[test]
	fn a_day_still_running_is_not_counted_against_a_player() {
		// Today is day 10: day 7 is over for both, day 14 for neither.
		let journeys = [journey(0, 100, &[0, 7]), journey(2, 7200, &[0, 1])];
		let buckets = by_bounds(&journeys, day(10), &PLAYTIME_BUCKETS, |journey| {
			journey.first_week_seconds
		});

		let low = &buckets[0];
		assert_eq!(low.players, 1);
		assert_eq!((low.retention[1].eligible, low.retention[1].retained), (1, 1));
		assert_eq!(low.retention[2].eligible, 0);
		assert_eq!(low.retention[2].rate, None);

		let high = &buckets[2];
		assert_eq!(high.players, 1);
		assert_eq!((high.retention[0].eligible, high.retention[0].retained), (1, 1));
		// Day 2 + 7 = day 9 is over by day 10.
		assert_eq!((high.retention[1].eligible, high.retention[1].retained), (1, 0));
		assert_eq!(high.week_2.eligible, 0);
	}
}
