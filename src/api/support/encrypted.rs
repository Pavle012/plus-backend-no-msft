use entities::support_pointer_replies;
use sea_orm::Set;
use serde_json::{Value, json};

use crate::{
	api::support::discord::InboundAttachment,
	utils::{
		encrypted_columns::{ColumnKind, EncryptedColumn, IdType, column},
		encryption::{CipherError, MessageCipher}
	}
};

pub(crate) const COLUMNS: &[EncryptedColumn] = &[
	column(
		"support_messages",
		IdType::BigInt,
		"content",
		ColumnKind::Text
	),
	column(
		"support_queued_messages",
		IdType::BigInt,
		"content",
		ColumnKind::Text
	),
	column(
		"support_queued_messages",
		IdType::BigInt,
		"attachments",
		ColumnKind::JsonEach(&["discord", "url"])
	),
	column(
		"support_queued_messages",
		IdType::BigInt,
		"opening",
		ColumnKind::JsonString
	),
	column(
		"support_attachments",
		IdType::Uuid,
		"discord_url",
		ColumnKind::Text
	),
	EncryptedColumn {
		filter: Some("kind = 'edit'"),
		..column(
			"support_events",
			IdType::BigInt,
			"data",
			ColumnKind::JsonField(&["previous"])
		)
	},
	EncryptedColumn {
		filter: Some("kind = 'audit'"),
		..column(
			"support_events",
			IdType::BigInt,
			"data",
			ColumnKind::JsonField(&["finding"])
		)
	},
	column(
		"support_deliveries",
		IdType::Uuid,
		"payload",
		ColumnKind::JsonField(&["content"])
	),
	column(
		"support_deliveries",
		IdType::Uuid,
		"payload",
		ColumnKind::JsonField(&["components"])
	),
	column(
		"support_needs_you",
		IdType::Uuid,
		"data",
		ColumnKind::JsonString
	),
	column(
		"support_pointer_replies",
		IdType::Uuid,
		"content",
		ColumnKind::Text
	),
	column(
		"support_pointer_replies",
		IdType::Uuid,
		"replied_to_content",
		ColumnKind::Text
	),
	column(
		"support_pointer_replies",
		IdType::Uuid,
		"replied_to_author_name",
		ColumnKind::Text
	),
	column(
		"support_pointer_replies",
		IdType::Uuid,
		"author_names",
		ColumnKind::JsonString
	),
	column(
		"support_pointer_replies",
		IdType::Uuid,
		"replied_to_author_names",
		ColumnKind::JsonString
	),
	column(
		"support_tickets",
		IdType::Uuid,
		"agent_notes",
		ColumnKind::Text
	),
	column(
		"support_findings",
		IdType::BigInt,
		"content",
		ColumnKind::Text
	),
	column(
		"support_tracked_issues",
		IdType::BigInt,
		"title",
		ColumnKind::Text
	),
	EncryptedColumn {
		seal_plain: true,
		..column("support_reviews", IdType::Uuid, "note", ColumnKind::Text)
	},
	column(
		"support_regression_cases",
		IdType::Uuid,
		"first_messages",
		ColumnKind::JsonField(&["messages"])
	),
	EncryptedColumn {
		filter: Some("kind = 'kb_gap'"),
		seal_plain: true,
		..column(
			"support_alerts",
			IdType::Uuid,
			"data",
			ColumnKind::JsonField(&["question"])
		)
	}
];

pub(super) fn open_sealed_or_plain(
	cipher: &MessageCipher,
	value: Option<&str>
) -> Result<Option<String>, CipherError> {
	value
		.map(|value| match MessageCipher::key_id_of(value) {
			Some(_) => cipher.decrypt(value),
			None => Ok(value.to_owned())
		})
		.transpose()
}

pub(super) fn seal_queued_file(
	cipher: &MessageCipher,
	file: &InboundAttachment
) -> InboundAttachment {
	InboundAttachment {
		url: cipher.encrypt(&file.url),
		..file.clone()
	}
}

pub(super) fn open_queued_file(
	cipher: &MessageCipher,
	file: InboundAttachment
) -> Result<InboundAttachment, CipherError> {
	let url = cipher.decrypt(&file.url)?;
	Ok(InboundAttachment { url, ..file })
}

pub(super) fn seal_queued_opening(cipher: &MessageCipher, opening: &Value) -> Value {
	cipher.encrypt_json(opening)
}

pub(super) fn open_queued_opening(
	cipher: &MessageCipher,
	opening: &Value
) -> Result<Value, CipherError> {
	cipher.decrypt_json(opening)
}

pub(super) fn seal_delivery_components(
	cipher: &MessageCipher,
	components: &Value
) -> Value {
	cipher.encrypt_json(components)
}

pub(super) fn open_delivery_components(
	cipher: &MessageCipher,
	components: Option<&Value>
) -> Result<Value, CipherError> {
	match components {
		Some(sealed @ Value::String(_)) => cipher.decrypt_json(sealed),
		Some(components) => Ok(components.clone()),
		None => Ok(Value::Array(Vec::new()))
	}
}

#[cfg_attr(not(test), expect(dead_code, reason = "no needs-you writer yet"))]
pub(super) fn seal_needs_you_data(cipher: &MessageCipher, data: &Value) -> Value {
	cipher.encrypt_json(data)
}

#[cfg_attr(not(test), expect(dead_code, reason = "no needs-you reader yet"))]
pub(super) fn open_needs_you_data(
	cipher: &MessageCipher,
	data: Option<&Value>
) -> Result<Option<Value>, CipherError> {
	data.map(|data| cipher.decrypt_json(data)).transpose()
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct PointerText {
	pub(super) content: Option<String>,
	pub(super) replied_to_content: Option<String>,
	pub(super) replied_to_author_name: Option<String>,
	pub(super) author_names: Option<Vec<String>>,
	pub(super) replied_to_author_names: Option<Vec<String>>
}

impl PointerText {
	pub(super) fn seal_into(
		&self,
		cipher: &MessageCipher,
		row: &mut support_pointer_replies::ActiveModel
	) {
		let names = |names: &Option<Vec<String>>| {
			names
				.as_ref()
				.map(|names| cipher.encrypt_json(&json!(names)))
		};
		row.content = Set(cipher.encrypt_opt(self.content.as_deref()));
		row.replied_to_content =
			Set(cipher.encrypt_opt(self.replied_to_content.as_deref()));
		row.replied_to_author_name =
			Set(cipher.encrypt_opt(self.replied_to_author_name.as_deref()));
		row.author_names = Set(names(&self.author_names));
		row.replied_to_author_names = Set(names(&self.replied_to_author_names));
	}

	pub(super) fn open(
		cipher: &MessageCipher,
		row: &support_pointer_replies::Model
	) -> Result<Self, CipherError> {
		let names = |value: Option<&Value>| -> Result<Option<Vec<String>>, CipherError> {
			value
				.map(|value| {
					serde_json::from_value(cipher.decrypt_json(value)?)
						.map_err(|_| CipherError::Corrupt)
				})
				.transpose()
		};
		Ok(Self {
			content: cipher.decrypt_opt(row.content.as_deref())?,
			replied_to_content: cipher.decrypt_opt(row.replied_to_content.as_deref())?,
			replied_to_author_name: cipher
				.decrypt_opt(row.replied_to_author_name.as_deref())?,
			author_names: names(row.author_names.as_ref())?,
			replied_to_author_names: names(row.replied_to_author_names.as_ref())?
		})
	}
}

#[cfg(test)]
mod tests {
	use chrono::Utc;
	use entities::{
		sea_orm_active_enums::{SupportPointerMode, SupportPointerStatus},
		support_pointer_replies
	};
	use sea_orm::{IntoActiveModel, TryIntoModel};
	use serde_json::json;
	use uuid::Uuid;

	use super::{
		PointerText,
		open_delivery_components,
		open_needs_you_data,
		seal_delivery_components,
		seal_needs_you_data
	};
	use crate::utils::encryption::MessageCipher;

	fn cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("valid config")
			.expect("keys set")
	}

	#[test]
	fn needs_you_data_is_one_sealed_string() {
		let cipher = cipher();
		let data = json!({ "discord_user_id": "1", "minecraft_name": "Steve" });
		let sealed = seal_needs_you_data(&cipher, &data);
		assert!(
			sealed
				.as_str()
				.is_some_and(|sealed| !sealed.contains("Steve"))
		);
		assert_eq!(
			open_needs_you_data(&cipher, Some(&sealed)).expect("opens"),
			Some(data)
		);
		assert_eq!(open_needs_you_data(&cipher, None).expect("empty"), None);
	}

	#[test]
	fn delivery_components_are_sealed_and_plain_rows_still_open() {
		let cipher = cipher();
		let components =
			json!([{ "type": 2, "url": "https://example.org/not-me?t=secret" }]);
		let sealed = seal_delivery_components(&cipher, &components);
		assert!(
			sealed
				.as_str()
				.is_some_and(|sealed| !sealed.contains("secret"))
		);
		assert_eq!(
			open_delivery_components(&cipher, Some(&sealed)).expect("opens"),
			components
		);
		assert_eq!(
			open_delivery_components(&cipher, Some(&components)).expect("plain"),
			components
		);
		assert_eq!(
			open_delivery_components(&cipher, None).expect("empty"),
			json!([])
		);
	}

	#[test]
	fn pointer_text_round_trips_through_a_row() {
		let cipher = cipher();
		let text = PointerText {
			content: Some("how do I fix this".to_owned()),
			replied_to_content: None,
			replied_to_author_name: Some("Alex".to_owned()),
			author_names: Some(vec!["steve".to_owned(), "Steve".to_owned()]),
			replied_to_author_names: None
		};
		let mut row = row_model().into_active_model();
		text.seal_into(&cipher, &mut row);
		let model = row.try_into_model().expect("every field set");
		assert!(
			model
				.author_names
				.as_ref()
				.and_then(|names| names.as_str())
				.is_some_and(|names| !names.contains("teve"))
		);
		assert!(
			model
				.content
				.as_deref()
				.is_some_and(|content| !content.contains("fix"))
		);
		assert_eq!(PointerText::open(&cipher, &model).expect("opens"), text);
	}

	fn row_model() -> support_pointer_replies::Model {
		support_pointer_replies::Model {
			id: Uuid::nil(),
			channel_id: String::new(),
			message_id: String::new(),
			author_discord_user_id: String::new(),
			author_name: String::new(),
			repost_bot_id: None,
			content: None,
			replied_to_content: None,
			replied_to_author_discord_user_id: None,
			replied_to_author_name: None,
			author_names: None,
			replied_to_author_names: None,
			reply_to_author: false,
			score: 0.0,
			model_version: String::new(),
			mode: SupportPointerMode::Shadow,
			reply_message_id: None,
			status: SupportPointerStatus::Logged,
			open_pressed_at: None,
			not_a_question_at: None,
			not_a_question_by: None,
			example_id: None,
			created_at: Utc::now().fixed_offset()
		}
	}
}
