use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportAuthorKind, SupportTicketStatus},
	support_messages,
	support_tickets,
	user
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	Set
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			cards::Card,
			contacts,
			discord,
			events,
			held,
			localized,
			messages::{self, NewMessage},
			ownership::{self, Owner},
			persona,
			player::{announce_messages, announce_ticket},
			tickets,
			wait
		}
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) const NEEDS_HUMAN: &str = "needs_human";
pub(in crate::api) const GATHERING_EVENT: &str = "info_gathering";
const MAX_DETAIL: usize = 500;

pub(in crate::api) fn detail(text: Option<&str>) -> Option<String> {
	let text = text?.split_whitespace().collect::<Vec<_>>().join(" ");
	(!text.is_empty()).then(|| text.chars().take(MAX_DETAIL).collect())
}

pub(in crate::api) struct Handoff<'a> {
	pub(in crate::api) reason: &'a str,
	pub(in crate::api) note: Option<&'a str>,
	pub(in crate::api) run_id: Option<Uuid>,
	pub(in crate::api) turn_id: Option<Uuid>,
	pub(in crate::api) extra: Value
}

pub(in crate::api) enum Outcome {
	Handed {
		ticket: support_tickets::Model,
		note: Option<Box<support_messages::Model>>,
		line: Box<support_messages::Model>,
		queued: bool,
		user: Option<Box<user::Model>>
	},
	Stopped(support_tickets::Model),
	Skipped(support_tickets::Model)
}

impl Outcome {
	pub(in crate::api) fn ticket(&self) -> &support_tickets::Model {
		match self {
			Self::Handed { ticket, .. }
			| Self::Stopped(ticket)
			| Self::Skipped(ticket) => ticket
		}
	}
}

pub(super) async fn stop_gathering(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	reason: &str,
	extra: Value
) -> SupportResult<support_tickets::Model> {
	held::drop_held(db, ticket.id, GATHERING_EVENT).await?;
	let ticket_id = ticket.id;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.info_gathering_since = Set(None);
	active.updated_at = Set(Utc::now().fixed_offset());
	let ticket = active.update(db).await?;
	let mut data = json!({ "action": "stopped", "reason": reason });
	if let (Value::Object(data), Value::Object(extra)) = (&mut data, extra) {
		data.extend(extra);
	}
	events::write(db, ticket_id, None, GATHERING_EVENT, data).await?;
	Ok(ticket)
}

pub(in crate::api) async fn hand_off(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	handoff: Handoff<'_>
) -> SupportResult<Outcome> {
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(Outcome::Skipped(ticket));
	}
	if ticket.assignment != Some(SupportAssignment::Agent) {
		if ticket.info_gathering_since.is_some() {
			let ticket =
				stop_gathering(db, ticket, handoff.reason, handoff.extra).await?;
			return Ok(Outcome::Stopped(ticket));
		}
		return Ok(Outcome::Skipped(ticket));
	}
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let note = match handoff.note {
		Some(content) => Some(
			messages::insert(db, cipher, NewMessage {
				ticket_id: ticket.id,
				author_kind: Some(SupportAuthorKind::Agent),
				content,
				internal: true,
				agent_run_id: handoff.run_id,
				..Default::default()
			})
			.await?
		),
		None => None
	};
	let spoke = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(messages::player_visible())
		.count(db)
		.await?
		> 0;
	let language = ticket.language.as_deref();
	let (text, line, card) = if spoke {
		let content = wait::with_wait(localized::handoff_agent(language), language);
		let line = messages::insert(db, cipher, NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(SupportAuthorKind::Agent),
			content: &content,
			agent_run_id: handoff.run_id,
			..Default::default()
		})
		.await?;
		(content, line, Card::agent(persona::name(&ticket), None))
	} else {
		let content = wait::with_wait(localized::handoff_system(language), language);
		let line = messages::system_line(db, cipher, ticket.id, &content).await?;
		(content, line, Card::system())
	};
	let queued =
		discord::line_as(db, cipher, &contact, &ticket, &text, json!([]), card).await?;
	let mut data = json!({
		"reason": handoff.reason,
		"run_id": handoff.run_id,
		"turn_id": handoff.turn_id,
		"note_message_id": note.as_ref().map(|note| note.id),
	});
	if let (Value::Object(data), Value::Object(extra)) = (&mut data, handoff.extra) {
		data.extend(extra);
	}
	let ticket =
		ownership::set_owner(db, ticket, Owner::UpForGrabs, None, "handoff", data)
			.await?;
	let ticket = if ticket.status == SupportTicketStatus::Pending {
		tickets::reopen(db, ticket, None, "handoff", None)
			.await?
			.ticket
	} else {
		ticket
	};
	let ticket = if ticket.tags.iter().any(|tag| tag == NEEDS_HUMAN) {
		ticket
	} else {
		let previous = ticket.tags.clone();
		let mut tags = previous.clone();
		tags.push(NEEDS_HUMAN.to_owned());
		let ticket_id = ticket.id;
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.tags = Set(tags);
		let ticket = active.update(db).await?;
		events::write(
			db,
			ticket_id,
			None,
			"tag",
			json!({ "from": previous, "to": ticket.tags, "by": "handoff" })
		)
		.await?;
		ticket
	};
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	Ok(Outcome::Handed {
		ticket,
		note: note.map(Box::new),
		line: Box::new(line),
		queued: queued.is_some(),
		user: user.map(Box::new)
	})
}

pub(in crate::api) async fn after(state: &ApiState, outcome: &Outcome) {
	let runtime = &state.support_runtime;
	match outcome {
		Outcome::Handed {
			ticket,
			note,
			line,
			queued,
			user
		} => {
			if *queued {
				runtime.stream().wake();
			}
			runtime.staff_events().ticket_updated(ticket);
			if let Some(note) = note {
				runtime.staff_events().message(ticket, note);
			}
			runtime.staff_events().message(ticket, line);
			if let Some(user) = user {
				announce_messages(state, user, ticket, vec![(**line).clone()]).await;
				announce_ticket(state, user, ticket).await;
			}
		}
		Outcome::Stopped(ticket) => runtime.staff_events().ticket_updated(ticket),
		Outcome::Skipped(_) => {}
	}
}
