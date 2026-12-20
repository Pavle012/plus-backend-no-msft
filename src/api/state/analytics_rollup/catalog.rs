use std::collections::{HashMap, HashSet};

use chrono::{Datelike as _, Days, NaiveDate};
use entities::{
	analytics_cosmetic_snapshot, analytics_item_daily, analytics_item_snapshot,
	analytics_slot_snapshot, cosmetic, cosmetic_ownership_event, ownership_grant,
	player_equipped_cosmetic, player_owned_cosmetic,
	prelude::*,
	sea_orm_active_enums::{BodySlot, OwnershipEventKind, TransactionProvider, TransactionStatus},
	transaction, transaction_line,
};
use sea_orm::{
	ActiveValue, ColumnTrait as _, DatabaseTransaction, DbErr, EntityTrait,
	FromQueryResult, JoinType, QueryFilter as _, QuerySelect as _, RelationTrait as _,
	prelude::DateTimeWithTimeZone,
	sea_query::{Alias, Expr, Func, SimpleExpr},
};

use super::day_bounds;
use crate::database::{PURCHASE_PROVIDERS, owned_cosmetic_key};

/// Cosmetic id to the item it belongs to, keyed like `owned_cosmetic_key`.
pub(super) type ItemKeys = HashMap<i32, i32>;

#[derive(Debug, FromQueryResult)]
struct GrantRow {
	player_id: i32,
	cosmetic_id: i32,
	provider: TransactionProvider,
	transaction_line_id: Option<i64>,
	line_total: Option<i64>,
	amount_paid: i64,
}

#[derive(Debug, FromQueryResult)]
struct ReturnRow {
	cosmetic_id: i32,
	player_id: i32,
	transaction_line_id: i64,
	returned_minor: i64,
	status: TransactionStatus,
}

#[derive(Debug, Default)]
struct ItemDay {
	players: HashSet<i32>,
	purchased: HashSet<i32>,
	paid: HashSet<i32>,
	granted: HashSet<i32>,
	event: HashSet<i32>,
	revenue_minor: i64,
	refunded: HashSet<(i32, i64)>,
	charged_back: HashSet<(i32, i64)>,
	refunded_minor: i64,
	charged_back_minor: i64,
}

pub(super) async fn item_keys(txn: &DatabaseTransaction) -> Result<ItemKeys, DbErr> {
	Ok(Cosmetic::find()
		.select_only()
		.column(cosmetic::Column::Id)
		.column_as(owned_cosmetic_key(), "key")
		.into_tuple::<(i32, i32)>()
		.all(txn)
		.await?
		.into_iter()
		.collect())
}

/// The acquisition's own line, falling back to the order total for rows
/// written before lines existed.
fn amount_paid() -> SimpleExpr {
	Func::coalesce([
		Expr::col((transaction_line::Entity, transaction_line::Column::TotalMinor)).into(),
		Expr::col((transaction::Entity, transaction::Column::AmountMinor)).into(),
		Expr::value(0i64),
	])
	.into()
}

/// Splits `total` across `parts`, the first `total % parts` taking a minor unit
/// more so the shares add back up.
fn split(total: i64, parts: usize, index: usize) -> i64 {
	let parts = i64::try_from(parts.max(1)).unwrap_or(i64::MAX);
	let index = i64::try_from(index).unwrap_or(i64::MAX);
	total / parts + i64::from(index < total % parts)
}

/// Each distinct item a line delivered or returned, in a stable order.
fn items_per_line(pairs: impl Iterator<Item = (i64, i32)>) -> HashMap<i64, Vec<i32>> {
	let mut per_line: HashMap<i64, Vec<i32>> = HashMap::new();
	for (line, item) in pairs {
		let items = per_line.entry(line).or_default();
		if !items.contains(&item) {
			items.push(item);
		}
	}
	for items in per_line.values_mut() {
		items.sort_unstable();
	}
	per_line
}

pub(super) async fn item_rows(
	txn: &DatabaseTransaction,
	day: NaiveDate,
	keys: &ItemKeys,
	computed_at: DateTimeWithTimeZone,
) -> Result<Vec<analytics_item_daily::ActiveModel>, DbErr> {
	let (start, end) = day_bounds(day);

	// Grants, not owned rows: a refund deletes the row, and the sale must
	// stay booked on its day however late the refund comes.
	let grants = OwnershipGrant::find()
		.join(JoinType::LeftJoin, ownership_grant::Relation::Transaction.def())
		.join(JoinType::LeftJoin, ownership_grant::Relation::TransactionLine.def())
		.filter(ownership_grant::Column::GrantedAt.gte(start))
		.filter(ownership_grant::Column::GrantedAt.lt(end))
		.select_only()
		.column(ownership_grant::Column::PlayerId)
		.column(ownership_grant::Column::CosmeticId)
		.column(ownership_grant::Column::Provider)
		.column(ownership_grant::Column::TransactionLineId)
		.column_as(transaction_line::Column::TotalMinor, "line_total")
		.column_as(amount_paid(), "amount_paid")
		.into_model::<GrantRow>()
		.all(txn)
		.await?;

	let returns = CosmeticOwnershipEvent::find()
		.inner_join(TransactionLine)
		.filter(cosmetic_ownership_event::Column::Kind.eq(OwnershipEventKind::Revoked))
		.filter(transaction_line::Column::ReturnedAt.gte(start))
		.filter(transaction_line::Column::ReturnedAt.lt(end))
		.select_only()
		.column(cosmetic_ownership_event::Column::CosmeticId)
		.column(cosmetic_ownership_event::Column::PlayerId)
		.column(cosmetic_ownership_event::Column::TransactionLineId)
		.column(transaction_line::Column::ReturnedMinor)
		.column(transaction_line::Column::Status)
		.into_model::<ReturnRow>()
		.all(txn)
		.await?;

	Ok(tally(&grants, &returns, keys)
		.into_iter()
		.map(|(key, item)| analytics_item_daily::ActiveModel {
			day: ActiveValue::Set(day),
			item_key: ActiveValue::Set(key),
			acquisitions: ActiveValue::Set(count(&item.players)),
			acquisitions_paid: ActiveValue::Set(count(&item.paid)),
			acquisitions_free: ActiveValue::Set(
				count(&item.purchased) - count(&item.paid),
			),
			acquisitions_granted: ActiveValue::Set(count(&item.granted)),
			acquisitions_event: ActiveValue::Set(count(&item.event)),
			revenue_minor: ActiveValue::Set(item.revenue_minor),
			refunded: ActiveValue::Set(count(&item.refunded)),
			charged_back: ActiveValue::Set(count(&item.charged_back)),
			refunded_minor: ActiveValue::Set(item.refunded_minor),
			charged_back_minor: ActiveValue::Set(item.charged_back_minor),
			computed_at: ActiveValue::Set(computed_at),
		})
		.collect())
}

fn count<T>(set: &HashSet<T>) -> i32 {
	set.len().try_into().unwrap_or(i32::MAX)
}

fn tally(
	grants: &[GrantRow],
	returns: &[ReturnRow],
	keys: &ItemKeys,
) -> HashMap<i32, ItemDay> {
	let key_of = |cosmetic_id: i32| keys.get(&cosmetic_id).copied().unwrap_or(-cosmetic_id);
	let mut items: HashMap<i32, ItemDay> = HashMap::new();

	for grant in grants {
		let item = items.entry(key_of(grant.cosmetic_id)).or_default();
		item.players.insert(grant.player_id);
		if PURCHASE_PROVIDERS.contains(&grant.provider) {
			item.purchased.insert(grant.player_id);
			// Priced from the line that delivered it, so a free item in a paid
			// basket is not counted as paid.
			if grant.amount_paid > 0 {
				item.paid.insert(grant.player_id);
			}
		}
		match grant.provider {
			TransactionProvider::AdminGrant => {
				item.granted.insert(grant.player_id);
			}
			TransactionProvider::Event | TransactionProvider::GiftCode | TransactionProvider::AccountLink => {
				item.event.insert(grant.player_id);
			}
			_ => {}
		}
	}

	// A line's total is shared evenly between the distinct items it delivered,
	// so a bundle's price lands on its contents and a group's variants once.
	let delivered = items_per_line(grants.iter().filter_map(|grant| {
		Some((grant.transaction_line_id?, key_of(grant.cosmetic_id)))
	}));
	let totals: HashMap<i64, i64> = grants
		.iter()
		.filter_map(|grant| Some((grant.transaction_line_id?, grant.line_total?)))
		.collect();
	for (line, line_items) in &delivered {
		let total = totals.get(line).copied().unwrap_or_default();
		for (index, key) in line_items.iter().enumerate() {
			items.entry(*key).or_default().revenue_minor +=
				split(total, line_items.len(), index);
		}
	}

	let returned = items_per_line(
		returns
			.iter()
			.map(|row| (row.transaction_line_id, key_of(row.cosmetic_id))),
	);
	let mut seen = HashSet::new();
	for row in returns {
		let key = key_of(row.cosmetic_id);
		if !seen.insert((row.transaction_line_id, key)) {
			continue;
		}
		let line_items = returned
			.get(&row.transaction_line_id)
			.map_or(&[][..], Vec::as_slice);
		let index = line_items.iter().position(|item| *item == key).unwrap_or(0);
		let amount = split(row.returned_minor, line_items.len(), index);
		let item = items.entry(key).or_default();

		if matches!(row.status, TransactionStatus::Chargeback) {
			item.charged_back.insert((row.player_id, row.transaction_line_id));
			item.charged_back_minor += amount;
		} else {
			item.refunded.insert((row.player_id, row.transaction_line_id));
			item.refunded_minor += amount;
		}
	}

	items
}

pub(super) fn week_start(day: NaiveDate) -> NaiveDate {
	let back = u64::from(day.weekday().num_days_from_monday());
	day.checked_sub_days(Days::new(back)).unwrap_or(day)
}

pub(super) struct Snapshot {
	pub items: Vec<analytics_item_snapshot::ActiveModel>,
	pub cosmetics: Vec<analytics_cosmetic_snapshot::ActiveModel>,
	pub slots: Vec<analytics_slot_snapshot::ActiveModel>,
}

/// Whether the week already has a snapshot computed after `at`.
pub(super) async fn snapshot_since(
	txn: &DatabaseTransaction,
	week: NaiveDate,
	at: DateTimeWithTimeZone,
) -> Result<bool, DbErr> {
	Ok(AnalyticsItemSnapshot::find()
		.filter(analytics_item_snapshot::Column::WeekStart.eq(week))
		.filter(analytics_item_snapshot::Column::ComputedAt.gt(at))
		.one(txn)
		.await?
		.is_some())
}

/// Past weeks cannot be reconstructed, so only the current week is written.
pub(super) async fn snapshot_rows(
	txn: &DatabaseTransaction,
	week: NaiveDate,
	computed_at: DateTimeWithTimeZone,
) -> Result<Snapshot, DbErr> {
	let item_owners: HashMap<i32, i64> = PlayerOwnedCosmetic::find()
		.inner_join(Cosmetic)
		.select_only()
		.column_as(owned_cosmetic_key(), "key")
		.column_as(
			Expr::expr(Func::count_distinct(Expr::col((
				player_owned_cosmetic::Entity,
				player_owned_cosmetic::Column::PlayerId,
			)))),
			"total",
		)
		.group_by(Expr::col(Alias::new("key")))
		.into_tuple::<(i32, i64)>()
		.all(txn)
		.await?
		.into_iter()
		.collect();

	let item_equipped: HashMap<i32, i64> = PlayerEquippedCosmetic::find()
		.inner_join(Cosmetic)
		.select_only()
		.column_as(owned_cosmetic_key(), "key")
		.column_as(
			Expr::expr(Func::count_distinct(Expr::col((
				player_equipped_cosmetic::Entity,
				player_equipped_cosmetic::Column::PlayerId,
			)))),
			"total",
		)
		.group_by(Expr::col(Alias::new("key")))
		.into_tuple::<(i32, i64)>()
		.all(txn)
		.await?
		.into_iter()
		.collect();

	let cosmetic_owners = PlayerOwnedCosmetic::find()
		.select_only()
		.column_as(player_owned_cosmetic::Column::CosmeticId, "key")
		.column_as(player_owned_cosmetic::Column::PlayerId.count(), "total")
		.group_by(player_owned_cosmetic::Column::CosmeticId)
		.into_tuple::<(i32, i64)>()
		.all(txn)
		.await?;

	let cosmetic_equipped: HashMap<i32, i64> = PlayerEquippedCosmetic::find()
		.select_only()
		.column_as(player_equipped_cosmetic::Column::CosmeticId, "key")
		.column_as(player_equipped_cosmetic::Column::PlayerId.count(), "total")
		.group_by(player_equipped_cosmetic::Column::CosmeticId)
		.into_tuple::<(i32, i64)>()
		.all(txn)
		.await?
		.into_iter()
		.collect();

	let narrow = |total: i64| total.try_into().unwrap_or(i32::MAX);

	let items = item_owners
		.iter()
		.map(|(&key, &owners)| analytics_item_snapshot::ActiveModel {
			week_start: ActiveValue::Set(week),
			item_key: ActiveValue::Set(key),
			owners: ActiveValue::Set(narrow(owners)),
			equipped: ActiveValue::Set(narrow(
				item_equipped.get(&key).copied().unwrap_or_default(),
			)),
			computed_at: ActiveValue::Set(computed_at),
		})
		.collect();

	let cosmetics = cosmetic_owners
		.into_iter()
		.map(|(cosmetic_id, owners)| analytics_cosmetic_snapshot::ActiveModel {
			week_start: ActiveValue::Set(week),
			cosmetic_id: ActiveValue::Set(cosmetic_id),
			owners: ActiveValue::Set(narrow(owners)),
			equipped: ActiveValue::Set(narrow(
				cosmetic_equipped.get(&cosmetic_id).copied().unwrap_or_default(),
			)),
			computed_at: ActiveValue::Set(computed_at),
		})
		.collect();

	let slots = PlayerEquippedCosmetic::find()
		.select_only()
		.column(player_equipped_cosmetic::Column::Slot)
		.column_as(player_equipped_cosmetic::Column::PlayerId.count(), "total")
		.group_by(player_equipped_cosmetic::Column::Slot)
		.into_tuple::<(BodySlot, i64)>()
		.all(txn)
		.await?
		.into_iter()
		.map(|(slot, equipped)| analytics_slot_snapshot::ActiveModel {
			week_start: ActiveValue::Set(week),
			slot: ActiveValue::Set(slot),
			equipped_players: ActiveValue::Set(narrow(equipped)),
			computed_at: ActiveValue::Set(computed_at),
		})
		.collect();

	Ok(Snapshot {
		items,
		cosmetics,
		slots,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn grant(
		player_id: i32,
		cosmetic_id: i32,
		provider: TransactionProvider,
		line: Option<(i64, i64)>,
	) -> GrantRow {
		GrantRow {
			player_id,
			cosmetic_id,
			provider,
			transaction_line_id: line.map(|(id, _)| id),
			line_total: line.map(|(_, total)| total),
			amount_paid: line.map_or(0, |(_, total)| total),
		}
	}

	#[test]
	fn variants_of_one_group_count_once_and_split_revenue_by_item() {
		// Cosmetics 1 and 2 are variants of group 10; 3 stands alone.
		let keys: ItemKeys = [(1, 10), (2, 10), (3, -3)].into_iter().collect();
		let grants = [
			// One bundle line of 1001 delivering both variants and the standalone.
			grant(7, 1, TransactionProvider::Paynow, Some((50, 1001))),
			grant(7, 2, TransactionProvider::Paynow, Some((50, 1001))),
			grant(7, 3, TransactionProvider::Paynow, Some((50, 1001))),
			grant(8, 1, TransactionProvider::AdminGrant, None),
			grant(9, 2, TransactionProvider::Polyfrost, Some((51, 0))),
		];

		let items = tally(&grants, &[], &keys);
		let group = &items[&10];
		let standalone = &items[&-3];

		assert_eq!(count(&group.players), 3);
		assert_eq!(count(&group.paid), 1);
		assert_eq!(count(&group.purchased) - count(&group.paid), 1);
		assert_eq!(count(&group.granted), 1);
		assert_eq!(group.revenue_minor + standalone.revenue_minor, 1001);
		assert_eq!((group.revenue_minor, standalone.revenue_minor), (500, 501));
		assert_eq!(count(&standalone.players), 1);
	}

	#[test]
	fn a_returned_line_is_split_across_its_items() {
		let keys: ItemKeys = [(1, 10), (2, 10), (3, -3)].into_iter().collect();
		let returns = [1, 2, 3].map(|cosmetic_id| ReturnRow {
			cosmetic_id,
			player_id: 7,
			transaction_line_id: 50,
			returned_minor: 1000,
			status: TransactionStatus::Refunded,
		});

		let items = tally(&[], &returns, &keys);

		assert_eq!(count(&items[&10].refunded), 1);
		assert_eq!(items[&10].refunded_minor + items[&-3].refunded_minor, 1000);
	}
}
