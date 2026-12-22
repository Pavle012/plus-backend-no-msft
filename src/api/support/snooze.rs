use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportAuthorKind, SupportTicketStatus},
	support_messages,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::{LockBehavior, LockType}
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_value};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportResult,
			agent::tracked,
			contacts,
			copy,
			events,
			messages::{self, NewMessage},
			player::announce_ticket,
			push::{Audience, PushKind},
			staff::access::owner_of
		}
	},
	utils::encryption::MessageCipher
};

const BATCH: u64 = 100;
pub(super) const EVENT_KIND: &str = "snooze";
pub(super) const WAKE_SNOOZE_END: &str = "snooze_end";
pub(super) const WAKE_RELEASE: &str = "release";
pub(super) const ENDED_BY_TIME: &str = "time";
pub(super) const ENDED_BY_RELEASE: &str = "release";
pub(super) const ENDED_BY_REPLY: &str = "contact_reply";
pub(super) const ENDED_BY_SHIPPED: &str = "shipped";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(in crate::api) struct SnoozeRelease {
	pub(in crate::api) project_id: Uuid,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(in crate::api) mod_id: Option<String>,
	pub(in crate::api) version: String
}

impl SnoozeRelease {
	pub(super) fn of(ticket: &support_tickets::Model) -> Option<Self> {
		ticket
			.snooze_release
			.clone()
			.and_then(|value| from_value(value).ok())
	}

	pub(super) fn stored(&self) -> Value { to_value(self).unwrap_or(Value::Null) }
}

pub(super) fn set_event(
	until: Option<DateTime<FixedOffset>>,
	release: Option<&SnoozeRelease>
) -> Value {
	json!({ "action": "set", "until": until, "release": release })
}

pub(super) struct Ended {
	pub(super) ticket: support_tickets::Model,
	pub(super) note: support_messages::Model,
	pub(super) moved: bool,
	pub(super) wake: Option<&'static str>
}

pub(super) async fn end(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	reason: &'static str
) -> Result<Ended, DbErr> {
	let previous = ticket.status;
	let reopen = previous == SupportTicketStatus::OnHold && ticket.incident_id.is_none();
	let agent = ticket.assignment == Some(SupportAssignment::Agent);
	let wake = agent.then_some(
		if reason == ENDED_BY_TIME {
			WAKE_SNOOZE_END
		} else {
			WAKE_RELEASE
		}
	);
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.snoozed_until = Set(None);
	active.snooze_release = Set(None);
	active.updated_at = Set(now);
	if reopen {
		active.status = Set(SupportTicketStatus::Open);
		active.pending_since = Set(None);
		active.reminded_at = Set(None);
		active.greeting_hold_at = Set(None);
	}
	let updated = active.update(db).await?;
	let mut data = json!({ "action": "ended", "reason": reason });
	if let Some(wake) = wake {
		data["wake"] = wake.into();
	}
	events::write(db, updated.id, None, EVENT_KIND, data).await?;
	if reopen {
		events::write(
			db,
			updated.id,
			None,
			"status",
			json!({ "from": previous, "to": SupportTicketStatus::Open, "reason": "snooze_end" })
		)
		.await?;
	}
	let note = messages::system_note(
		db,
		cipher,
		updated.id,
		if reopen {
			copy::SNOOZE_ENDED_REOPENED
		} else {
			copy::SNOOZE_ENDED
		}
	)
	.await?;
	Ok(Ended {
		ticket: updated,
		note,
		moved: reopen,
		wake
	})
}

pub(super) async fn end_tracked(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	key: &str,
	version: &str,
	reason: &'static str
) -> SupportResult<Ended> {
	let done = tracked::reconcile(db, ticket, None, None).await?;
	let wake = (done.ticket.assignment == Some(SupportAssignment::Agent))
		.then_some(WAKE_RELEASE);
	let mut data = json!({ "action": "ended", "reason": reason, "key": key });
	if let Some(wake) = wake {
		data["wake"] = wake.into();
	}
	events::write(db, done.ticket.id, None, EVENT_KIND, data).await?;
	let note = messages::insert(db, cipher, NewMessage {
		ticket_id: done.ticket.id,
		author_kind: Some(SupportAuthorKind::System),
		content: &copy::tracked_release_reached(key, version, done.moved),
		internal: true,
		to_agent: true,
		..Default::default()
	})
	.await?;
	Ok(Ended {
		ticket: done.ticket,
		note,
		moved: done.moved,
		wake
	})
}

/// Whether a snooze or tracked releases still hold the ticket. Releases hold it
/// only when every unfinished issue waits on one.
pub(super) async fn still_waiting(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	Ok(ticket.snoozed_until.is_some()
		|| ticket.snooze_release.is_some()
		|| tracked::unfinished(db, ticket.id).await?.release_only)
}

/// Reopens a ticket on hold whose reason to wait is gone and wakes the agent,
/// unless it's [`still_waiting`].
pub(super) async fn end_hold(
	db: &impl ConnectionTrait,
	mut left: tracked::Reconciled,
	actor: Option<i32>,
	reason: &str
) -> Result<tracked::Reconciled, DbErr> {
	if left.ticket.status != SupportTicketStatus::OnHold
		|| still_waiting(db, &left.ticket).await?
	{
		return Ok(left);
	}
	let mut active: support_tickets::ActiveModel = left.ticket.into();
	active.status = Set(SupportTicketStatus::Open);
	active.updated_at = Set(Utc::now().fixed_offset());
	left.ticket = active.update(db).await?;
	left.moved = true;
	left.wake = (left.ticket.assignment == Some(SupportAssignment::Agent))
		.then_some(tracked::WAKE_OPEN);
	let mut data = json!({
		"from": SupportTicketStatus::OnHold,
		"to": SupportTicketStatus::Open,
		"reason": reason,
	});
	if let Some(wake) = left.wake {
		data["wake"] = wake.into();
	}
	events::write(db, left.ticket.id, actor, "status", data).await?;
	Ok(left)
}

pub(super) async fn end_on_reply(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	if ticket.snoozed_until.is_none() || ticket.snooze_release.is_some() {
		return Ok(ticket);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.snoozed_until = Set(None);
	let updated = active.update(db).await?;
	events::write(
		db,
		updated.id,
		None,
		EVENT_KIND,
		json!({ "action": "ended", "reason": ENDED_BY_REPLY })
	)
	.await?;
	Ok(updated)
}

pub(super) async fn after_end(state: &ApiState, ended: &Ended) {
	let runtime = &state.support_runtime;
	let ticket = &ended.ticket;
	runtime.staff_events().ticket_updated(ticket);
	runtime.staff_events().message(ticket, &ended.note);
	if ended.wake.is_none()
		&& let Some(owner) = owner_of(ticket)
	{
		runtime.push().ticket(
			Audience::User(owner),
			PushKind::OwnerReply,
			ticket,
			Some(copy::snooze_ended(ticket.number))
		);
	}
	wake_after(state, ticket, ended.wake, ended.moved).await;
}

/// Wakes the agent with `wake` and, when the ticket's status moved, shows the
/// player. Every reopen or wake decided for a snooze or a tracked issue goes
/// through here after commit.
pub(in crate::api) async fn wake_after(
	state: &ApiState,
	ticket: &support_tickets::Model,
	wake: Option<&str>,
	moved: bool
) {
	if let Some(reason) = wake {
		state.support_runtime.agent_events().wake(ticket, reason);
	}
	if !moved {
		return;
	}
	match contacts::by_id(&state.database, ticket.contact_id).await {
		Ok(Some(contact)) => {
			if let Some(user_id) = contact.user_id
				&& let Ok(Some(user)) =
					User::find_by_id(user_id).one(&state.database).await
			{
				announce_ticket(state, &user, ticket).await;
			}
		}
		Ok(None) => {}
		Err(error) =>
			tracing::warn!(error = %error, "couldn't load a moved ticket's contact"),
	}
}

pub(super) async fn sweep(state: &ApiState) -> SupportResult<()> {
	let now = Utc::now().fixed_offset();
	let ids: Vec<Uuid> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(support_tickets::Column::SnoozedUntil.lte(now))
		.filter(support_tickets::Column::SnoozeRelease.is_null())
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.order_by_asc(support_tickets::Column::SnoozedUntil)
		.limit(BATCH)
		.into_tuple()
		.all(&state.database)
		.await?;
	for id in ids {
		if let Err(error) = sweep_one(state, id).await {
			tracing::warn!(%id, error = %error, "a snooze end failed");
		}
	}
	Ok(())
}

async fn sweep_one(state: &ApiState, id: Uuid) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let now = Utc::now().fixed_offset();
	let txn = state.database.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(id)
		.filter(support_tickets::Column::SnoozedUntil.lte(now))
		.filter(support_tickets::Column::SnoozeRelease.is_null())
		.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
		.one(&txn)
		.await?
	else {
		return Ok(());
	};
	let ended = end(&txn, cipher, ticket, ENDED_BY_TIME).await?;
	txn.commit().await?;
	after_end(state, &ended).await;
	Ok(())
}
