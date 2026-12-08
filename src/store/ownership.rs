//! What a player owns, worked out from every grant they hold.
//!
//! Each purchase or admin grant is one `ownership_grant` row: for good, for
//! some days, or until a fixed time. `player_owned_cosmetic` is kept equal to
//! what the active grants add up to, so refunding one purchase takes back
//! exactly what it bought.

use std::collections::{HashMap, HashSet};

use chrono::{Duration, Utc};
use entities::{
	ownership_grant, player_owned_cosmetic, prelude::*,
	sea_orm_active_enums::TransactionProvider,
};
use sea_orm::{ActiveValue, DbErr, QueryOrder as _, QuerySelect as _, Set, Statement, prelude::*};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
	Permanent,
	Until(DateTimeWithTimeZone),
	Gone,
}

impl Held {
	pub(crate) fn expires_at(self) -> Option<DateTimeWithTimeZone> {
		match self {
			Self::Until(at) => Some(at),
			Self::Permanent | Self::Gone => None,
		}
	}
}

/// How long one grant lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Term {
	Permanent,
	/// Stacked after any rental before it.
	Days(i32),
	/// A fixed window, such as one paid subscription cycle.
	Until(DateTimeWithTimeZone),
}

impl Term {
	fn of(grant: &ownership_grant::Model) -> Self {
		match (grant.days, grant.ends_at) {
			(_, Some(ends_at)) => Self::Until(ends_at),
			(Some(days), None) => Self::Days(days),
			(None, None) => Self::Permanent,
		}
	}

	fn columns(self) -> (Option<i32>, Option<DateTimeWithTimeZone>) {
		match self {
			Self::Permanent => (None, None),
			Self::Days(days) => (Some(days), None),
			Self::Until(at) => (None, Some(at)),
		}
	}
}

/// Any grant for good wins. Otherwise each rental runs for its days from
/// when it was bought, or from when the one before it ends if that is later;
/// the latest fixed window may outlast them.
pub(crate) fn held(grants: &[(DateTimeWithTimeZone, Term)], now: DateTimeWithTimeZone) -> Held {
	if grants.iter().any(|(_, term)| *term == Term::Permanent) {
		return Held::Permanent;
	}

	let mut rentals: Vec<(DateTimeWithTimeZone, i32)> = grants
		.iter()
		.filter_map(|(at, term)| match term {
			Term::Days(days) => Some((*at, *days)),
			_ => None,
		})
		.collect();
	rentals.sort_unstable();

	let stacked = rentals.into_iter().fold(None, |end, (at, days)| {
		Some(end.map_or(at, |end: DateTimeWithTimeZone| end.max(at)) + Duration::days(days.into()))
	});
	let fixed = grants
		.iter()
		.filter_map(|(_, term)| match term {
			Term::Until(at) => Some(*at),
			_ => None,
		})
		.max();
	match stacked.max(fixed) {
		Some(end) if end > now => Held::Until(end),
		_ => Held::Gone,
	}
}

/// What `settle` did to one cosmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settled {
	Added(Held),
	Changed(Held),
	Removed,
	Unchanged,
}

pub(crate) async fn record(
	db: &impl ConnectionTrait,
	player_id: i32,
	cosmetic_ids: &[i32],
	provider: TransactionProvider,
	transaction_id: Option<i32>,
	transaction_line_id: Option<i64>,
	term: Term,
) -> Result<(), DbErr> {
	if cosmetic_ids.is_empty() {
		return Ok(());
	}

	lock_players(db, [player_id]).await?;
	let (days, ends_at) = term.columns();
	OwnershipGrant::insert_many(cosmetic_ids.iter().map(|&cosmetic_id| {
		ownership_grant::ActiveModel {
			id: ActiveValue::NotSet,
			player_id: Set(player_id),
			cosmetic_id: Set(cosmetic_id),
			provider: Set(provider.clone()),
			transaction_id: Set(transaction_id),
			transaction_line_id: Set(transaction_line_id),
			days: Set(days),
			granted_at: ActiveValue::NotSet,
			active: Set(true),
			ends_at: Set(ends_at),
		}
	}))
	.exec_without_returning(db)
	.await?;

	Ok(())
}

/// Turns the grants of these lines on or off, returning the ones that moved.
pub(crate) async fn set_lines_active(
	db: &impl ConnectionTrait,
	line_ids: &[i64],
	active: bool,
) -> Result<Vec<ownership_grant::Model>, DbErr> {
	if line_ids.is_empty() {
		return Ok(Vec::new());
	}

	let players = OwnershipGrant::find()
		.select_only()
		.column(ownership_grant::Column::PlayerId)
		.distinct()
		.filter(ownership_grant::Column::TransactionLineId.is_in(line_ids.to_vec()))
		.into_tuple::<i32>()
		.all(db)
		.await?;
	lock_players(db, players).await?;

	OwnershipGrant::update_many()
		.col_expr(ownership_grant::Column::Active, Expr::value(active))
		.filter(ownership_grant::Column::TransactionLineId.is_in(line_ids.to_vec()))
		.filter(ownership_grant::Column::Active.eq(!active))
		.exec_with_returning(db)
		.await
}

pub(crate) async fn lock_players(
	db: &impl ConnectionTrait,
	player_ids: impl IntoIterator<Item = i32>,
) -> Result<(), DbErr> {
	let mut ids: Vec<i32> = player_ids.into_iter().collect();
	ids.sort_unstable();
	ids.dedup();
	for id in ids {
		db.execute(Statement::from_sql_and_values(
			db.get_database_backend(),
			"SELECT pg_advisory_xact_lock(hashtext('player_ownership'), $1)",
			[id.into()],
		))
		.await?;
	}
	Ok(())
}

/// Brings `player_owned_cosmetic` in line with the player's active grants.
pub(crate) async fn settle(
	db: &impl ConnectionTrait,
	player_id: i32,
	cosmetic_ids: &[i32],
) -> Result<HashMap<i32, Settled>, DbErr> {
	let ids: Vec<i32> = cosmetic_ids
		.iter()
		.copied()
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	lock_players(db, [player_id]).await?;

	let mut grants: HashMap<i32, Vec<ownership_grant::Model>> = HashMap::new();
	for grant in OwnershipGrant::find()
		.filter(ownership_grant::Column::PlayerId.eq(player_id))
		.filter(ownership_grant::Column::CosmeticId.is_in(ids.clone()))
		.filter(ownership_grant::Column::Active.eq(true))
		.order_by_asc(ownership_grant::Column::GrantedAt)
		.order_by_asc(ownership_grant::Column::Id)
		.all(db)
		.await?
	{
		grants.entry(grant.cosmetic_id).or_default().push(grant);
	}

	let rows: HashMap<i32, player_owned_cosmetic::Model> = PlayerOwnedCosmetic::find()
		.filter(player_owned_cosmetic::Column::PlayerId.eq(player_id))
		.filter(player_owned_cosmetic::Column::CosmeticId.is_in(ids.clone()))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.cosmetic_id, row))
		.collect();

	let now = Utc::now().fixed_offset();
	let mut settled = HashMap::with_capacity(ids.len());
	for cosmetic_id in ids {
		let own = grants.remove(&cosmetic_id).unwrap_or_default();
		let held = held(
			&own.iter()
				.map(|grant| (grant.granted_at, Term::of(grant)))
				.collect::<Vec<_>>(),
			now,
		);
		let row = rows.get(&cosmetic_id);

		let outcome = match (row, own.last(), held) {
			(None, _, Held::Gone) => Settled::Unchanged,
			(Some(_), _, Held::Gone) => {
				PlayerOwnedCosmetic::delete_many()
					.filter(player_owned_cosmetic::Column::PlayerId.eq(player_id))
					.filter(player_owned_cosmetic::Column::CosmeticId.eq(cosmetic_id))
					.exec(db)
					.await?;
				Settled::Removed
			}
			(Some(row), _, _) if row.expires_at == held.expires_at() => Settled::Unchanged,
			// The newest grant is the one the row is attributed to.
			(row, Some(latest), _) => {
				let active = player_owned_cosmetic::ActiveModel {
					player_id: Set(player_id),
					cosmetic_id: Set(cosmetic_id),
					acquired_via: Set(latest.provider.clone()),
					transaction_id: Set(latest.transaction_id),
					transaction_line_id: Set(latest.transaction_line_id),
					acquired_at: ActiveValue::NotSet,
					expires_at: Set(held.expires_at()),
				};
				if row.is_some() {
					PlayerOwnedCosmetic::update(active).exec(db).await?;
					Settled::Changed(held)
				} else {
					PlayerOwnedCosmetic::insert(active)
						.exec_without_returning(db)
						.await?;
					Settled::Added(held)
				}
			}
			(_, None, _) => Settled::Unchanged,
		};
		settled.insert(cosmetic_id, outcome);
	}

	Ok(settled)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn at(day: i64) -> DateTimeWithTimeZone {
		"2026-01-01T00:00:00Z"
			.parse::<DateTimeWithTimeZone>()
			.unwrap()
			+ Duration::days(day)
	}

	#[test]
	fn rentals_run_back_to_back_and_a_refund_takes_back_its_own_days() {
		// Bought on day 0 for 30 days, extended on day 10 for 30 more.
		let both = [(at(0), Term::Days(30)), (at(10), Term::Days(30))];
		assert_eq!(held(&both, at(20)), Held::Until(at(60)));

		// Refunding the extension leaves the first 30 days.
		assert_eq!(held(&both[..1], at(20)), Held::Until(at(30)));
		// Refunding the first leaves the extension, counted from when it was
		// bought.
		assert_eq!(held(&both[1..], at(20)), Held::Until(at(40)));
	}

	#[test]
	fn a_lapsed_rental_restarts_from_the_new_purchase() {
		let grants = [(at(0), Term::Days(7)), (at(30), Term::Days(7))];
		assert_eq!(held(&grants, at(31)), Held::Until(at(37)));
	}

	#[test]
	fn owning_for_good_wins_and_nothing_left_is_gone() {
		assert_eq!(
			held(&[(at(0), Term::Days(7)), (at(1), Term::Permanent)], at(2)),
			Held::Permanent
		);
		assert_eq!(
			held(&[(at(0), Term::Until(at(30))), (at(1), Term::Permanent)], at(2)),
			Held::Permanent
		);
		assert_eq!(held(&[(at(0), Term::Days(7))], at(8)), Held::Gone);
		assert_eq!(held(&[], at(0)), Held::Gone);
	}

	#[test]
	fn fixed_windows_do_not_stack_and_the_latest_wins() {
		// Two paid cycles, each with its own window that already includes
		// the grace: the renewal does not carry the first window forward.
		let cycles = [(at(0), Term::Until(at(33))), (at(30), Term::Until(at(63)))];
		assert_eq!(held(&cycles, at(31)), Held::Until(at(63)));
		// Refunding the renewal leaves the first cycle's window.
		assert_eq!(held(&cycles[..1], at(31)), Held::Until(at(33)));
		assert_eq!(held(&cycles[..1], at(33)), Held::Gone);
	}

	#[test]
	fn a_rental_and_a_window_give_whichever_ends_later() {
		let rental_longer = [(at(0), Term::Days(40)), (at(0), Term::Until(at(33)))];
		assert_eq!(held(&rental_longer, at(1)), Held::Until(at(40)));

		let window_longer = [(at(0), Term::Days(7)), (at(0), Term::Until(at(33)))];
		assert_eq!(held(&window_longer, at(10)), Held::Until(at(33)));
	}
}
