use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportDeliveryKind, SupportDeliveryStatus},
	support_deliveries
};
use sea_orm::{ConnectionTrait, DbErr, EntityTrait, Set};
use serde_json::{Value, json};
use uuid::Uuid;

use super::encrypted::seal_delivery_components;
use crate::utils::encryption::MessageCipher;

pub(super) struct Outgoing<'a> {
	pub(super) discord_user_id: &'a str,
	pub(super) ticket_id: Option<Uuid>,
	pub(super) message_id: Option<i64>,
	pub(super) content: &'a str,
	pub(super) components: Value,
	pub(super) extra: Value
}

pub(super) async fn enqueue_message(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	outgoing: Outgoing<'_>
) -> Result<Uuid, DbErr> {
	let mut payload = json!({
		"content": cipher.encrypt(outgoing.content),
		"components": seal_delivery_components(cipher, &outgoing.components),
		"attachments": [],
	});
	if let (Some(payload), Value::Object(extra)) =
		(payload.as_object_mut(), outgoing.extra)
	{
		payload.extend(extra);
	}
	enqueue(
		db,
		Some(outgoing.discord_user_id),
		SupportDeliveryKind::Deliver,
		payload,
		outgoing.ticket_id,
		outgoing.message_id
	)
	.await
}

pub(super) async fn enqueue(
	db: &impl ConnectionTrait,
	discord_user_id: Option<&str>,
	kind: SupportDeliveryKind,
	payload: Value,
	ticket_id: Option<Uuid>,
	message_id: Option<i64>
) -> Result<Uuid, DbErr> {
	let id = Uuid::now_v7();
	enqueue_with_id(
		db,
		id,
		discord_user_id,
		kind,
		payload,
		ticket_id,
		message_id
	)
	.await?;
	Ok(id)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn enqueue_with_id(
	db: &impl ConnectionTrait,
	id: Uuid,
	discord_user_id: Option<&str>,
	kind: SupportDeliveryKind,
	payload: Value,
	ticket_id: Option<Uuid>,
	message_id: Option<i64>
) -> Result<(), DbErr> {
	let now = Utc::now().fixed_offset();
	SupportDeliveries::insert(support_deliveries::ActiveModel {
		id: Set(id),
		discord_user_id: Set(discord_user_id.map(str::to_owned)),
		kind: Set(kind),
		payload: Set(payload),
		message_id: Set(message_id),
		ticket_id: Set(ticket_id),
		status: Set(SupportDeliveryStatus::Pending),
		attempts: Set(0),
		next_attempt_at: Set(now),
		created_at: Set(now),
		..Default::default()
	})
	.exec_without_returning(db)
	.await?;
	Ok(())
}

pub(super) fn button(style: u8, label: &str, custom_id: &str) -> Value {
	json!({ "type": 2, "style": style, "label": label, "custom_id": custom_id })
}

pub(super) fn link_button(label: &str, url: &str) -> Value {
	json!({ "type": 2, "style": 5, "label": label, "url": url })
}

pub(super) fn rows(buttons: Vec<Value>) -> Value {
	Value::Array(
		buttons
			.chunks(5)
			.map(|row| json!({ "type": 1, "components": row }))
			.collect()
	)
}

pub(super) const PRIMARY: u8 = 1;
pub(super) const SECONDARY: u8 = 2;
pub(super) const SUCCESS: u8 = 3;
