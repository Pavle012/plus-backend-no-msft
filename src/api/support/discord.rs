use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentKind,
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportChannel,
		SupportDeliveryKind,
		SupportDeliveryStatus,
		SupportTicketStatus
	},
	support_attachments,
	support_contacts,
	support_deliveries,
	support_events,
	support_messages,
	support_requests,
	support_tickets
};
use reqwest::{Client, Url};
use s3::Bucket;
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::support::{
		SupportResult,
		attachments::{self, Sniffed},
		cards::{self, CARD, Card},
		copy,
		deliveries::{self, Outgoing, SECONDARY, SUCCESS},
		encrypted::open_delivery_components,
		localized,
		persona,
		requests,
		settings::{AgentMode, SupportSettings},
		staff::replies::MESSAGE_DELETED,
		switcher::open_tickets
	},
	utils::encryption::MessageCipher
};

const CDN_HOSTS: &[&str] = &["cdn.discordapp.com", "media.discordapp.net"];
const FETCH_ATTEMPTS: u32 = 3;
const MISSED_LOOKBACK_DAYS: i64 = 30;
pub(super) const RESENT: &str = "resent";

pub(super) struct Route {
	pub(super) discord_user_id: String
}

pub(super) async fn route(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model
) -> Result<Option<Route>, DbErr> {
	let Some(discord_user_id) = contact.discord_user_id.clone() else {
		return Ok(None);
	};
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(None);
	}
	let discord = contact.user_id.is_none() || routed_by_messages(db, ticket.id).await?;
	Ok(discord.then_some(Route { discord_user_id }))
}

pub(super) async fn routes_to_discord(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	let discord_only = SupportContacts::find()
		.inner_join(SupportTickets)
		.filter(support_tickets::Column::Id.eq(ticket_id))
		.filter(support_contacts::Column::UserId.is_null())
		.filter(support_contacts::Column::DiscordUserId.is_not_null())
		.count(db)
		.await?
		> 0;
	if discord_only {
		return Ok(true);
	}
	routed_by_messages(db, ticket_id).await
}

async fn routed_by_messages(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	match latest_routed(db, ticket_id).await? {
		Some(message) => Ok(message.channel == SupportChannel::Discord),
		None => inherits_route(db, ticket_id).await
	}
}

async fn inherits_route(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq("merge"))
		.all(db)
		.await?
		.iter()
		.any(|event| {
			event.data.get("action").and_then(Value::as_str) == Some("split_from")
				&& event.data.get("discord_route").and_then(Value::as_bool) == Some(true)
		}))
}

pub(super) async fn latest_routed(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<support_messages::Model>, DbErr> {
	SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.filter(
			support_messages::Column::Id.not_in_subquery(
				SupportRequests::find()
					.select_only()
					.column(support_requests::Column::MessageId)
					.filter(support_requests::Column::TicketId.eq(ticket_id))
					.filter(support_requests::Column::MessageId.is_not_null())
					.into_query()
			)
		)
		.filter(
			support_messages::Column::Id.not_in_subquery(
				SupportEvents::find()
					.select_only()
					.column_as(
						Expr::cust("(support_events.data->>'message_id')::bigint"),
						"message_id"
					)
					.filter(support_events::Column::TicketId.eq(ticket_id))
					.filter(support_events::Column::Kind.eq(requests::EVENT_KIND))
					.filter(Expr::cust(
						"support_events.data->>'action' = 'wrong_file' AND \
						 support_events.data->>'message_id' IS NOT NULL"
					))
					.into_query()
			)
		)
		.order_by_desc(support_messages::Column::Id)
		.one(db)
		.await
}

pub(super) struct Say<'a> {
	pub(super) ticket_id: Option<Uuid>,
	pub(super) message_id: Option<i64>,
	pub(super) content: &'a str,
	pub(super) components: Value,
	pub(super) card: Card,
	pub(super) extra: Value
}

impl<'a> Say<'a> {
	pub(super) fn text(ticket_id: Option<Uuid>, content: &'a str) -> Self {
		Self {
			ticket_id,
			message_id: None,
			content,
			components: json!([]),
			card: Card::system(),
			extra: json!({})
		}
	}
}

async fn number_if_needed(
	db: &impl ConnectionTrait,
	card: &mut Card,
	ticket: &support_tickets::Model
) -> Result<(), DbErr> {
	let others = open_tickets(db, ticket.contact_id)
		.await?
		.iter()
		.any(|open| open.id != ticket.id);
	if others {
		card.number = Some(ticket.number);
		card.category.clone_from(&ticket.category);
	}
	Ok(())
}

pub(super) async fn system_card(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Card, DbErr> {
	let mut card = Card::system();
	number_if_needed(db, &mut card, ticket).await?;
	Ok(card)
}

pub(super) async fn say(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	discord_user_id: &str,
	say: Say<'_>
) -> Result<Uuid, DbErr> {
	let mut card = say.card;
	if card.number.is_none()
		&& let Some(ticket_id) = say.ticket_id
		&& let Some(ticket) = SupportTickets::find_by_id(ticket_id).one(db).await?
	{
		number_if_needed(db, &mut card, &ticket).await?;
	}
	// The ticket number and the switcher must be there before the player answers.
	if card.number.is_some() {
		card.lines = false;
	}
	card.plain = true;
	let last = card.parts(say.content) - 1;
	for part in 0..last {
		let piece = Card {
			part,
			files: Vec::new(),
			..card.clone()
		};
		deliveries::enqueue_message(db, cipher, Outgoing {
			discord_user_id,
			ticket_id: say.ticket_id,
			message_id: say.message_id,
			content: say.content,
			components: json!([]),
			extra: json!({ CARD: piece.to_value() })
		})
		.await?;
	}
	card.part = last;
	let mut extra = say.extra;
	extra[CARD] = card.to_value();
	deliveries::enqueue_message(db, cipher, Outgoing {
		discord_user_id,
		ticket_id: say.ticket_id,
		message_id: say.message_id,
		content: say.content,
		components: say.components,
		extra
	})
	.await
}

fn typing_gap(text: &str) -> TimeDelta {
	let chars = i64::try_from(text.chars().count()).unwrap_or(i64::MAX);
	TimeDelta::milliseconds(800 + 35 * chars.min(1_000)).min(TimeDelta::seconds(4))
}

/// Holds the next line of a reply back for as long as typing it would take.
pub(super) async fn pace_line(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	next: support_deliveries::Model
) -> Result<(), DbErr> {
	let card = Card::from_value(next.payload.get(CARD));
	if !card.lines {
		return Ok(());
	}
	let text = next
		.payload
		.get("content")
		.and_then(Value::as_str)
		.and_then(|sealed| cipher.decrypt(sealed).ok())
		.unwrap_or_default();
	let due = Utc::now() + typing_gap(&cards::plain(&card, &text));
	let mut active: support_deliveries::ActiveModel = next.into();
	active.next_attempt_at = Set(due.fixed_offset());
	active.update(db).await?;
	Ok(())
}

#[cfg(test)]
pub(super) fn category_id(ticket_id: Uuid, category: &str) -> String {
	format!("cat:{}:{category}", ticket_id.simple())
}

pub(super) fn category_select_id(ticket_id: Uuid) -> String {
	format!("cat:{}", ticket_id.simple())
}

pub(super) fn link_id(discord_user_id: &str) -> String {
	format!("link:{discord_user_id}")
}

pub(super) fn solved_id(ticket_id: Uuid, self_resolved: bool) -> String {
	format!(
		"solved:{}:{}",
		ticket_id.simple(),
		if self_resolved { "self" } else { "fixed" }
	)
}

pub(super) fn solved_row(ticket_id: Uuid) -> Value {
	json!({
		"type": 1,
		"components": [
			{
				"type": 2,
				"style": SUCCESS,
				"label": copy::ITS_FIXED,
				"emoji": { "name": "\u{2705}" },
				"custom_id": solved_id(ticket_id, false),
			},
			deliveries::button(SECONDARY, copy::FIXED_MYSELF, &solved_id(ticket_id, true)),
		],
	})
}

pub(super) const SOLVED_BUTTONS: &str = "solved_buttons";
pub(super) const RESEND: &str = "resend";

/// The Discord message a delivery became. Deliveries acked before it was kept
/// on them only have it on the support message.
pub(super) fn sent_as<'a>(
	delivery: &'a support_deliveries::Model,
	message: &'a support_messages::Model
) -> Option<&'a str> {
	delivery
		.payload
		.get("discord_message_id")
		.and_then(Value::as_str)
		.or(message.discord_message_id.as_deref())
}

pub(super) async fn drop_older_solved_buttons(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	keep: Uuid
) -> Result<(), DbErr> {
	let older = SupportDeliveries::find()
		.filter(support_deliveries::Column::TicketId.eq(ticket_id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(support_deliveries::Column::Id.ne(keep))
		.filter(Expr::cust(
			"(support_deliveries.payload->>'solved_buttons')::boolean IS TRUE"
		))
		.all(db)
		.await?;
	for row in older {
		let mut payload = row.payload.clone();
		payload[SOLVED_BUTTONS] = json!(false);
		if row.status != SupportDeliveryStatus::Sent {
			payload["components"] = json!([]);
		} else if let Some(message) = match row.message_id {
			Some(id) => SupportMessages::find_by_id(id)
				.filter(support_messages::Column::DeletedAt.is_null())
				.one(db)
				.await?,
			None => None
		} && let Some(discord_message_id) = sent_as(&row, &message)
		{
			let latest = SupportDeliveries::find()
				.filter(support_deliveries::Column::MessageId.eq(message.id))
				.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Edit))
				.filter(
					support_deliveries::Column::Status.ne(SupportDeliveryStatus::Failed)
				)
				.filter(Expr::cust(
					"support_deliveries.payload->>'content' IS NOT NULL"
				))
				.order_by_desc(support_deliveries::Column::CreatedAt)
				.one(db)
				.await?
				.unwrap_or_else(|| row.clone());
			if let Some(content) = latest.payload.get("content").cloned() {
				deliveries::enqueue(
					db,
					row.discord_user_id.as_deref(),
					SupportDeliveryKind::Edit,
					json!({
						"discord_message_id": discord_message_id,
						"content": content,
						"components": [],
						"card": row.payload.get(CARD).cloned().unwrap_or(Value::Null),
					}),
					Some(ticket_id),
					Some(message.id)
				)
				.await?;
			}
		}
		let mut active: support_deliveries::ActiveModel = row.into();
		active.payload = Set(payload);
		active.update(db).await?;
	}
	Ok(())
}

pub(super) fn rating_id(ticket_id: Uuid, up: bool) -> String {
	format!(
		"rate:{}:{}",
		ticket_id.simple(),
		if up { "up" } else { "down" }
	)
}

pub(super) fn same_id(choice_id: Uuid) -> String {
	format!("same:{}", choice_id.simple())
}

pub(super) fn new_id(choice_id: Uuid) -> String { format!("new:{}", choice_id.simple()) }

pub(super) fn category_components(
	settings: &SupportSettings,
	ticket_id: Uuid,
	picked: Option<&str>
) -> Vec<Value> {
	let options: Vec<Value> = settings
		.categories
		.iter()
		.take(25)
		.map(|category| {
			json!({
				"label": copy::category_label(category),
				"value": category,
				"default": picked == Some(category.as_str()),
			})
		})
		.collect();
	vec![json!({
		"type": 1,
		"components": [{
			"type": 3,
			"custom_id": category_select_id(ticket_id),
			"placeholder": copy::PICK_CATEGORY,
			"options": options,
		}],
	})]
}

pub(super) fn link_row(discord_user_id: &str) -> Value {
	json!({
		"type": 1,
		"components": [deliveries::button(SECONDARY, copy::LINK_BUTTON, &link_id(discord_user_id))],
	})
}

pub(super) fn rating_row(ticket_id: Uuid) -> Value {
	json!({
		"type": 1,
		"components": [
			{ "type": 2, "style": SECONDARY, "emoji": { "name": "\u{1F44D}" }, "custom_id": rating_id(ticket_id, true) },
			{ "type": 2, "style": SECONDARY, "emoji": { "name": "\u{1F44E}" }, "custom_id": rating_id(ticket_id, false) },
		],
	})
}

pub(super) fn welcome_components(
	settings: &SupportSettings,
	ticket: &support_tickets::Model,
	discord_user_id: &str,
	linked: bool
) -> Value {
	let mut rows = category_components(settings, ticket.id, ticket.category.as_deref());
	if !linked {
		rows.push(link_row(discord_user_id));
	}
	Value::Array(rows)
}

pub(super) async fn send_welcome(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	mode: AgentMode,
	contact: &support_contacts::Model,
	ticket: &support_tickets::Model,
	welcome: &support_messages::Model
) -> Result<Option<Uuid>, DbErr> {
	let Some(route) = route(db, ticket, contact).await? else {
		return Ok(None);
	};
	send_welcome_via(db, cipher, settings, mode, contact, ticket, welcome, route)
		.await
		.map(Some)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_welcome_via(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	mode: AgentMode,
	contact: &support_contacts::Model,
	ticket: &support_tickets::Model,
	welcome: &support_messages::Model,
	route: Route
) -> Result<Uuid, DbErr> {
	let previous = match ticket.previous_ticket_id {
		Some(id) => SupportTickets::find_by_id(id)
			.one(db)
			.await?
			.map(|previous| previous.number),
		None => None
	};
	let linked = contact.user_id.is_some();
	let mut content = localized::welcome(
		ticket.language.as_deref(),
		&settings.help_url,
		mode,
		persona::name(ticket)
	);
	if !linked {
		content.push_str("\n\n");
		content.push_str(copy::welcome_link_line());
	}
	let card = Card {
		number: Some(ticket.number),
		category: ticket.category.clone(),
		previous,
		..Card::system()
	};
	say(db, cipher, &route.discord_user_id, Say {
		ticket_id: Some(ticket.id),
		message_id: Some(welcome.id),
		content: &content,
		components: welcome_components(settings, ticket, &route.discord_user_id, linked),
		card,
		extra: json!({ "welcome_mode": mode })
	})
	.await
}

pub(super) async fn line(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model,
	ticket: &support_tickets::Model,
	content: &str,
	components: Value
) -> Result<Option<Uuid>, DbErr> {
	line_as(db, cipher, contact, ticket, content, components, Card::system()).await
}

pub(super) async fn line_as(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model,
	ticket: &support_tickets::Model,
	content: &str,
	components: Value,
	card: Card
) -> Result<Option<Uuid>, DbErr> {
	let Some(route) = route(db, ticket, contact).await? else {
		return Ok(None);
	};
	let id = say(db, cipher, &route.discord_user_id, Say {
		components,
		card,
		..Say::text(Some(ticket.id), content)
	})
	.await?;
	Ok(Some(id))
}

pub(super) async fn solved_line(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model,
	ticket: &support_tickets::Model,
	text: &str,
	with_rating: bool
) -> Result<Option<Uuid>, DbErr> {
	if !with_rating {
		return line(db, cipher, contact, ticket, text, json!([])).await;
	}
	let content = format!("{text}\n\n{}", copy::DID_THIS_HELP);
	line(
		db,
		cipher,
		contact,
		ticket,
		&content,
		json!([rating_row(ticket.id)])
	)
	.await
}

pub(super) async fn resend_missed(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model
) -> SupportResult<()> {
	let Some(discord_user_id) = contact.discord_user_id.as_deref() else {
		return Ok(());
	};
	let now = Utc::now();
	let missed = SupportDeliveries::find()
		.filter(support_deliveries::Column::DiscordUserId.eq(discord_user_id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(support_deliveries::Column::Status.eq(SupportDeliveryStatus::Failed))
		.filter(support_deliveries::Column::LastError.ne(RESENT))
		.filter(support_deliveries::Column::LastError.ne(MESSAGE_DELETED))
		.filter(support_deliveries::Column::TicketId.is_not_null())
		.filter(
			support_deliveries::Column::CreatedAt
				.gt((now - TimeDelta::days(MISSED_LOOKBACK_DAYS)).fixed_offset())
		)
		.order_by_asc(support_deliveries::Column::CreatedAt)
		.all(db)
		.await?;
	let mut by_ticket: Vec<(Uuid, Vec<support_deliveries::Model>)> = Vec::new();
	for row in missed {
		let Some(ticket_id) = row.ticket_id else {
			continue;
		};
		match by_ticket.iter_mut().find(|(id, _)| *id == ticket_id) {
			Some((_, rows)) => rows.push(row),
			None => by_ticket.push((ticket_id, vec![row]))
		}
	}
	for (ticket_id, rows) in by_ticket {
		let recent = SupportDeliveries::find()
			.filter(support_deliveries::Column::TicketId.eq(ticket_id))
			.filter(
				support_deliveries::Column::CreatedAt
					.gt((now - TimeDelta::days(1)).fixed_offset())
			)
			.filter(support_deliveries::Column::Status.ne(SupportDeliveryStatus::Sent))
			.filter(
				Condition::any()
					.add(support_deliveries::Column::LastError.is_null())
					.add(support_deliveries::Column::LastError.ne(MESSAGE_DELETED))
			)
			.filter(Expr::cust("payload ->> 'resend' = 'true'"))
			.one(db)
			.await?;
		if recent.is_some() {
			continue;
		}
		let Some(ticket) = SupportTickets::find_by_id(ticket_id).one(db).await? else {
			continue;
		};
		let last_of: HashMap<i64, Uuid> = rows
			.iter()
			.filter_map(|row| Some((row.message_id?, row.id)))
			.collect();
		let mut first = true;
		for row in rows {
			// Every piece of a split message holds the whole text, so one resend
			// covers them all. The last piece has the buttons and files.
			if row
				.message_id
				.is_some_and(|id| last_of.get(&id) != Some(&row.id))
			{
				let mut active: support_deliveries::ActiveModel = row.into();
				active.last_error = Set(Some(RESENT.to_owned()));
				active.update(db).await?;
				continue;
			}
			let current = ticket.status != SupportTicketStatus::Closed;
			let text = row
				.payload
				.get("content")
				.and_then(Value::as_str)
				.map(|value| cipher.decrypt(value))
				.transpose()?
				.unwrap_or_default();
			let card = Card::from_value(row.payload.get(CARD));
			let card = if !current {
				card.with_note(copy::old_ticket_note(ticket.number))
			} else if first {
				card.with_note(copy::MISSED_REPLY)
			} else {
				card
			};
			first = false;
			let components = if current {
				open_delivery_components(cipher, row.payload.get("components"))?
			} else {
				json!([])
			};
			let mut extra = json!({ RESEND: true });
			if let Some(solved) = row.payload.get(SOLVED_BUTTONS) {
				extra[SOLVED_BUTTONS] = solved.clone();
			}
			say(db, cipher, discord_user_id, Say {
				ticket_id: Some(ticket.id),
				message_id: row.message_id,
				content: &text,
				components,
				card,
				extra
			})
			.await?;
			let mut active: support_deliveries::ActiveModel = row.into();
			active.last_error = Set(Some(RESENT.to_owned()));
			active.update(db).await?;
		}
	}
	Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(super) struct InboundAttachment {
	pub(super) id: String,
	pub(super) url: String,
	pub(super) file_name: String,
	pub(super) size: u64,
	#[serde(default)]
	pub(super) content_type: Option<String>
}

pub(super) enum Fetched {
	Stored {
		file: InboundAttachment,
		prepared: attachments::Prepared,
		kind: SupportAttachmentKind
	},
	Reference(InboundAttachment),
	WrongType(String),
	TooBig(String),
	Failed(InboundAttachment),
	/// Not downloaded: its reported size wouldn't fit the ticket's daily cap.
	OverDaily(InboundAttachment)
}

pub(super) struct Intake {
	pub(super) fetched: Vec<Fetched>,
	pub(super) sent: usize,
	pub(super) max: usize
}

impl Intake {
	pub(super) fn count(&self) -> usize {
		self.fetched
			.iter()
			.filter(|fetched| {
				matches!(
					fetched,
					Fetched::Stored { .. }
						| Fetched::Reference(_)
						| Fetched::Failed(_)
						| Fetched::OverDaily(_)
				)
			})
			.count()
	}
}

#[derive(Debug, thiserror::Error)]
pub(super) enum FetchError {
	#[error("not a Discord CDN link")]
	Host,
	#[error("the file is over the cap")]
	TooBig,
	#[error("Discord answered {0}")]
	Status(u16),
	#[error(transparent)]
	Http(reqwest::Error)
}

impl From<reqwest::Error> for FetchError {
	fn from(error: reqwest::Error) -> Self { Self::Http(error.without_url()) }
}

pub(super) fn cdn_url(url: &str) -> Result<Url, FetchError> {
	let parsed = Url::parse(url).map_err(|_| FetchError::Host)?;
	if parsed.scheme() != "https"
		|| !parsed
			.host_str()
			.is_some_and(|host| CDN_HOSTS.contains(&host))
	{
		return Err(FetchError::Host);
	}
	Ok(parsed)
}

pub(super) fn url_expires_at(url: &str) -> Option<DateTime<Utc>> {
	let parsed = Url::parse(url).ok()?;
	let (_, value) = parsed.query_pairs().find(|(key, _)| key == "ex")?;
	let secs = i64::from_str_radix(&value, 16).ok()?;
	Utc.timestamp_opt(secs, 0).single()
}

pub(super) async fn download(
	client: &Client,
	url: &str,
	cap: u64
) -> Result<Vec<u8>, FetchError> {
	let url = cdn_url(url)?;
	let mut response = client.get(url).send().await?;
	if !response.status().is_success() {
		return Err(FetchError::Status(response.status().as_u16()));
	}
	if response.content_length().is_some_and(|length| length > cap) {
		return Err(FetchError::TooBig);
	}
	let mut bytes = Vec::new();
	while let Some(chunk) = response.chunk().await? {
		if (bytes.len() + chunk.len()) as u64 > cap {
			return Err(FetchError::TooBig);
		}
		bytes.extend_from_slice(&chunk);
	}
	Ok(bytes)
}

pub(super) async fn download_with_retries(
	client: &Client,
	url: &str,
	cap: u64
) -> Result<Vec<u8>, FetchError> {
	let mut attempt = 0;
	loop {
		match download(client, url, cap).await {
			Ok(bytes) => return Ok(bytes),
			Err(error @ (FetchError::Host | FetchError::TooBig)) => return Err(error),
			Err(error) => {
				attempt += 1;
				if attempt >= FETCH_ATTEMPTS {
					return Err(error);
				}
				tokio::time::sleep(Duration::from_millis(500 << attempt)).await;
			}
		}
	}
}

pub(super) fn guess_kind(file_name: &str) -> SupportAttachmentKind {
	match attachments::extension(file_name).as_deref() {
		Some("png" | "jpg" | "gif" | "webp" | "mp4" | "mov" | "webm") =>
			SupportAttachmentKind::Screenshot,
		_ => attachments::kind_for(file_name, Sniffed::Text)
	}
}

pub(super) async fn prepare_download(
	file: InboundAttachment,
	bytes: Vec<u8>,
	settings: &SupportSettings
) -> Fetched {
	if bytes.len() as u64 > attachments::max_file_bytes(&file.file_name, &settings.limits) {
		return Fetched::Reference(file);
	}
	let Some(sniffed) = attachments::sniff(&bytes, &file.file_name) else {
		return Fetched::WrongType(file.file_name);
	};
	let kind = attachments::kind_for(&file.file_name, sniffed);
	match attachments::prepare(bytes, &file.file_name).await {
		Ok(Some(prepared)) => Fetched::Stored {
			file,
			prepared,
			kind
		},
		Ok(None) => Fetched::WrongType(file.file_name),
		Err(error) => {
			tracing::warn!(error = %error, "couldn't redact a Discord attachment");
			Fetched::Failed(file)
		}
	}
}

pub(super) async fn fetch_files(
	client: &Client,
	settings: &SupportSettings,
	files: &[InboundAttachment],
	mut used_today: u64
) -> Intake {
	let limits = &settings.limits;
	let mut fetched = Vec::new();
	for file in files.iter().take(limits.attachments_per_message) {
		let mut file = file.clone();
		file.file_name = attachments::clean_name(&file.file_name);
		if !attachments::accepted_name(&file.file_name) {
			fetched.push(Fetched::WrongType(file.file_name));
			continue;
		}
		let cap = attachments::max_file_bytes(&file.file_name, limits);
		if file.size > attachments::reference_cap(&file.file_name, limits) {
			fetched.push(Fetched::TooBig(file.file_name));
		} else if file.size > cap {
			fetched.push(Fetched::Reference(file));
		} else if !fits_daily(
			&mut used_today,
			&file.file_name,
			file.size,
			limits.daily_ticket_bytes
		) {
			fetched.push(Fetched::OverDaily(file));
		} else {
			match download_with_retries(client, &file.url, cap).await {
				Ok(bytes) => fetched.push(prepare_download(file, bytes, settings).await),
				Err(FetchError::TooBig) => fetched.push(Fetched::Reference(file)),
				Err(error) => {
					tracing::debug!(error = %error, "couldn't fetch a Discord attachment");
					fetched.push(Fetched::Failed(file));
				}
			}
		}
	}
	Intake {
		fetched,
		sent: files.len(),
		max: limits.attachments_per_message
	}
}

/// Keeps one message from buffering more than a daily cap of files. Storing re-checks
/// the real sizes, since the ticket's usage can change before then.
fn fits_daily(used_today: &mut u64, file_name: &str, size: u64, daily: u64) -> bool {
	if *used_today + size > attachments::daily_cap(file_name, daily) {
		return false;
	}
	*used_today += size;
	true
}

pub(super) struct DiscordSource<'a> {
	pub(super) discord_user_id: &'a str,
	pub(super) dm_channel_id: &'a str,
	pub(super) discord_message_id: &'a str
}

pub(super) struct Stored {
	pub(super) added: Vec<support_attachments::Model>,
	pub(super) notes: Vec<String>,
	pub(super) written: Vec<String>
}

pub(super) async fn store_files(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	message: &support_messages::Model,
	source: &DiscordSource<'_>,
	intake: Intake
) -> SupportResult<Stored> {
	let mut stored = Stored {
		added: Vec::new(),
		notes: Vec::new(),
		written: Vec::new()
	};
	if let Err(error) = store_into(
		db,
		bucket,
		cipher,
		settings,
		message,
		source,
		intake,
		&mut stored
	)
	.await
	{
		attachments::remove_objects(bucket, &stored.written).await;
		return Err(error);
	}
	Ok(stored)
}

#[allow(clippy::too_many_arguments)]
async fn store_into(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	message: &support_messages::Model,
	source: &DiscordSource<'_>,
	intake: Intake,
	stored: &mut Stored
) -> SupportResult<()> {
	let mut wrong_type = Vec::new();
	let mut used_today = attachments::used_today(db, message).await?;
	let kept = intake.count();
	let now = Utc::now();
	for fetched in intake.fetched {
		let base = support_attachments::ActiveModel {
			id: Set(Uuid::now_v7()),
			message_id: Set(message.id),
			discord_channel_id: Set(Some(source.dm_channel_id.to_owned())),
			discord_message_id: Set(Some(source.discord_message_id.to_owned())),
			redacted: Set(false),
			created_at: Set(now.fixed_offset()),
			..Default::default()
		};
		let row = match fetched {
			Fetched::Stored {
				file,
				prepared,
				kind
			} => {
				let size = prepared.bytes.len() as u64;
				let daily = attachments::daily_cap(
					&file.file_name,
					settings.limits.daily_ticket_bytes
				);
				if used_today + size > daily {
					let retry_at = attachments::daily_frees_at(
						db,
						message.ticket_id,
						size,
						daily,
						None
					)
					.await?;
					stored.notes.push(copy::daily_bytes(
						daily,
						&file.file_name,
						&copy::discord_time(retry_at)
					));
					continue;
				}
				let id = Uuid::now_v7();
				let key = attachments::stored_key(message.ticket_id, id);
				bucket
					.put_object_with_content_type(
						&key,
						&prepared.bytes,
						&prepared.content_type
					)
					.await?;
				stored.written.push(key.clone());
				used_today += size;
				support_attachments::ActiveModel {
					id: Set(id),
					kind: Set(kind),
					storage: Set(SupportAttachmentStorage::Stored),
					s3_key: Set(Some(key)),
					file_name: Set(file.file_name),
					content_type: Set(prepared.content_type),
					size_bytes: Set(size as i64),
					discord_attachment_id: Set(Some(file.id)),
					redacted: Set(prepared.redacted),
					..base
				}
			}
			Fetched::Reference(file) => support_attachments::ActiveModel {
				kind: Set(guess_kind(&file.file_name)),
				storage: Set(SupportAttachmentStorage::DiscordRef),
				content_type: Set(file
					.content_type
					.clone()
					.unwrap_or_else(|| "application/octet-stream".to_owned())),
				size_bytes: Set(file.size as i64),
				discord_attachment_id: Set(Some(file.id)),
				discord_url_expires_at: Set(
					url_expires_at(&file.url).map(|at| at.fixed_offset())
				),
				discord_url: Set(Some(cipher.encrypt(&file.url))),
				file_name: Set(file.file_name),
				..base
			},
			Fetched::Failed(file) => {
				let id = Uuid::now_v7();
				deliveries::enqueue(
					db,
					Some(source.discord_user_id),
					SupportDeliveryKind::Refresh,
					json!({
						"dm_channel_id": source.dm_channel_id,
						"discord_message_id": source.discord_message_id,
						"intake": id,
					}),
					Some(message.ticket_id),
					Some(message.id)
				)
				.await?;
				support_attachments::ActiveModel {
					id: Set(id),
					kind: Set(guess_kind(&file.file_name)),
					storage: Set(SupportAttachmentStorage::Stored),
					content_type: Set(file
						.content_type
						.clone()
						.unwrap_or_else(|| "application/octet-stream".to_owned())),
					size_bytes: Set(file.size as i64),
					discord_attachment_id: Set(Some(file.id)),
					discord_url_expires_at: Set(
						url_expires_at(&file.url).map(|at| at.fixed_offset())
					),
					discord_url: Set(Some(cipher.encrypt(&file.url))),
					file_name: Set(file.file_name),
					..base
				}
			}
			Fetched::WrongType(name) => {
				wrong_type.push(name);
				continue;
			}
			Fetched::OverDaily(file) => {
				let daily = attachments::daily_cap(
					&file.file_name,
					settings.limits.daily_ticket_bytes
				);
				let retry_at = attachments::daily_frees_at(
					db,
					message.ticket_id,
					file.size,
					daily,
					None
				)
				.await?;
				stored.notes.push(copy::daily_bytes(
					daily,
					&file.file_name,
					&copy::discord_time(retry_at)
				));
				continue;
			}
			Fetched::TooBig(name) => {
				stored.notes.push(copy::reference_too_big(
					attachments::reference_cap(&name, &settings.limits),
					&name
				));
				continue;
			}
		};
		stored.added.push(row.insert(db).await?);
	}
	if !wrong_type.is_empty() {
		stored.notes.insert(0, copy::wrong_types(&wrong_type, kept));
	}
	if intake.sent > intake.max {
		stored
			.notes
			.insert(0, copy::too_many_files(intake.sent, intake.max));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use chrono::TimeDelta;

	use super::{cdn_url, fits_daily, typing_gap, url_expires_at};

	#[test]
	fn typing_gaps_grow_with_length_and_stop_at_four_seconds() {
		assert_eq!(typing_gap("hi"), TimeDelta::milliseconds(870));
		assert_eq!(typing_gap(&"x".repeat(500)), TimeDelta::seconds(4));
	}

	#[test]
	fn skips_downloads_past_the_daily_cap() {
		const MIB: u64 = 1024 * 1024;
		let daily = 25 * MIB;
		let mut used = 10 * MIB;
		assert!(fits_daily(&mut used, "latest.log", 10 * MIB, daily));
		assert_eq!(used, 20 * MIB);
		assert!(!fits_daily(&mut used, "big.png", 6 * MIB, daily));
		assert_eq!(used, 20 * MIB, "a skipped file doesn't count");
		assert!(fits_daily(&mut used, "small.png", 5 * MIB, daily));
		assert!(fits_daily(&mut used, "clip.mp4", 25 * MIB, daily));
		assert!(!fits_daily(&mut used, "other.webm", MIB, daily));

		let mut fresh = 0;
		assert!(fits_daily(&mut fresh, "clip.mov", 50 * MIB, daily));
		assert!(!fits_daily(&mut fresh, "tiny.txt", 1, daily));
	}

	#[test]
	fn only_discord_cdn_links_are_fetched() {
		assert!(cdn_url("https://cdn.discordapp.com/attachments/1/2/latest.log").is_ok());
		assert!(cdn_url("https://media.discordapp.net/attachments/1/2/a.png").is_ok());
		assert!(cdn_url("http://cdn.discordapp.com/attachments/1/2/latest.log").is_err());
		assert!(cdn_url("https://cdn.discordapp.com.evil.example/a.log").is_err());
		assert!(cdn_url("https://example.com/a.log").is_err());
	}

	#[test]
	fn expiry_comes_from_the_signed_link() {
		let expires = url_expires_at(
			"https://cdn.discordapp.com/attachments/1/2/a.log?ex=6760a1b0&is=1&hm=2"
		);
		assert_eq!(expires.map(|at| at.timestamp()), Some(0x6760a1b0));
		assert!(
			url_expires_at("https://cdn.discordapp.com/attachments/1/2/a.log").is_none()
		);
	}
}
