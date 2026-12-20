use std::collections::{HashMap, HashSet};

use chrono::{NaiveDate, Timelike as _};
use entities::{
	analytics_country_daily, daily_playtime, player_client_daily, player_geo, prelude::*,
};
use sea_orm::{
	ActiveValue, ColumnTrait as _, DatabaseTransaction, DbErr, EntityTrait,
	QueryFilter as _, QueryOrder as _, QuerySelect as _,
	prelude::DateTimeWithTimeZone,
};
use tokio::task::block_in_place;

use super::{
	day_bounds,
	hourly::{SessionSpan, bucket_sessions_into_hours},
};
use crate::database::first_logins;

/// Keeps `IN` lists well under the bind parameter limit.
pub(super) const CHUNK: usize = 10_000;

#[derive(Debug, Default)]
struct CountryDay {
	active: i32,
	new_users: i32,
	playtime_seconds: i64,
	spans: Vec<SessionSpan>,
}

/// Each player counts under the country they played from that day: their
/// latest client report up to the day, else their last known location.
pub(super) async fn country_rows(
	txn: &DatabaseTransaction,
	day: NaiveDate,
	spans: &[SessionSpan],
	computed_at: DateTimeWithTimeZone,
) -> Result<Vec<analytics_country_daily::ActiveModel>, DbErr> {
	let (day_start, day_end) = day_bounds(day);

	let playtime = DailyPlaytime::find()
		.filter(daily_playtime::Column::Day.eq(day))
		.filter(daily_playtime::Column::TotalSeconds.gt(0))
		.select_only()
		.column(daily_playtime::Column::PlayerId)
		.column(daily_playtime::Column::TotalSeconds)
		.into_tuple::<(i32, i64)>()
		.all(txn)
		.await?;

	let new_users: HashSet<i32> = first_logins(Some(day_start), Some(day_end))
		.into_tuple::<i32>()
		.all(txn)
		.await?
		.into_iter()
		.collect();

	let players: Vec<i32> = playtime
		.iter()
		.map(|&(player_id, _)| player_id)
		.chain(spans.iter().map(|span| span.player_id))
		.chain(new_users.iter().copied())
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let countries = countries_on(txn, day, &players).await?;
	let country_of = |player_id: i32| countries.get(&player_id).cloned().unwrap_or_default();

	let mut days: HashMap<String, CountryDay> = HashMap::new();
	for &(player_id, seconds) in &playtime {
		let entry = days.entry(country_of(player_id)).or_default();
		entry.active += 1;
		entry.playtime_seconds += seconds;
	}
	for &player_id in &new_users {
		days.entry(country_of(player_id)).or_default().new_users += 1;
	}
	for span in spans {
		days.entry(country_of(span.player_id))
			.or_default()
			.spans
			.push(*span);
	}

	Ok(days
		.into_iter()
		.map(|(country, entry)| {
			let hours = block_in_place(|| bucket_sessions_into_hours(day, &entry.spans));
			let peak = hours
				.iter()
				.filter(|hour| hour.peak_concurrent > 0)
				.max_by_key(|hour| hour.peak_concurrent);

			analytics_country_daily::ActiveModel {
				day: ActiveValue::Set(day),
				country: ActiveValue::Set(country),
				active_players: ActiveValue::Set(entry.active),
				new_users: ActiveValue::Set(entry.new_users),
				playtime_seconds: ActiveValue::Set(entry.playtime_seconds),
				sessions: ActiveValue::Set(hours.iter().map(|hour| hour.sessions_started).sum()),
				peak_concurrent: ActiveValue::Set(peak.map_or(0, |hour| hour.peak_concurrent)),
				peak_hour: ActiveValue::Set(
					peak.and_then(|hour| i16::try_from(hour.hour_start.hour()).ok()),
				),
				computed_at: ActiveValue::Set(computed_at),
			}
		})
		.collect())
}

async fn countries_on(
	txn: &DatabaseTransaction,
	day: NaiveDate,
	players: &[i32],
) -> Result<HashMap<i32, String>, DbErr> {
	let mut countries = HashMap::new();

	for chunk in players.chunks(CHUNK) {
		let reported = PlayerClientDaily::find()
			.filter(player_client_daily::Column::PlayerId.is_in(chunk.iter().copied()))
			.filter(player_client_daily::Column::Day.eq(day))
			.filter(player_client_daily::Column::Country.is_not_null())
			.select_only()
			.column(player_client_daily::Column::PlayerId)
			.column(player_client_daily::Column::Country)
			.into_tuple::<(i32, String)>()
			.all(txn)
			.await?;
		countries.extend(reported);

		let missing = without_country(chunk, &countries);
		if missing.is_empty() {
			continue;
		}
		let reported = PlayerClientDaily::find()
			.filter(player_client_daily::Column::PlayerId.is_in(missing))
			.filter(player_client_daily::Column::Day.lt(day))
			.filter(player_client_daily::Column::Country.is_not_null())
			.distinct_on([player_client_daily::Column::PlayerId])
			.order_by_asc(player_client_daily::Column::PlayerId)
			.order_by_desc(player_client_daily::Column::Day)
			.select_only()
			.column(player_client_daily::Column::PlayerId)
			.column(player_client_daily::Column::Country)
			.into_tuple::<(i32, String)>()
			.all(txn)
			.await?;
		countries.extend(reported);

		let missing = without_country(chunk, &countries);
		if missing.is_empty() {
			continue;
		}
		let located = PlayerGeo::find()
			.filter(player_geo::Column::PlayerId.is_in(missing))
			.select_only()
			.column(player_geo::Column::PlayerId)
			.column(player_geo::Column::Country)
			.into_tuple::<(i32, String)>()
			.all(txn)
			.await?;
		countries.extend(located);
	}

	Ok(countries)
}

fn without_country(players: &[i32], countries: &HashMap<i32, String>) -> Vec<i32> {
	players
		.iter()
		.copied()
		.filter(|player_id| !countries.contains_key(player_id))
		.collect()
}
