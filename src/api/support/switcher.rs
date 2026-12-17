use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportDeliveryKind,
		SupportDeliveryStatus,
		SupportTicketStatus
	},
	support_contacts,
	support_deliveries,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			bridge::BotReply,
			cards::{self, Card},
			contacts,
			copy,
			deliveries::{self, SECONDARY},
			discord::{self, Say},
			intake::Context,
			limits::{self, NewTicketCheck},
			staff::replies::MESSAGE_DELETED,
			tickets::UNSOLVED
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const SWITCH_ID: &str = "switch";
pub(super) const NEW_TICKET_ID: &str = "newticket";
pub(super) const SWITCHER: &str = "switcher";
const NEW_TICKET_HOURS: i64 = 24;
const OPTIONS_MAX: usize = 25;
const OPTION_TEXT_MAX: usize = 100;

pub(super) fn wants_new(contact: &support_contacts::Model) -> bool {
	contact
		.new_ticket_at
		.is_some_and(|at| at > Utc::now() - TimeDelta::hours(NEW_TICKET_HOURS))
}

pub(super) async fn open_tickets(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> Result<Vec<support_tickets::Model>, DbErr> {
	SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.order_by_desc(support_tickets::Column::CreatedAt)
		.all(db)
		.await
}

fn pick<'a>(
	contact: &support_contacts::Model,
	open: &'a [support_tickets::Model]
) -> Option<&'a support_tickets::Model> {
	if let Some(active) = contact.active_ticket_id
		&& let Some(ticket) = open.iter().find(|ticket| ticket.id == active)
	{
		return Some(ticket);
	}
	open.iter()
		.find(|ticket| UNSOLVED.contains(&ticket.status))
		.or(open.first())
}

pub(super) async fn current(
	db: &impl ConnectionTrait,
	contact: &support_contacts::Model
) -> Result<Option<support_tickets::Model>, DbErr> {
	let open = open_tickets(db, contact.id).await?;
	Ok(pick(contact, &open).cloned())
}

fn status_label(status: SupportTicketStatus) -> &'static str {
	match status {
		SupportTicketStatus::Pending => copy::STATUS_WAITING_FOR_YOU,
		SupportTicketStatus::OnHold => copy::STATUS_ON_HOLD,
		SupportTicketStatus::Resolved => copy::STATUS_SOLVED,
		SupportTicketStatus::Open | SupportTicketStatus::Closed =>
			copy::STATUS_WAITING_FOR_SUPPORT
	}
}

fn clip(text: &str) -> String {
	if text.chars().count() <= OPTION_TEXT_MAX {
		return text.to_owned();
	}
	let mut cut: String = text.chars().take(OPTION_TEXT_MAX - 1).collect();
	cut.push('…');
	cut
}

fn rows(open: &[support_tickets::Model], active: &support_tickets::Model) -> Value {
	let options: Vec<Value> = open
		.iter()
		.take(OPTIONS_MAX)
		.map(|ticket| {
			let subject = ticket.subject.split_whitespace().collect::<Vec<_>>().join(" ");
			let description = if subject.is_empty() {
				status_label(ticket.status).to_owned()
			} else {
				format!("{} · {subject}", status_label(ticket.status))
			};
			json!({
				"label": clip(&copy::ticket_tag(ticket.number, ticket.category.as_deref())),
				"value": ticket.id.simple().to_string(),
				"description": clip(&description),
			})
		})
		.collect();
	json!([
		{
			"type": 1,
			"components": [{
				"type": 3,
				"custom_id": SWITCH_ID,
				"placeholder": copy::replying_in(active.number, active.category.as_deref()),
				"options": options,
			}],
		},
		{
			"type": 1,
			"components": [deliveries::button(SECONDARY, copy::NEW_TICKET, NEW_TICKET_ID)],
		}
	])
}

async fn drop_previous(
	db: &impl ConnectionTrait,
	contact: &support_contacts::Model
) -> Result<(), DbErr> {
	let Some(id) = contact.switcher_delivery_id else {
		return Ok(());
	};
	let Some(row) = SupportDeliveries::find_by_id(id).one(db).await? else {
		return Ok(());
	};
	match row.status {
		SupportDeliveryStatus::Pending => {
			let mut active: support_deliveries::ActiveModel = row.into();
			active.status = Set(SupportDeliveryStatus::Failed);
			active.last_error = Set(Some(MESSAGE_DELETED.to_owned()));
			active.acked_at = Set(Some(Utc::now().fixed_offset()));
			active.update(db).await?;
		}
		SupportDeliveryStatus::Sent => {
			if let Some(discord_message_id) =
				row.payload.get("discord_message_id").and_then(Value::as_str)
			{
				deliveries::enqueue(
					db,
					row.discord_user_id.as_deref(),
					SupportDeliveryKind::Delete,
					json!({ "discord_message_id": discord_message_id }),
					None,
					None
				)
				.await?;
			}
		}
		SupportDeliveryStatus::Failed => {}
	}
	Ok(())
}

async fn post(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model,
	open: &[support_tickets::Model],
	active: &support_tickets::Model
) -> Result<(), DbErr> {
	let Some(discord_user_id) = contact.discord_user_id.as_deref() else {
		return Ok(());
	};
	drop_previous(db, contact).await?;
	let delivery = discord::say(db, cipher, discord_user_id, Say {
		components: rows(open, active),
		extra: json!({ SWITCHER: true }),
		..Say::text(None, &copy::switcher_text(open.len()))
	})
	.await?;
	SupportContacts::update_many()
		.col_expr(
			support_contacts::Column::SwitcherDeliveryId,
			Expr::value(delivery)
		)
		.filter(support_contacts::Column::Id.eq(contact.id))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn after_delivery(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	welcome: bool
) -> Result<bool, DbErr> {
	let Some(ticket) = SupportTickets::find_by_id(ticket_id).one(db).await? else {
		return Ok(false);
	};
	let Some(contact) = contacts::by_id(db, ticket.contact_id).await? else {
		return Ok(false);
	};
	let open = open_tickets(db, contact.id).await?;
	if open.len() < 2 {
		return Ok(false);
	}
	let Some(active) = pick(&contact, &open) else {
		return Ok(false);
	};
	if !welcome && active.id == ticket_id {
		return Ok(false);
	}
	post(db, cipher, &contact, &open, active).await?;
	Ok(true)
}

fn updated(
	body: &str,
	open: &[support_tickets::Model],
	active: &support_tickets::Model
) -> BotReply {
	cards::replace(&Card::system(), body, &rows(open, active))
}

pub(super) async fn switch(
	state: &ApiState,
	contact: &support_contacts::Model,
	ticket_id: Uuid
) -> SupportResult<BotReply> {
	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, contact.id)
		.await?
		.ok_or(SupportError::Unavailable)?;
	let open = open_tickets(&txn, contact.id).await?;
	let Some(chosen) = open.iter().find(|ticket| ticket.id == ticket_id) else {
		let reply = match pick(&contact, &open) {
			Some(active) => updated(copy::SWITCH_CLOSED, &open, active),
			None => BotReply::text(copy::SWITCH_CLOSED)
		};
		txn.commit().await?;
		return Ok(reply);
	};
	let mut active: support_contacts::ActiveModel = contact.clone().into();
	active.active_ticket_id = Set(Some(chosen.id));
	active.new_ticket_at = Set(None);
	active.update(&txn).await?;
	txn.commit().await?;
	Ok(updated(
		&copy::switched(chosen.number, chosen.category.as_deref()),
		&open,
		chosen
	))
}

pub(super) async fn new_ticket(
	state: &ApiState,
	context: &Context<'_>
) -> SupportResult<BotReply> {
	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, context.contact.id)
		.await?
		.ok_or(SupportError::Unavailable)?;
	let refusal = limits::check_new_ticket(
		&txn,
		context.settings,
		&contact,
		context.user,
		NewTicketCheck {
			follow_up: false,
			open_cap: true,
			alt: context.alt
		}
	)
	.await?;
	if let Some(refusal) = refusal {
		txn.commit().await?;
		return Ok(BotReply::text(refusal.discord_text(context.settings)));
	}
	let mut active: support_contacts::ActiveModel = contact.into();
	active.new_ticket_at = Set(Some(Utc::now().fixed_offset()));
	active.update(&txn).await?;
	txn.commit().await?;
	Ok(BotReply::text(copy::NEW_TICKET_NEXT))
}
