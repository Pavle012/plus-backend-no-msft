use tracing::{error, warn};

use crate::{
	api::ApiState,
	commands::ServeArgs,
	utils::{
		encrypted_columns::{ColumnKind, EncryptedColumn, IdType, column},
		encryption::{MessageCipher, PREFIX},
	},
};

pub(crate) const COLUMNS: &[EncryptedColumn] = &[
	column(
		"group_messages",
		IdType::BigInt,
		"content",
		ColumnKind::Text,
	),
	column(
		"group_message_edits",
		IdType::BigInt,
		"content",
		ColumnKind::Text,
	),
	column(
		"report_messages",
		IdType::BigInt,
		"content",
		ColumnKind::Text,
	),
	column(
		"report_messages",
		IdType::BigInt,
		"edits",
		ColumnKind::JsonEachFields(&["content"]),
	),
];

pub(crate) fn storage_allowed(args: &ServeArgs) -> bool {
	if !args.message_encryption_keys.is_empty()
		|| cfg!(debug_assertions)
		|| args.allow_plaintext_messages
	{
		return true;
	}
	error!(
		"MESSAGE_ENCRYPTION_KEYS is unset, so messages would be stored as plain text. Set \
		 it, or set MESSAGE_ENCRYPTION_ALLOW_PLAINTEXT=1 to allow plain text on purpose"
	);
	false
}

fn cipher(state: &ApiState) -> Option<&MessageCipher> {
	state.support_runtime.cipher().ok()
}

pub(crate) fn seal(state: &ApiState, plain: &str) -> String {
	match cipher(state) {
		Some(cipher) if !plain.is_empty() => cipher.encrypt(plain),
		_ => plain.to_owned(),
	}
}

pub(crate) fn seal_if_plain(state: &ApiState, stored: String) -> String {
	if stored.starts_with(PREFIX) {
		stored
	} else {
		seal(state, &stored)
	}
}

pub(crate) fn open(state: &ApiState, stored: &str) -> String {
	if !stored.starts_with(PREFIX) {
		return stored.to_owned();
	}
	let Some(cipher) = cipher(state) else {
		warn!("A stored message is encrypted but MESSAGE_ENCRYPTION_KEYS is unset");
		return String::new();
	};
	cipher.decrypt(stored).unwrap_or_else(|error| {
		warn!(key = ?MessageCipher::key_id_of(stored), "Unable to decrypt a stored message: {error}");
		String::new()
	})
}
