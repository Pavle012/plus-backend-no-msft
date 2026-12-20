use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportTicketStatus},
	support_contacts,
	support_events,
	support_messages,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	Select,
	Set,
	sea_query::Expr
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		settings::Settings,
		support::{
			agent::tracked,
			copy,
			discord,
			events,
			guardrails,
			held,
			messages,
			persona,
			settings::AgentMode,
			tickets
		}
	},
	utils::encryption::MessageCipher
};

const EVENT: &str = "solve_check";
const TAKEOVER: &str = "takeover";
pub(super) const SOLVED_CHOICE: &str = "solved_choice";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
	Fixed,
	SelfResolved
}

impl Choice {
	pub(super) fn of(self_resolved: bool) -> Self {
		if self_resolved {
			Self::SelfResolved
		} else {
			Self::Fixed
		}
	}

	pub(super) fn key(self) -> &'static str {
		match self {
			Self::Fixed => "fixed",
			Self::SelfResolved => "self_resolved"
		}
	}

	fn parse(value: &str) -> Option<Self> {
		match value {
			"fixed" => Some(Self::Fixed),
			"self_resolved" => Some(Self::SelfResolved),
			_ => None
		}
	}

	fn self_resolved(self) -> bool { self == Self::SelfResolved }

	fn note(self) -> &'static str {
		match self {
			Self::Fixed => copy::PRESSED_ITS_FIXED,
			Self::SelfResolved => copy::PRESSED_FIXED_MYSELF
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Check {
	pub(super) choice: Choice,
	pub(super) asked_at: Option<DateTime<FixedOffset>>,
	pub(super) started_at: Option<DateTime<FixedOffset>>
}

pub(super) fn read(ticket: &support_tickets::Model) -> Option<Check> {
	parse(ticket.solve_check.as_ref()?)
}

fn parse(value: &Value) -> Option<Check> {
	let at = |key: &str| {
		value
			.get(key)
			.and_then(Value::as_str)
			.and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
	};
	Some(Check {
		choice: value
			.get("choice")
			.and_then(Value::as_str)
			.and_then(Choice::parse)
			.unwrap_or(Choice::Fixed),
		asked_at: at("asked_at"),
		started_at: at("started_at")
	})
}

pub(super) fn unasked(ticket: &support_tickets::Model) -> bool {
	read(ticket).is_some_and(|check| check.asked_at.is_none())
}

pub(super) fn mark_asked(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> Option<Value> {
	let mut value = ticket.solve_check.clone()?;
	if parse(&value)?.asked_at.is_some() {
		return None;
	}
	value
		.as_object_mut()?
		.insert("asked_at".to_owned(), json!(now));
	Some(value)
}

pub(super) struct Solved {
	pub(super) ticket: support_tickets::Model,
	pub(super) lines: Vec<support_messages::Model>,
	pub(super) queued: bool,
	pub(super) started: bool,
	pub(super) wake: Option<&'static str>
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum By {
	/// The player pressed Solved. That ends every tracked issue.
	Player,
	/// The player pressed Solved earlier, and neither the agent nor a person
	/// who took over answered it since.
	Unanswered,
	Silence
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_with(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	choice: Choice,
	by: By,
	reason: &str
) -> Result<Solved, DbErr> {
	let checked = ticket.solve_check.is_some();
	let (resolution, detail) = tickets::player_choice(&ticket, choice.self_resolved());
	let resolved = if by == By::Player {
		tickets::resolve(db, ticket, resolution, detail, actor, reason).await?
	} else {
		match tickets::auto_resolve(db, ticket, resolution, detail, actor, reason, true)
			.await?
		{
			Ok(resolved) => resolved,
			Err(kept) => return still_owed(db, kept, actor).await
		}
	};
	if checked {
		events::write(
			db,
			resolved.id,
			actor,
			EVENT,
			json!({ "action": "resolved", "reason": reason, "resolution": resolution })
		)
		.await?;
	}
	let text = match by {
		By::Player | By::Unanswered => copy::YOU_SOLVED.to_owned(),
		By::Silence => copy::persona_solved(persona::name(&resolved))
	};
	let line = messages::system_line(db, cipher, resolved.id, &text).await?;
	let queued =
		discord::solved_line(db, cipher, contact, &resolved, copy::MARKED_SOLVED, true)
			.await?;
	Ok(Solved {
		ticket: resolved,
		lines: vec![line],
		queued: queued.is_some(),
		started: false,
		wake: None
	})
}

async fn still_owed(
	db: &impl ConnectionTrait,
	kept: tracked::Reconciled,
	actor: Option<i32>
) -> Result<Solved, DbErr> {
	let mut ticket = kept.ticket;
	if ticket.solve_check.is_some() {
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.solve_check = Set(None);
		ticket = active.update(db).await?;
		write_ended(db, ticket.id, actor, "tracked_issues").await?;
	}
	Ok(Solved {
		ticket,
		lines: Vec::new(),
		queued: false,
		started: false,
		wake: kept.wake
	})
}

pub(super) async fn press(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	contact: &support_contacts::Model,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	choice: Choice
) -> Result<Solved, DbErr> {
	if ticket.solve_check.is_some() {
		return Ok(Solved {
			ticket,
			lines: Vec::new(),
			queued: false,
			started: false,
			wake: None
		});
	}
	let now = Utc::now().fixed_offset();
	let mode = settings
		.support_agent
		.effective_mode(ticket.category.as_deref(), &ticket.project_ids);
	if mode != AgentMode::Send
		|| settings
			.support_agent
			.needs_category(ticket.category.as_deref())
		|| guardrails::human_only_category(
			ticket.category.as_deref(),
			&settings.support_agent
		) {
		return resolve_with(
			db,
			cipher,
			contact,
			ticket,
			actor,
			choice,
			By::Player,
			"player_solved"
		)
		.await;
	}
	if contact.agent_cutoff_until.is_some_and(|until| until > now) {
		return resolve_with(
			db,
			cipher,
			contact,
			ticket,
			actor,
			choice,
			By::Player,
			"solve_check_no_turn"
		)
		.await;
	}
	if ticket.info_gathering_since.is_some() {
		held::drop_held(db, ticket.id, EVENT).await?;
	}
	let previous = ticket.status;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.solve_check = Set(Some(json!({
		"choice": choice.key(),
		"asked_at": Value::Null,
		"started_at": now,
		"from": previous,
	})));
	active.status = Set(SupportTicketStatus::Pending);
	active.pending_since = Set(None);
	active.reminded_at = Set(None);
	active.greeting_hold_at = Set(None);
	active.info_gathering_since = Set(None);
	active.updated_at = Set(now);
	let updated = active.update(db).await?;
	if previous != SupportTicketStatus::Pending {
		events::write(
			db,
			updated.id,
			actor,
			"status",
			json!({ "from": previous, "to": SupportTicketStatus::Pending, "reason": EVENT })
		)
		.await?;
	}
	events::write(
		db,
		updated.id,
		actor,
		EVENT,
		json!({ "action": "started", "choice": choice.key(), "from": previous })
	)
	.await?;
	Ok(Solved {
		ticket: updated,
		lines: Vec::new(),
		queued: false,
		started: true,
		wake: None
	})
}

pub(super) struct TakenOver {
	pub(super) ticket: support_tickets::Model,
	pub(super) choice: Option<Choice>,
	pub(super) lines: Vec<support_messages::Model>
}

pub(super) async fn take_over(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	actor: Option<i32>
) -> Result<TakenOver, DbErr> {
	let Some(check) = read(&ticket) else {
		return Ok(TakenOver {
			ticket,
			choice: None,
			lines: Vec::new()
		});
	};
	let now = Utc::now().fixed_offset();
	let previous = ticket.status;
	let asked = check.asked_at.is_some();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.solve_check = Set(None);
	active.updated_at = Set(now);
	if !asked {
		active.status = Set(SupportTicketStatus::Open);
		active.pending_since = Set(None);
		active.reminded_at = Set(None);
	} else if previous == SupportTicketStatus::Pending {
		active.pending_since = Set(Some(now));
		active.reminded_at = Set(None);
	}
	let updated = active.update(db).await?;
	let mut lines = Vec::new();
	if !asked {
		lines.push(
			messages::system_note(db, cipher, updated.id, check.choice.note()).await?
		);
		if previous != SupportTicketStatus::Open {
			events::write(
				db,
				updated.id,
				actor,
				"status",
				json!({ "from": previous, "to": SupportTicketStatus::Open, "reason": TAKEOVER })
			)
			.await?;
		}
	}
	events::write(
		db,
		updated.id,
		actor,
		EVENT,
		json!({ "action": "taken_over", "choice": check.choice.key(), "asked": asked })
	)
	.await?;
	Ok(TakenOver {
		ticket: updated,
		choice: Some(check.choice),
		lines
	})
}

fn contact_replies(ticket_id: Uuid) -> Select<SupportMessages> {
	SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
}

pub(super) async fn taken_over_choice(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Option<Choice>, DbErr> {
	let Some(event) = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq(TAKEOVER))
		.filter(Expr::cust(
			"support_events.data->>'solved_choice' IS NOT NULL"
		))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let Some(choice) = event
		.data
		.get(SOLVED_CHOICE)
		.and_then(Value::as_str)
		.and_then(Choice::parse)
	else {
		return Ok(None);
	};
	let written = contact_replies(ticket.id)
		.filter(support_messages::Column::CreatedAt.gt(event.created_at))
		.count(db)
		.await?;
	Ok((written == 0).then_some(choice))
}

pub(super) async fn turn_ended(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	turn_started_at: DateTime<FixedOffset>
) -> Result<Option<support_tickets::Model>, DbErr> {
	let Some(check) = read(&ticket) else {
		return Ok(None);
	};
	let mut answers = contact_replies(ticket.id)
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::CreatedAt.lte(turn_started_at));
	if let Some(started_at) = check.started_at {
		answers = answers.filter(support_messages::Column::CreatedAt.gt(started_at));
	}
	if answers.count(db).await? == 0 {
		return Ok(None);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.solve_check = Set(None);
	active.updated_at = Set(Utc::now().fixed_offset());
	let updated = active.update(db).await?;
	write_ended(db, updated.id, None, "turn").await?;
	Ok(Some(updated))
}

pub(super) async fn write_ended(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	actor: Option<i32>,
	reason: &str
) -> Result<(), DbErr> {
	events::write(
		db,
		ticket_id,
		actor,
		EVENT,
		json!({ "action": "ended", "reason": reason })
	)
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, Utc};
	use serde_json::json;

	use super::{Choice, parse};

	#[test]
	fn checks_round_trip_their_choice_and_times() {
		let now = Utc::now().fixed_offset();
		let check = parse(&json!({
			"choice": Choice::SelfResolved.key(),
			"asked_at": null,
			"started_at": now,
		}))
		.expect("a check");
		assert_eq!(check.choice, Choice::SelfResolved);
		assert_eq!(check.asked_at, None);
		assert_eq!(
			check.started_at.map(|at| at.timestamp_micros()),
			Some(now.timestamp_micros())
		);
		let old =
			parse(&json!({ "choice": "fixed", "asked_at": "2026-12-01T10:00:00Z" }))
				.expect("a check");
		assert_eq!(old.choice, Choice::Fixed);
		assert_eq!(
			old.asked_at,
			DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z").ok()
		);
		assert_eq!(old.started_at, None);
	}
}
