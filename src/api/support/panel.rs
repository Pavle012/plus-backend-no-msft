use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportDeliveryKind, SupportDeliveryStatus},
	support_contacts,
	support_deliveries
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	Statement,
	TransactionTrait,
	Value as DbValue,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		copy,
		deliveries::{self, SECONDARY},
		history,
		pointer,
		settings::{PanelField, SupportPanelSettings},
		stream::{AckOutcome, FORBIDDEN}
	}
};

pub(super) const OPEN_ID: &str = "panel_open";
const COLOR: u32 = 0x2639DD;
const ACK_WAIT: Duration = Duration::from_secs(10);
const TITLE_MAX: usize = 256;
const FIELDS_MAX: usize = 25;
const NAME_MAX: usize = 256;
const VALUE_MAX: usize = 1024;
const FOOTER_MAX: usize = 2048;
const EMBED_MAX: usize = 6000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(super) struct PanelContent {
	pub(super) title: String,
	pub(super) fields: Vec<PanelField>,
	pub(super) footer: String,
	pub(super) emoji: Option<String>
}

fn chars(text: &str) -> usize { text.chars().count() }

fn markup(emoji: &str) -> String {
	if !emoji.is_empty() && emoji.bytes().all(|byte| byte.is_ascii_digit()) {
		format!("<:plus:{emoji}>")
	} else {
		emoji.to_owned()
	}
}

fn field_name(emoji: Option<&str>, name: &str) -> String {
	match emoji {
		Some(emoji) => format!("{} {name}", markup(emoji)),
		None => name.to_owned()
	}
}

pub(super) fn problem(content: &PanelContent) -> Option<&'static str> {
	let emoji = content.emoji.as_deref();
	if content.title.trim().is_empty() {
		return Some("The panel needs a title.");
	}
	if chars(&content.title) > TITLE_MAX {
		return Some("The title can be at most 256 characters.");
	}
	if content.fields.len() > FIELDS_MAX {
		return Some("The panel can have at most 25 fields.");
	}
	if content
		.fields
		.iter()
		.any(|field| field.name.trim().is_empty() || field.value.trim().is_empty())
	{
		return Some("Every field needs a name and a value.");
	}
	if content
		.fields
		.iter()
		.any(|field| chars(&field_name(emoji, &field.name)) > NAME_MAX)
	{
		return Some("A field name can be at most 256 characters, counting the emoji.");
	}
	if content
		.fields
		.iter()
		.any(|field| chars(&field.value) > VALUE_MAX)
	{
		return Some("A field value can be at most 1024 characters.");
	}
	if chars(&content.footer) > FOOTER_MAX {
		return Some("The footer can be at most 2048 characters.");
	}
	let total = chars(&content.title)
		+ chars(&content.footer)
		+ content
			.fields
			.iter()
			.map(|field| chars(&field_name(emoji, &field.name)) + chars(&field.value))
			.sum::<usize>();
	if total > EMBED_MAX {
		return Some("The panel can hold at most 6000 characters in all.");
	}
	None
}

fn emoji_json(emoji: &str) -> Value {
	let emoji = markup(emoji);
	let custom = emoji
		.strip_prefix('<')
		.and_then(|rest| rest.strip_suffix('>'))
		.and_then(|inner| {
			let mut parts = inner.split(':');
			let animated = parts.next()?;
			let name = parts.next()?;
			let id = parts.next()?;
			(parts.next().is_none()
				&& (animated.is_empty() || animated == "a")
				&& !name.is_empty()
				&& !id.is_empty()
				&& id.bytes().all(|byte| byte.is_ascii_digit()))
			.then(|| json!({ "name": name, "id": id, "animated": animated == "a" }))
		});
	custom.unwrap_or_else(|| json!({ "name": emoji.as_str() }))
}

pub(super) fn embed(content: &PanelContent) -> Value {
	let emoji = content.emoji.as_deref();
	let mut embed = json!({
		"title": content.title,
		"color": COLOR,
		"fields": content
			.fields
			.iter()
			.map(|field| json!({
				"name": field_name(emoji, &field.name),
				"value": field.value,
				"inline": false,
			}))
			.collect::<Vec<_>>(),
	});
	if !content.footer.trim().is_empty() {
		embed["footer"] = json!({ "text": content.footer });
	}
	embed
}

pub(super) fn components(content: &PanelContent) -> Value {
	let mut button = deliveries::button(SECONDARY, copy::OPEN_A_TICKET, OPEN_ID);
	if let Some(emoji) = content.emoji.as_deref() {
		button["emoji"] = emoji_json(emoji);
	}
	json!([{ "type": 1, "components": [button] }])
}

pub(super) fn message_url(
	guild_id: Option<&str>,
	channel_id: Option<&str>,
	message_id: Option<&str>
) -> Option<String> {
	match (guild_id, channel_id, message_id) {
		(Some(guild), Some(channel), Some(message)) => Some(format!(
			"https://discord.com/channels/{guild}/{channel}/{message}"
		)),
		_ => None
	}
}

pub(super) async fn post(
	state: &ApiState,
	channel_id: &str,
	content: &PanelContent,
	posted_by: i32
) -> SupportResult<Option<String>> {
	let hub = state.support_runtime.stream();
	let current = state.settings.get().support.panel.clone();
	let replaces = match (&current.channel_id, &current.message_id) {
		(Some(channel), Some(message)) =>
			json!({ "channel_id": channel, "message_id": message }),
		_ => Value::Null
	};
	let payload = json!({
		"channel_id": channel_id,
		"embeds": [embed(content)],
		"components": components(content),
		"replaces": replaces,
		"panel": content,
		"posted_by": posted_by,
	});
	let delivery_id = Uuid::now_v7();
	let txn = state.database.begin().await?;
	txn.execute(Statement::from_string(
		DbBackend::Postgres,
		"SELECT pg_advisory_xact_lock(hashtext('support_panel'))"
	))
	.await?;
	let pending = SupportDeliveries::find()
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Panel))
		.filter(support_deliveries::Column::Status.eq(SupportDeliveryStatus::Pending))
		.count(&txn)
		.await?;
	if pending > 0 {
		return Err(SupportError::conflict(
			"panel_pending",
			"An earlier panel post is still waiting for the bot."
		));
	}
	deliveries::enqueue_with_id(
		&txn,
		delivery_id,
		None,
		SupportDeliveryKind::Panel,
		payload,
		None,
		None
	)
	.await?;
	let ack = hub.expect_ack(delivery_id);
	txn.commit().await?;
	match ack.wait(ACK_WAIT).await {
		Some(AckOutcome::Sent { discord_message_id }) => Ok(discord_message_id),
		Some(AckOutcome::Failed { error }) if error == FORBIDDEN =>
			Err(SupportError::DiscordRefused),
		Some(AckOutcome::Failed { error }) => Err(SupportError::DiscordFailed(error)),
		None => Err(SupportError::BotOffline)
	}
}

pub(super) async fn record_post(state: &ApiState, payload: &Value, message_id: &str) {
	let content = payload
		.get("panel")
		.cloned()
		.and_then(|value| serde_json::from_value::<PanelContent>(value).ok());
	let (Some(content), Some(channel_id)) =
		(content, payload.get("channel_id").and_then(Value::as_str))
	else {
		tracing::warn!("a panel post's ack came back without its content");
		return;
	};
	let posted_by = payload
		.get("posted_by")
		.and_then(Value::as_i64)
		.and_then(|id| i32::try_from(id).ok());
	let panel = SupportPanelSettings {
		channel_id: Some(channel_id.to_owned()),
		message_id: Some(message_id.to_owned()),
		title: content.title,
		fields: content.fields,
		footer: content.footer,
		emoji: content.emoji,
		posted_at: Some(Utc::now()),
		posted_by
	};
	match state
		.settings
		.update(json!({ "support": { "panel": panel } }))
	{
		Ok((before, after)) => {
			history::record_or_log(
				state,
				&before,
				&after,
				posted_by,
				json!({ "via": "panel" })
			)
			.await;
			pointer::notify_config(state, &before, &after);
		}
		Err(error) => {
			tracing::error!(%error, "couldn't store the posted support panel");
		}
	}
}

pub(super) async fn clear_greeting_after(
	db: &impl ConnectionTrait,
	discord_user_id: &str,
	delivery_id: Uuid,
	created_at: DateTime<FixedOffset>
) -> Result<(), DbErr> {
	SupportContacts::update_many()
		.col_expr(
			support_contacts::Column::PanelGreeting,
			Expr::value(Option::<Value>::None)
		)
		.filter(support_contacts::Column::DiscordUserId.eq(discord_user_id))
		.filter(Expr::cust_with_values(
			"panel_greeting ->> 'delivery_id' <> $1 \
			 AND (panel_greeting ->> 'at')::timestamptz <= $2",
			[
				DbValue::from(delivery_id.to_string()),
				DbValue::from(created_at)
			]
		))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn clear_greeting_of(
	db: &impl ConnectionTrait,
	discord_user_id: &str,
	delivery_id: Uuid
) -> Result<(), DbErr> {
	SupportContacts::update_many()
		.col_expr(
			support_contacts::Column::PanelGreeting,
			Expr::value(Option::<Value>::None)
		)
		.filter(support_contacts::Column::DiscordUserId.eq(discord_user_id))
		.filter(Expr::cust_with_values(
			"panel_greeting ->> 'delivery_id' = $1",
			[delivery_id.to_string()]
		))
		.exec(db)
		.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{PanelContent, components, embed, problem};
	use crate::api::support::settings::{PanelField, SupportPanelSettings};

	fn content(emoji: Option<&str>) -> PanelContent {
		let defaults = SupportPanelSettings::default();
		PanelContent {
			title: defaults.title,
			fields: defaults.fields,
			footer: defaults.footer,
			emoji: emoji.map(str::to_owned)
		}
	}

	#[test]
	fn the_default_panel_fits_and_puts_the_emoji_before_each_field() {
		let panel = content(Some("<:added:1234567890123456789>"));
		assert_eq!(problem(&panel), None);
		let embed = embed(&panel);
		assert_eq!(embed["color"], json!(0x2639DD));
		assert_eq!(
			embed["fields"][0]["name"],
			json!("<:added:1234567890123456789> OneClient / in-game support")
		);
		let button = &components(&panel)[0]["components"][0];
		assert_eq!(button["custom_id"], json!("panel_open"));
		assert_eq!(button["style"], json!(2));
		assert_eq!(
			button["emoji"],
			json!({ "name": "added", "id": "1234567890123456789", "animated": false })
		);
		assert!(components(&content(None))[0]["components"][0]["emoji"].is_null());
	}

	#[test]
	fn content_over_discord_limits_is_refused() {
		let mut panel = content(None);
		panel.title = "t".repeat(257);
		assert!(problem(&panel).is_some());
		let mut panel = content(Some("<:added:1234567890123456789>"));
		panel.fields[0].name = "n".repeat(250);
		assert!(problem(&panel).is_some());
		let mut panel = content(None);
		panel.fields = (0..26)
			.map(|index| PanelField {
				name: format!("field {index}"),
				value: "v".to_owned()
			})
			.collect();
		assert!(problem(&panel).is_some());
		let mut panel = content(None);
		panel.fields = (0..6)
			.map(|index| PanelField {
				name: format!("field {index}"),
				value: "v".repeat(1024)
			})
			.collect();
		assert!(problem(&panel).is_some());
		let mut panel = content(None);
		panel.fields[1].value = " ".to_owned();
		assert!(problem(&panel).is_some());
	}
}
