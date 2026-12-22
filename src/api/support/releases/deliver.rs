use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportChannel, SupportTicketStatus},
	support_messages,
	support_tickets,
	user
};
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder
};

use crate::{
	api::{
		ApiState,
		support::{
			contacts,
			copy,
			discord::{self, Say},
			messages::{self, NewMessage},
			player::{announce_messages, announce_ticket},
			settings::SupportSettings
		}
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) struct Delivered {
	pub(in crate::api) ticket: support_tickets::Model,
	pub(in crate::api) message: Option<support_messages::Model>,
	pub(in crate::api) user: Option<user::Model>,
	pub(in crate::api) discord: bool
}

pub(in crate::api) async fn deliver(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	ticket: support_tickets::Model,
	text: &str
) -> Result<Delivered, DbErr> {
	deliver_with(db, cipher, Some(settings), ticket, text).await
}

pub(in crate::api) async fn deliver_any_age(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	text: &str
) -> Result<Delivered, DbErr> {
	deliver_with(db, cipher, None, ticket, text).await
}

async fn deliver_with(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	late_limit: Option<&SupportSettings>,
	ticket: support_tickets::Model,
	text: &str
) -> Result<Delivered, DbErr> {
	let Some(contact) = contacts::by_id(db, ticket.contact_id).await? else {
		return Ok(Delivered {
			ticket,
			message: None,
			user: None,
			discord: false
		});
	};
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	let latest = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.order_by_desc(support_messages::Column::Id)
		.one(db)
		.await?;
	let late = late_limit.is_some_and(|settings| {
		let cutoff =
			Utc::now() - TimeDelta::days(i64::from(settings.releases.late_message_days));
		latest
			.as_ref()
			.is_some_and(|message| message.created_at.with_timezone(&Utc) < cutoff)
	});
	if late && user.is_none() {
		return Ok(Delivered {
			ticket,
			message: None,
			user,
			discord: false
		});
	}
	let message = messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::Auto),
		channel: Some(SupportChannel::Panel),
		content: text,
		..Default::default()
	})
	.await?;
	let on_discord = !late && discord::routes_to_discord(db, ticket.id).await?;
	let mut discord_sent = false;
	if on_discord
		&& let Some(discord_user_id) = contact.discord_user_id.as_deref()
	{
		let content = if ticket.status == SupportTicketStatus::Closed {
			copy::old_ticket(ticket.number, text)
		} else {
			text.to_owned()
		};
		discord::say(db, cipher, discord_user_id, Say {
			message_id: Some(message.id),
			..Say::text(Some(ticket.id), &content)
		})
		.await?;
		discord_sent = true;
	}
	Ok(Delivered {
		ticket,
		message: Some(message),
		user,
		discord: discord_sent
	})
}

pub(in crate::api) async fn after_deliver(state: &ApiState, delivered: &Delivered) {
	let runtime = &state.support_runtime;
	if delivered.discord {
		runtime.stream().wake();
	}
	runtime.staff_events().ticket_updated(&delivered.ticket);
	if let Some(message) = &delivered.message {
		runtime.staff_events().message(&delivered.ticket, message);
	}
	if let Some(user) = &delivered.user {
		if let Some(message) = &delivered.message {
			announce_messages(state, user, &delivered.ticket, vec![message.clone()])
				.await;
		}
		announce_ticket(state, user, &delivered.ticket).await;
	}
}
