use chrono::{DateTime, FixedOffset};
use entities::{
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportChannel,
		SupportChoiceOutcome,
		SupportTicketStatus
	},
	support_contacts,
	support_messages,
	support_tickets,
	user
};
use sea_orm::{ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
	api::support::{
		agent::triage::{Triage, triage},
		choices,
		copy,
		discord,
		encrypted,
		incidents::{self, IncidentChoice},
		language,
		limits::{self, AltFacts, NewTicketCheck, Refusal},
		messages::{self, NewMessage},
		settings::{SupportAgentSettings, SupportSettings},
		snooze,
		tickets::{self, FirstMessage, NewTicket, Opening, Release}
	},
	utils::encryption::{CipherError, MessageCipher}
};

pub(super) struct ContactMessage<'a> {
	pub(super) content: &'a str,
	pub(super) attachments: usize,
	pub(super) author_user_id: Option<i32>,
	pub(super) channel: SupportChannel,
	pub(super) discord_message_id: Option<String>,
	pub(super) discord_slot: Option<i16>,
	pub(super) idempotency_key: Option<String>,
	pub(super) queued_at: Option<DateTime<FixedOffset>>,
	pub(super) created_at: Option<DateTime<FixedOffset>>
}

pub(super) struct Added {
	pub(super) ticket: support_tickets::Model,
	pub(super) message: support_messages::Model,
	pub(super) lines: Vec<support_messages::Model>,
	pub(super) reopened: bool,
	pub(super) released: Vec<support_messages::Model>
}

pub(super) struct FollowUp {
	pub(super) previous: Option<support_tickets::Model>,
	pub(super) opening: Opening,
	pub(super) lines: Vec<support_messages::Model>,
	pub(super) displaced: Option<support_tickets::Model>,
	pub(super) orphaned_choices: Vec<Uuid>
}

pub(super) enum Landing {
	Added(Box<Added>),
	FollowUp(Box<FollowUp>),
	Refused(Refusal)
}

pub(super) struct Context<'a> {
	pub(super) cipher: &'a MessageCipher,
	pub(super) settings: &'a SupportSettings,
	pub(super) agent: &'a SupportAgentSettings,
	pub(super) contact: &'a support_contacts::Model,
	pub(super) user: Option<&'a user::Model>,
	pub(super) alt: Option<AltFacts>
}

fn new_message<'a>(ticket_id: Uuid, message: &ContactMessage<'a>) -> NewMessage<'a> {
	NewMessage {
		ticket_id,
		author_kind: Some(SupportAuthorKind::Contact),
		author_user_id: message.author_user_id,
		channel: Some(message.channel),
		content: message.content,
		discord_message_id: message.discord_message_id.clone(),
		discord_slot: message.discord_slot,
		idempotency_key: message.idempotency_key.clone(),
		queued_at: message.queued_at,
		created_at: message.created_at,
		..Default::default()
	}
}

pub(super) async fn holds_for_choice(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	ticket: &support_tickets::Model,
	slot: i16,
	content: &str,
	attachments: usize
) -> Result<bool, DbErr> {
	if ticket.status != SupportTicketStatus::Resolved {
		return Ok(false);
	}
	if !messages::is_acknowledgement(content, attachments) {
		return Ok(true);
	}
	Ok(choices::waiting_for(db, contact_id, slot)
		.await?
		.is_some_and(|choice| choice.ticket_id == ticket.id))
}

pub(super) async fn land(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	ticket: support_tickets::Model,
	message: ContactMessage<'_>
) -> Result<Landing, DbErr> {
	let ticket = tickets::lock(db, ticket.id).await?.unwrap_or(ticket);
	let acknowledgement =
		messages::is_acknowledgement(message.content, message.attachments);
	match ticket.status {
		SupportTicketStatus::Closed if !acknowledgement =>
			follow_up(db, context, ticket, message).await,
		SupportTicketStatus::Closed => {
			let row =
				messages::insert(db, context.cipher, new_message(ticket.id, &message))
					.await?;
			finish(db, context, added(ticket, row)).await
		}
		SupportTicketStatus::Resolved if acknowledgement => {
			let row =
				messages::insert(db, context.cipher, new_message(ticket.id, &message))
					.await?;
			finish(db, context, added(ticket, row)).await
		}
		SupportTicketStatus::Resolved => {
			let row =
				messages::insert(db, context.cipher, new_message(ticket.id, &message))
					.await?;
			let reopened = tickets::reopen(
				db,
				ticket,
				context.user.map(|user| user.id),
				"contact_reply",
				Some((
					SupportChoiceOutcome::ReopenedElsewhere,
					Release::new(context.cipher, context.settings)
				))
			)
			.await?;
			let mut released = Vec::new();
			for choice in &reopened.released_choices {
				released.extend(tickets::released_messages(db, choice.id).await?);
			}
			let line = messages::system_line(
				db,
				context.cipher,
				reopened.ticket.id,
				copy::YOU_REOPENED
			)
			.await?;
			finish(db, context, Added {
				lines: vec![line],
				reopened: true,
				released,
				..added(reopened.ticket, row)
			})
			.await
		}
		SupportTicketStatus::Open
		| SupportTicketStatus::Pending
		| SupportTicketStatus::OnHold => {
			let row =
				messages::insert(db, context.cipher, new_message(ticket.id, &message))
					.await?;
			let next = match ticket.status {
				SupportTicketStatus::OnHold if ticket.incident_id.is_some() => None,
				SupportTicketStatus::Pending if acknowledges_agent(&ticket, &message) =>
					None,
				_ => Some(SupportTicketStatus::Open)
			};
			let ticket = snooze::end_on_reply(db, ticket).await?;
			let ticket = tickets::touch(db, ticket, next).await?;
			finish(db, context, added(ticket, row)).await
		}
	}
}

fn acknowledges_agent(
	ticket: &support_tickets::Model,
	message: &ContactMessage<'_>
) -> bool {
	ticket.assignment == Some(SupportAssignment::Agent)
		&& ticket.greeting_hold_at.is_none()
		&& ticket.solve_check.is_none()
		&& triage(message.content, message.attachments) == Triage::Ack
}

fn added(ticket: support_tickets::Model, message: support_messages::Model) -> Added {
	Added {
		ticket,
		message,
		lines: Vec::new(),
		reopened: false,
		released: Vec::new()
	}
}

async fn finish(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	added: Added
) -> Result<Landing, DbErr> {
	if let Some(user) = context.user {
		messages::mark_read(db, added.ticket.id, user.id, added.message.id).await?;
	}
	Ok(Landing::Added(Box::new(added)))
}

async fn refuse_follow_up(
	db: &impl ConnectionTrait,
	context: &Context<'_>
) -> Result<Option<Refusal>, DbErr> {
	limits::check_new_ticket(
		db,
		context.settings,
		context.contact,
		context.user,
		NewTicketCheck {
			follow_up: true,
			open_cap: true,
			alt: context.alt
		}
	)
	.await
}

pub(super) async fn refuse_opening(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	ticket: Option<&support_tickets::Model>,
	content: &str,
	attachments: usize
) -> Result<Option<Refusal>, DbErr> {
	if !opens_ticket(ticket, content, attachments) {
		return Ok(None);
	}
	match ticket {
		None => refuse_new(db, context).await,
		Some(_) => refuse_follow_up(db, context).await
	}
}

pub(super) fn opens_ticket(
	ticket: Option<&support_tickets::Model>,
	content: &str,
	attachments: usize
) -> bool {
	ticket.is_none_or(|ticket| {
		ticket.status == SupportTicketStatus::Closed
			&& !messages::is_acknowledgement(content, attachments)
	})
}

async fn follow_up(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	previous: support_tickets::Model,
	message: ContactMessage<'_>
) -> Result<Landing, DbErr> {
	if let Some(refusal) = refuse_follow_up(db, context).await? {
		return Ok(Landing::Refused(refusal));
	}
	let taken = tickets::take_slot(db, context.contact.id, previous.slot).await?;
	let ticket = tickets::insert(db, NewTicket {
		contact_id: context.contact.id,
		source: message.channel,
		category: previous
			.category
			.clone()
			.filter(|_| message.channel != SupportChannel::Discord),
		subject: messages::subject_for(message.content, context.agent),
		language: previous
			.language
			.clone()
			.or_else(|| language::for_new_ticket(message.channel, message.content)),
		client_info: None,
		project_ids: previous.project_ids.clone(),
		previous_ticket_id: Some(previous.id),
		idempotency_key: None,
		slot: taken.slot
	})
	.await?;
	let opening = tickets::write_opening(
		db,
		context.cipher,
		context.settings,
		context.agent,
		ticket,
		FirstMessage {
			content: message.content,
			attachments: message.attachments,
			author_user_id: message.author_user_id,
			discord_message_id: message.discord_message_id,
			discord_slot: message.discord_slot,
			idempotency_key: message.idempotency_key,
			channel: message.channel
		}
	)
	.await?;
	if let Some(user) = context.user {
		messages::mark_read(db, opening.ticket.id, user.id, opening.first.id).await?;
	}
	Ok(Landing::FollowUp(Box::new(FollowUp {
		previous: Some(previous),
		opening,
		lines: Vec::new(),
		displaced: taken.displaced,
		orphaned_choices: taken.orphaned_choices
	})))
}

pub(super) async fn refuse_new(
	db: &impl ConnectionTrait,
	context: &Context<'_>
) -> Result<Option<Refusal>, DbErr> {
	limits::check_new_ticket(
		db,
		context.settings,
		context.contact,
		context.user,
		NewTicketCheck {
			follow_up: false,
			open_cap: true,
			alt: context.alt
		}
	)
	.await
}

pub(super) async fn open_in_slot(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	slot: i16,
	message: ContactMessage<'_>
) -> Result<Landing, DbErr> {
	if let Some(refusal) = refuse_new(db, context).await? {
		return Ok(Landing::Refused(refusal));
	}
	let taken = tickets::take_slot(db, context.contact.id, Some(slot)).await?;
	let ticket = tickets::insert(db, NewTicket {
		contact_id: context.contact.id,
		source: message.channel,
		category: None,
		subject: messages::subject_for(message.content, context.agent),
		language: language::for_new_ticket(message.channel, message.content),
		client_info: None,
		project_ids: Vec::new(),
		previous_ticket_id: None,
		idempotency_key: None,
		slot: taken.slot
	})
	.await?;
	let opening = tickets::write_opening(
		db,
		context.cipher,
		context.settings,
		context.agent,
		ticket,
		FirstMessage {
			content: message.content,
			attachments: message.attachments,
			author_user_id: message.author_user_id,
			discord_message_id: message.discord_message_id,
			discord_slot: message.discord_slot,
			idempotency_key: message.idempotency_key,
			channel: message.channel
		}
	)
	.await?;
	if let Some(user) = context.user {
		messages::mark_read(db, opening.ticket.id, user.id, opening.first.id).await?;
	}
	Ok(Landing::FollowUp(Box::new(FollowUp {
		previous: None,
		opening,
		lines: Vec::new(),
		displaced: taken.displaced,
		orphaned_choices: taken.orphaned_choices
	})))
}

#[derive(Serialize, Deserialize)]
pub(super) struct TicketDetails {
	pub(super) category: String,
	pub(super) client_info: Option<Value>,
	pub(super) project_ids: Vec<Uuid>,
	pub(super) language: Option<String>,
	pub(super) incident_choice: Option<IncidentChoice>
}

impl TicketDetails {
	pub(super) fn seal(&self, cipher: &MessageCipher) -> Value {
		encrypted::seal_queued_opening(
			cipher,
			&serde_json::to_value(self).unwrap_or(Value::Null)
		)
	}

	pub(super) fn open(
		cipher: &MessageCipher,
		sealed: &Value
	) -> Result<Self, CipherError> {
		serde_json::from_value(encrypted::open_queued_opening(cipher, sealed)?)
			.map_err(|_| CipherError::Corrupt)
	}
}

pub(super) struct ClientTicket<'a> {
	pub(super) details: TicketDetails,
	pub(super) content: &'a str,
	pub(super) attachments: usize,
	pub(super) channel: SupportChannel,
	pub(super) idempotency_key: Option<String>
}

pub(super) struct ClientOpened {
	pub(super) opening: Opening,
	pub(super) displaced: Option<support_tickets::Model>,
	pub(super) orphaned_choices: Vec<Uuid>
}

pub(super) async fn open_from_client(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	ticket: ClientTicket<'_>
) -> Result<Result<ClientOpened, Refusal>, DbErr> {
	if let Some(refusal) = refuse_new(db, context).await? {
		return Ok(Err(refusal));
	}
	let contact = context.contact;
	if let Some(key) = &ticket.idempotency_key {
		tickets::release_idempotency_key(db, contact.id, key).await?;
	}
	let taken = tickets::take_slot(db, contact.id, None).await?;
	let details = ticket.details;
	let inserted = tickets::insert(db, NewTicket {
		contact_id: contact.id,
		source: ticket.channel,
		category: Some(details.category),
		subject: messages::subject_for(ticket.content, context.agent),
		language: details.language,
		client_info: details.client_info,
		project_ids: details.project_ids,
		previous_ticket_id: None,
		idempotency_key: ticket.idempotency_key.clone(),
		slot: taken.slot
	})
	.await?;
	let opening = tickets::write_opening(
		db,
		context.cipher,
		context.settings,
		context.agent,
		inserted,
		FirstMessage {
			content: ticket.content,
			attachments: ticket.attachments,
			author_user_id: context.user.map(|user| user.id),
			discord_message_id: None,
			discord_slot: None,
			idempotency_key: ticket.idempotency_key,
			channel: ticket.channel
		}
	)
	.await?;
	if let Some(slot) = opening.ticket.slot
		&& tickets::last_closed_in_slot(db, contact.id, slot)
			.await?
			.is_some()
	{
		discord::slot_switch(db, context.cipher, contact, &opening.ticket).await?;
	}
	if let Some(user) = context.user {
		messages::mark_read(db, opening.ticket.id, user.id, opening.first.id).await?;
	}
	if let Some(choice) = &details.incident_choice {
		incidents::record_choice(db, opening.ticket.id, choice).await?;
	}
	Ok(Ok(ClientOpened {
		opening,
		displaced: taken.displaced,
		orphaned_choices: taken.orphaned_choices
	}))
}

impl Landing {
	pub(super) fn message(&self) -> Option<&support_messages::Model> {
		match self {
			Self::Added(added) => Some(&added.message),
			Self::FollowUp(follow_up) => Some(&follow_up.opening.first),
			Self::Refused(_) => None
		}
	}

	pub(super) fn add_lines(&mut self, lines: Vec<support_messages::Model>) {
		match self {
			Self::Added(added) => added.lines.extend(lines),
			Self::FollowUp(follow_up) => follow_up.lines.extend(lines),
			Self::Refused(_) => {}
		}
	}
}
