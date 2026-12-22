use chrono::Utc;
use entities::{
	prelude::SupportReadLog,
	sea_orm_active_enums::SupportReadVia,
	support_read_log
};
use sea_orm::{ConnectionTrait, EntityTrait, Set};
use uuid::Uuid;

use crate::api::support::staff::access::SupportStaff;

pub(in crate::api) const MAX_TICKETS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum Reach {
	One,
	Many
}

pub(in crate::api) fn logged(full_view: bool, reach: Reach) -> bool {
	reach == Reach::Many || !full_view
}

pub(in crate::api) fn ticket_list(
	ticket_ids: impl IntoIterator<Item = Uuid>
) -> Vec<Uuid> {
	let mut ids: Vec<Uuid> = ticket_ids.into_iter().collect();
	ids.sort_unstable();
	ids.dedup();
	ids.truncate(MAX_TICKETS);
	ids
}

pub(in crate::api) async fn record(
	db: &impl ConnectionTrait,
	actor_user_id: Option<i32>,
	via: SupportReadVia,
	route: &str,
	ticket_ids: impl IntoIterator<Item = Uuid>
) {
	let row = support_read_log::ActiveModel {
		actor_user_id: Set(actor_user_id),
		via: Set(via),
		route: Set(route.to_owned()),
		ticket_ids: Set(ticket_list(ticket_ids)),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	};
	if let Err(error) = SupportReadLog::insert(row).exec(db).await {
		tracing::error!(%error, route, "couldn't log a support read");
	}
}

pub(in crate::api) async fn panel_read(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	route: &str,
	reach: Reach,
	ticket_ids: impl IntoIterator<Item = Uuid>
) {
	if !logged(staff.full_view(), reach) {
		return;
	}
	record(
		db,
		Some(staff.user.id),
		SupportReadVia::Panel,
		route,
		ticket_ids
	)
	.await;
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{MAX_TICKETS, Reach, logged, ticket_list};

	#[test]
	fn lists_are_always_logged_and_single_tickets_only_for_maintainers() {
		assert!(logged(true, Reach::Many));
		assert!(logged(false, Reach::Many));
		assert!(logged(false, Reach::One));
		assert!(!logged(true, Reach::One));
	}

	#[test]
	fn ticket_ids_are_deduplicated_and_capped() {
		let one = Uuid::from_u128(1);
		assert_eq!(ticket_list([one, one, Uuid::from_u128(2)]).len(), 2);
		let many = (0..(MAX_TICKETS as u128 + 20)).map(Uuid::from_u128);
		assert_eq!(ticket_list(many).len(), MAX_TICKETS);
	}
}
