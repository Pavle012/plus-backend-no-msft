use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportTicketStatus},
	support_staff_status,
	support_tickets
};
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	QueryTrait,
	Set,
	TransactionTrait,
	sea_query::{OnConflict, SelectStatement}
};
use serde_json::json;

use crate::api::{
	ApiState,
	support::{SupportError, SupportResult, ownership}
};

const MAX_NOTE_CHARS: usize = 500;
pub(super) const AWAY_RELEASE: &str = "away_release";

pub(super) async fn is_away(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<bool, DbErr> {
	let now = Utc::now().fixed_offset();
	Ok(SupportStaffStatus::find_by_id(user_id)
		.one(db)
		.await?
		.and_then(|status| status.away_until)
		.is_some_and(|until| until > now))
}

pub(super) fn away_users(at: DateTime<FixedOffset>) -> SelectStatement {
	SupportStaffStatus::find()
		.select_only()
		.column(support_staff_status::Column::UserId)
		.filter(support_staff_status::Column::AwayUntil.gt(at))
		.into_query()
}

pub(super) enum AwayChange {
	Keep,
	Until(DateTime<FixedOffset>),
	Back
}

pub(super) fn clean_note(note: Option<String>) -> SupportResult<Option<String>> {
	let note = note
		.map(|note| note.trim().to_owned())
		.filter(|note| !note.is_empty());
	if note
		.as_ref()
		.is_some_and(|note| note.chars().count() > MAX_NOTE_CHARS)
	{
		return Err(SupportError::invalid(
			"away_note can be at most 500 characters"
		));
	}
	Ok(note)
}

pub(super) async fn set_away(
	state: &ApiState,
	user_id: i32,
	change: AwayChange,
	note: Option<Option<String>>
) -> SupportResult<()> {
	let now = Utc::now().fixed_offset();
	if let AwayChange::Until(until) = change
		&& until <= now
	{
		return Err(SupportError::invalid("away_until must be in the future"));
	}
	let note = note.map(clean_note).transpose()?;
	let txn = state.database.begin().await?;
	let current = SupportStaffStatus::find_by_id(user_id)
		.lock_exclusive()
		.one(&txn)
		.await?;
	let was_away = current
		.as_ref()
		.and_then(|status| status.away_until)
		.is_some_and(|until| until > now);
	let (away_until, away_note) = match change {
		AwayChange::Back => (None, None),
		AwayChange::Until(until) => (
			Some(until),
			note.unwrap_or_else(|| {
				current
					.as_ref()
					.filter(|_| was_away)
					.and_then(|status| status.away_note.clone())
			})
		),
		AwayChange::Keep => {
			if !was_away {
				if note.is_some() {
					return Err(SupportError::invalid(
						"Set away_until to go away before adding a note"
					));
				}
				return Ok(());
			}
			(
				current.as_ref().and_then(|status| status.away_until),
				note.unwrap_or_else(|| {
					current.as_ref().and_then(|status| status.away_note.clone())
				})
			)
		}
	};
	SupportStaffStatus::insert(support_staff_status::ActiveModel {
		user_id: Set(user_id),
		away_until: Set(away_until),
		away_note: Set(away_note),
		notify: Set(json!({})),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(support_staff_status::Column::UserId)
			.update_columns([
				support_staff_status::Column::AwayUntil,
				support_staff_status::Column::AwayNote
			])
			.to_owned()
	)
	.exec_without_returning(&txn)
	.await?;
	let mut released = Vec::new();
	if !was_away && matches!(change, AwayChange::Until(_)) {
		let claimed = SupportTickets::find()
			.filter(support_tickets::Column::AssigneeId.eq(user_id))
			.filter(support_tickets::Column::Assignment.eq(SupportAssignment::Claimed))
			.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
			.lock_exclusive()
			.all(&txn)
			.await?;
		for ticket in claimed {
			released.push(
				ownership::release(
					&txn,
					ticket,
					Some(user_id),
					AWAY_RELEASE,
					Some("away")
				)
				.await?
			);
		}
	}
	txn.commit().await?;
	for ticket in &released {
		state.support_runtime.staff_events().ticket_updated(ticket);
	}
	Ok(())
}
