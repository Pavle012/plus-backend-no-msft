//! What a player owns, worked out from every grant they hold.
//!
//! Each purchase or admin grant is one `ownership_grant` row: for good, for
//! some days, or until a fixed time. `player_owned_cosmetic` is kept equal to
//! what the active grants add up to, so refunding one purchase takes back
//! exactly what it bought.

use std::collections::{HashMap, HashSet};

use chrono::{Duration, Utc};
use entities::{
	cosmetic, cosmetic_ownership_event, ownership_grant, player_owned_cosmetic, prelude::*,
	sea_orm_active_enums::{OwnershipEventKind, TransactionProvider},
	transaction, transaction_line,
};
use sea_orm::{
	ActiveValue, DbErr, QueryOrder as _, QuerySelect as _, Set, Statement, prelude::*,
	sea_query::OnConflict,
};

/// Rows per multi-row insert, so the widest (10 columns) stays under
/// PostgreSQL's 65535 bind limit.
const INSERT_BATCH: usize = 5000;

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

/// Gives each variant of a group to everyone who owns the whole group, and
/// returns what each player now holds that they did not. A purchase owns the
/// group when its line sold the group, or sold the cosmetic before it was
/// grouped; bundle lines never do. A grant with no line (admin, gift code,
/// event) owns it when it holds every variant that existed when it was made,
/// as granting the group did, unless it came from a subscription, which
/// grants a bundle's cosmetics. Each copy keeps its transaction, line, term
/// and active flag, so refunds, revokes, chargebacks and rentals treat it
/// like the grant it came from. Lock the group row first.
pub(crate) async fn fill_group(
	db: &impl ConnectionTrait,
	group_id: i32,
) -> Result<HashMap<i32, Vec<i32>>, DbErr> {
	let mut created: Vec<(i32, DateTimeWithTimeZone)> = Cosmetic::find()
		.select_only()
		.column(cosmetic::Column::Id)
		.column(cosmetic::Column::CreatedAt)
		.filter(cosmetic::Column::GroupId.eq(group_id))
		.into_tuple()
		.all(db)
		.await?;
	created.sort_unstable();
	if created.len() < 2 {
		return Ok(HashMap::new());
	}
	let variants: Vec<i32> = created.iter().map(|&(id, _)| id).collect();

	// Before reading grants, so a refund or revoke in flight is seen.
	let owners: Vec<i32> = OwnershipGrant::find()
		.select_only()
		.column(ownership_grant::Column::PlayerId)
		.distinct()
		.filter(ownership_grant::Column::CosmeticId.is_in(variants.clone()))
		.into_tuple()
		.all(db)
		.await?;
	lock_players(db, owners).await?;

	let mut purchases: HashMap<(i32, Option<i32>, Option<i64>), Vec<ownership_grant::Model>> =
		HashMap::new();
	for grant in OwnershipGrant::find()
		.filter(ownership_grant::Column::CosmeticId.is_in(variants.clone()))
		.order_by_asc(ownership_grant::Column::Id)
		.all(db)
		.await?
	{
		purchases
			.entry((grant.player_id, grant.transaction_id, grant.transaction_line_id))
			.or_default()
			.push(grant);
	}

	let line_ids: HashSet<i64> = purchases.keys().filter_map(|&(_, _, line)| line).collect();
	let group_lines: HashSet<i64> = TransactionLine::find()
		.filter(transaction_line::Column::Id.is_in(line_ids))
		.all(db)
		.await?
		.into_iter()
		.filter(|line| {
			line.bundle_id.is_none()
				&& (line.cosmetic_group_id == Some(group_id)
					|| line.cosmetic_id.is_some_and(|id| variants.contains(&id)))
		})
		.map(|line| line.id)
		.collect();
	let unlined: HashSet<i32> = purchases
		.keys()
		.filter(|&&(_, _, line)| line.is_none())
		.filter_map(|&(_, transaction, _)| transaction)
		.collect();
	let subscriptions: HashSet<i32> = Transaction::find()
		.select_only()
		.column(transaction::Column::Id)
		.filter(transaction::Column::Id.is_in(unlined))
		.filter(transaction::Column::SubscriptionId.is_not_null())
		.into_tuple()
		.all(db)
		.await?
		.into_iter()
		.collect();

	let mut copies = Vec::new();
	let mut events = Vec::new();
	let mut touched: HashMap<i32, Vec<i32>> = HashMap::new();
	for grants in purchases.values() {
		let template = &grants[0];
		let held: HashSet<i32> = grants.iter().map(|grant| grant.cosmetic_id).collect();
		let whole_group = match template.transaction_line_id {
			Some(line) => group_lines.contains(&line),
			None if template.transaction_id.is_some_and(|id| subscriptions.contains(&id)) => false,
			None => held_whole_group(&created, &held, template.granted_at),
		};
		if !whole_group {
			continue;
		}
		let gaps: Vec<i32> = variants
			.iter()
			.copied()
			.filter(|variant| !held.contains(variant))
			.collect();
		if gaps.is_empty() {
			continue;
		}
		touched.entry(template.player_id).or_default().extend(&gaps);
		copies.extend(gaps.iter().map(|&variant| ownership_grant::ActiveModel {
			id: ActiveValue::NotSet,
			player_id: Set(template.player_id),
			cosmetic_id: Set(variant),
			provider: Set(template.provider.clone()),
			transaction_id: Set(template.transaction_id),
			transaction_line_id: Set(template.transaction_line_id),
			days: Set(template.days),
			granted_at: Set(template.granted_at),
			active: Set(template.active),
			ends_at: Set(template.ends_at),
		}));
		if template.active {
			events.push((template.clone(), gaps));
		}
	}
	if copies.is_empty() {
		return Ok(HashMap::new());
	}

	for chunk in copies.chunks(INSERT_BATCH) {
		OwnershipGrant::insert_many(chunk.to_vec()).exec_without_returning(db).await?;
	}
	let given: HashMap<i32, Vec<i32>> = settle_many(db, &touched)
		.await?
		.into_iter()
		.map(|(player_id, settled)| {
			let added = settled
				.into_iter()
				.filter(|(_, settled)| matches!(settled, Settled::Added(_) | Settled::Changed(_)))
				.map(|(id, _)| id)
				.collect::<Vec<_>>();
			(player_id, added)
		})
		.filter(|(_, added)| !added.is_empty())
		.collect();
	let events: Vec<cosmetic_ownership_event::ActiveModel> = events
		.into_iter()
		.flat_map(|(template, gaps)| {
			let added = given.get(&template.player_id).cloned().unwrap_or_default();
			gaps.into_iter()
				.filter(move |variant| added.contains(variant))
				.map(move |cosmetic_id| cosmetic_ownership_event::ActiveModel {
					player_id: Set(template.player_id),
					cosmetic_id: Set(cosmetic_id),
					kind: Set(OwnershipEventKind::Granted),
					provider: Set(template.provider.clone()),
					transaction_id: Set(template.transaction_id),
					transaction_line_id: Set(template.transaction_line_id),
					expires_at: Set(template.ends_at),
					..Default::default()
				})
		})
		.collect();
	for chunk in events.chunks(INSERT_BATCH) {
		CosmeticOwnershipEvent::insert_many(chunk.to_vec()).exec_without_returning(db).await?;
	}
	Ok(given)
}

/// Whether a grant made at `granted_at` holding `held` got every variant
/// that existed then.
fn held_whole_group(
	created: &[(i32, DateTimeWithTimeZone)],
	held: &HashSet<i32>,
	granted_at: DateTimeWithTimeZone,
) -> bool {
	let mut existed = created.iter().filter(|&&(_, at)| at <= granted_at).peekable();
	existed.peek().is_some() && existed.all(|(id, _)| held.contains(id))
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
	if ids.is_empty() {
		return Ok(());
	}
	ids.sort_unstable();
	ids.dedup();
	// One round trip; the sorted subquery keeps every caller locking in id order.
	db.execute(Statement::from_sql_and_values(
		db.get_database_backend(),
		"SELECT count(pg_advisory_xact_lock(hashtext('player_ownership'), id)) \
		 FROM (SELECT unnest($1::int4[]) AS id ORDER BY id) AS players",
		[ids.into()],
	))
	.await?;
	Ok(())
}

/// Brings `player_owned_cosmetic` in line with the player's active grants.
pub(crate) async fn settle(
	db: &impl ConnectionTrait,
	player_id: i32,
	cosmetic_ids: &[i32],
) -> Result<HashMap<i32, Settled>, DbErr> {
	let wanted = HashMap::from([(player_id, cosmetic_ids.to_vec())]);
	Ok(settle_many(db, &wanted).await?.remove(&player_id).unwrap_or_default())
}

/// `settle` for many players at once, in a fixed number of queries.
pub(crate) async fn settle_many(
	db: &impl ConnectionTrait,
	wanted: &HashMap<i32, Vec<i32>>,
) -> Result<HashMap<i32, HashMap<i32, Settled>>, DbErr> {
	let wanted: HashMap<i32, HashSet<i32>> = wanted
		.iter()
		.filter(|(_, ids)| !ids.is_empty())
		.map(|(&player_id, ids)| (player_id, ids.iter().copied().collect()))
		.collect();
	if wanted.is_empty() {
		return Ok(HashMap::new());
	}
	lock_players(db, wanted.keys().copied()).await?;
	let players: Vec<i32> = wanted.keys().copied().collect();
	let ids: Vec<i32> = wanted.values().flatten().copied().collect::<HashSet<_>>().into_iter().collect();
	let wants = |player_id: i32, cosmetic_id: i32| {
		wanted.get(&player_id).is_some_and(|ids| ids.contains(&cosmetic_id))
	};

	let mut grants: HashMap<(i32, i32), Vec<ownership_grant::Model>> = HashMap::new();
	for grant in OwnershipGrant::find()
		.filter(ownership_grant::Column::PlayerId.is_in(players.clone()))
		.filter(ownership_grant::Column::CosmeticId.is_in(ids.clone()))
		.filter(ownership_grant::Column::Active.eq(true))
		.order_by_asc(ownership_grant::Column::GrantedAt)
		.order_by_asc(ownership_grant::Column::Id)
		.all(db)
		.await?
	{
		if wants(grant.player_id, grant.cosmetic_id) {
			grants.entry((grant.player_id, grant.cosmetic_id)).or_default().push(grant);
		}
	}

	let rows: HashMap<(i32, i32), player_owned_cosmetic::Model> = PlayerOwnedCosmetic::find()
		.filter(player_owned_cosmetic::Column::PlayerId.is_in(players))
		.filter(player_owned_cosmetic::Column::CosmeticId.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.filter(|row| wants(row.player_id, row.cosmetic_id))
		.map(|row| ((row.player_id, row.cosmetic_id), row))
		.collect();

	let now = Utc::now().fixed_offset();
	let mut settled: HashMap<i32, HashMap<i32, Settled>> = HashMap::with_capacity(wanted.len());
	let mut upserts = Vec::new();
	let mut removed: HashMap<i32, Vec<i32>> = HashMap::new();
	for (&player_id, cosmetic_ids) in &wanted {
		for &cosmetic_id in cosmetic_ids {
			let own = grants.remove(&(player_id, cosmetic_id)).unwrap_or_default();
			let held = held(
				&own.iter()
					.map(|grant| (grant.granted_at, Term::of(grant)))
					.collect::<Vec<_>>(),
				now,
			);
			let row = rows.get(&(player_id, cosmetic_id));

			let outcome = match (row, own.last(), held) {
				(None, _, Held::Gone) => Settled::Unchanged,
				(Some(_), _, Held::Gone) => {
					removed.entry(player_id).or_default().push(cosmetic_id);
					Settled::Removed
				}
				(Some(row), _, _) if row.expires_at == held.expires_at() => Settled::Unchanged,
				// The newest grant is the one the row is attributed to.
				(row, Some(latest), _) => {
					upserts.push(player_owned_cosmetic::ActiveModel {
						player_id: Set(player_id),
						cosmetic_id: Set(cosmetic_id),
						acquired_via: Set(latest.provider.clone()),
						transaction_id: Set(latest.transaction_id),
						transaction_line_id: Set(latest.transaction_line_id),
						acquired_at: ActiveValue::NotSet,
						expires_at: Set(held.expires_at()),
					});
					if row.is_some() { Settled::Changed(held) } else { Settled::Added(held) }
				}
				(_, None, _) => Settled::Unchanged,
			};
			settled.entry(player_id).or_default().insert(cosmetic_id, outcome);
		}
	}

	for (player_id, cosmetic_ids) in removed {
		PlayerOwnedCosmetic::delete_many()
			.filter(player_owned_cosmetic::Column::PlayerId.eq(player_id))
			.filter(player_owned_cosmetic::Column::CosmeticId.is_in(cosmetic_ids))
			.exec(db)
			.await?;
	}
	// `acquired_at` is left out of the update, so a changed row keeps it.
	for chunk in upserts.chunks(INSERT_BATCH) {
		PlayerOwnedCosmetic::insert_many(chunk.to_vec())
			.on_conflict(
				OnConflict::columns([
					player_owned_cosmetic::Column::PlayerId,
					player_owned_cosmetic::Column::CosmeticId,
				])
				.update_columns([
					player_owned_cosmetic::Column::AcquiredVia,
					player_owned_cosmetic::Column::TransactionId,
					player_owned_cosmetic::Column::TransactionLineId,
					player_owned_cosmetic::Column::ExpiresAt,
				])
				.to_owned(),
			)
			.exec_without_returning(db)
			.await?;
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
	fn only_grants_of_the_whole_group_get_new_variants() {
		let created = [(1, at(0)), (2, at(0)), (3, at(5))];
		let whole = |held: &[i32], day| held_whole_group(&created, &held.iter().copied().collect(), at(day));
		assert!(whole(&[1, 2], 1));
		assert!(whole(&[1, 2, 3], 6));
		// Granted one variant of the group, not the group.
		assert!(!whole(&[1], 1));
		assert!(!whole(&[1, 2], 6));
		// Granted before the group existed.
		assert!(!whole(&[], -1));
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
