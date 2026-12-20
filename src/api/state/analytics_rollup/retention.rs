use std::collections::HashMap;

use chrono::{Days, NaiveDate, Utc};
use entities::{analytics_cohort_retention, daily_playtime, prelude::*, user};
use sea_orm::{
	ActiveValue, ColumnTrait as _, DatabaseTransaction, DbErr, EntityTrait,
	Condition, FromQueryResult, QueryFilter as _, QuerySelect as _,
	prelude::DateTimeWithTimeZone,
};

use super::day_bounds;
use crate::database::first_logins;

const RETENTION_OFFSETS: [i32; 16] =
	[0, 1, 2, 3, 4, 5, 6, 7, 14, 21, 28, 30, 60, 90, 180, 365];

#[derive(Debug, FromQueryResult)]
struct CohortMember {
	player_id: i32,
	first_login_at: DateTimeWithTimeZone,
}

#[derive(Debug, FromQueryResult)]
struct ActiveDay {
	player_id: i32,
	day: NaiveDate,
}

/// Cohorts are players by the day of their first login, the same day
/// `new_users` counts them on. `from` of `None` rebuilds every cohort.
pub(super) async fn collect_retention_cells(
	txn: &DatabaseTransaction,
	from: Option<NaiveDate>,
	to: NaiveDate,
) -> Result<Vec<analytics_cohort_retention::ActiveModel>, DbErr> {
	let (_, end) = day_bounds(to);
	let mut logins = first_logins(None, Some(end));
	if let Some(from) = from {
		let mut needed = Condition::any();
		for (first, last) in cohort_ranges(from, to) {
			let (start, _) = day_bounds(first);
			let (_, end) = day_bounds(last);
			needed = needed.add(
				user::Column::FirstLoginAt
					.gte(start)
					.and(user::Column::FirstLoginAt.lt(end)),
			);
		}
		logins = logins.filter(needed);
	}

	let cohorts: HashMap<i32, NaiveDate> = logins
		.column(user::Column::FirstLoginAt)
		.into_model::<CohortMember>()
		.all(txn)
		.await?
		.into_iter()
		.map(|member| (member.player_id, member.first_login_at.naive_utc().date()))
		.collect();

	let Some(activity_from) = from.or_else(|| cohorts.values().min().copied()) else {
		return Ok(Vec::new());
	};

	let mut sizes: HashMap<NaiveDate, i32> = HashMap::new();
	for &cohort_day in cohorts.values() {
		*sizes.entry(cohort_day).or_default() += 1;
	}

	let active = DailyPlaytime::find()
		.filter(daily_playtime::Column::Day.gte(activity_from))
		.filter(daily_playtime::Column::Day.lte(to))
		.filter(daily_playtime::Column::TotalSeconds.gt(0))
		.select_only()
		.column(daily_playtime::Column::PlayerId)
		.column(daily_playtime::Column::Day)
		.into_model::<ActiveDay>()
		.all(txn)
		.await?;

	let mut retained: HashMap<(NaiveDate, i32), i32> = HashMap::new();
	for row in active {
		let Some(&cohort_day) = cohorts.get(&row.player_id) else {
			continue;
		};
		let Ok(offset) =
			i32::try_from(row.day.signed_duration_since(cohort_day).num_days())
		else {
			continue;
		};
		if RETENTION_OFFSETS.contains(&offset) {
			*retained.entry((cohort_day, offset)).or_default() += 1;
		}
	}

	let computed_at = DateTimeWithTimeZone::from(Utc::now());
	let mut cells = Vec::new();
	let mut activity_day = activity_from;
	while activity_day <= to {
		for offset in RETENTION_OFFSETS {
			let Some(cohort_day) =
				activity_day.checked_sub_days(Days::new(offset.unsigned_abs().into()))
			else {
				continue;
			};
			let Some(&size) = sizes.get(&cohort_day) else {
				continue;
			};

			cells.push(analytics_cohort_retention::ActiveModel {
				cohort_day: ActiveValue::Set(cohort_day),
				day_offset: ActiveValue::Set(offset),
				cohort_size: ActiveValue::Set(size),
				retained: ActiveValue::Set(
					retained
						.get(&(cohort_day, offset))
						.copied()
						.unwrap_or_default(),
				),
				computed_at: ActiveValue::Set(computed_at),
			});
		}

		let Some(next) = activity_day.succ_opt() else {
			break;
		};
		activity_day = next;
	}

	Ok(cells)
}

/// The cohort days, inclusive, that activity in `from..=to` is an offset of.
fn cohort_ranges(from: NaiveDate, to: NaiveDate) -> Vec<(NaiveDate, NaiveDate)> {
	RETENTION_OFFSETS
		.into_iter()
		.filter_map(|offset| {
			let back = Days::new(offset.unsigned_abs().into());
			Some((from.checked_sub_days(back)?, to.checked_sub_days(back)?))
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use chrono::{Days, NaiveDate};

	use super::{RETENTION_OFFSETS, cohort_ranges};

	#[test]
	fn every_cohort_a_cell_is_written_for_is_loaded() {
		let from = NaiveDate::from_ymd_opt(2026, 12, 1).expect("valid date");
		for span in [0, 3, 14] {
			let ranges = cohort_ranges(from, from + Days::new(span));
			for day in from.iter_days().take_while(|day| *day <= from + Days::new(span)) {
				for offset in RETENTION_OFFSETS {
					let cohort = day - Days::new(offset.unsigned_abs().into());
					assert!(
						ranges.iter().any(|(first, last)| (first..=last).contains(&&cohort)),
						"{day} offset {offset}",
					);
				}
			}
		}
	}
}
