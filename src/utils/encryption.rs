use std::{collections::HashMap, fmt};

use aes_gcm::{
	Aes256Gcm,
	Key,
	KeyInit,
	Nonce,
	aead::{Aead, AeadCore, OsRng}
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;

pub(crate) const PREFIX: &str = "enc:v1:";
const NONCE_LEN: usize = 12;

#[derive(thiserror::Error, Debug)]
pub(crate) enum CipherConfigError {
	#[error("MESSAGE_ENCRYPTION_KEYS entries must look like `id:base64key`")]
	Malformed,
	#[error("Encryption key `{0}` must be 32 bytes of standard base64")]
	BadKey(String),
	#[error("Encryption key IDs may only use letters, digits, `-` and `_`")]
	BadId,
	#[error("MESSAGE_ENCRYPTION_KEY_ID `{0}` is not in MESSAGE_ENCRYPTION_KEYS")]
	MissingCurrent(String),
	#[error("MESSAGE_ENCRYPTION_KEY_ID is required when keys are set")]
	NoCurrent
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum CipherError {
	#[error("The value is not encrypted")]
	NotEncrypted,
	#[error("The value was sealed with unknown key `{0}`")]
	UnknownKey(String),
	#[error("The value is damaged or was sealed with another key")]
	Corrupt
}

#[derive(Clone)]
pub(crate) struct MessageCipher {
	keys: HashMap<String, Aes256Gcm>,
	current: String
}

impl fmt::Debug for MessageCipher {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("MessageCipher")
			.field("current", &self.current)
			.finish_non_exhaustive()
	}
}

fn valid_id(id: &str) -> bool {
	!id.is_empty()
		&& id
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

impl MessageCipher {
	pub(crate) fn from_config(
		keys: &str,
		current: &str
	) -> Result<Option<Self>, CipherConfigError> {
		let keys = keys.trim();
		if keys.is_empty() {
			return Ok(None);
		}
		let mut parsed = HashMap::new();
		for entry in keys
			.split(',')
			.map(str::trim)
			.filter(|entry| !entry.is_empty())
		{
			let (id, key) = entry.split_once(':').ok_or(CipherConfigError::Malformed)?;
			if !valid_id(id) {
				return Err(CipherConfigError::BadId);
			}
			let bytes = STANDARD
				.decode(key.trim())
				.ok()
				.filter(|bytes| bytes.len() == 32)
				.ok_or_else(|| CipherConfigError::BadKey(id.to_owned()))?;
			parsed.insert(
				id.to_owned(),
				Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&bytes))
			);
		}
		let current = current.trim();
		if current.is_empty() {
			return Err(CipherConfigError::NoCurrent);
		}
		if !parsed.contains_key(current) {
			return Err(CipherConfigError::MissingCurrent(current.to_owned()));
		}
		Ok(Some(Self {
			keys: parsed,
			current: current.to_owned()
		}))
	}

	pub(crate) fn current_key_id(&self) -> &str { &self.current }

	pub(crate) fn encrypt(&self, plain: &str) -> String {
		let cipher = &self.keys[&self.current];
		let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
		let sealed = cipher
			.encrypt(&nonce, plain.as_bytes())
			.expect("AES-GCM sealing only fails past 64 GiB");
		let mut bytes = Vec::with_capacity(NONCE_LEN + sealed.len());
		bytes.extend_from_slice(&nonce);
		bytes.extend_from_slice(&sealed);
		format!("{PREFIX}{}:{}", self.current, STANDARD.encode(bytes))
	}

	pub(crate) fn decrypt(&self, value: &str) -> Result<String, CipherError> {
		let rest = value
			.strip_prefix(PREFIX)
			.ok_or(CipherError::NotEncrypted)?;
		let (id, body) = rest.split_once(':').ok_or(CipherError::Corrupt)?;
		let cipher = self
			.keys
			.get(id)
			.ok_or_else(|| CipherError::UnknownKey(id.to_owned()))?;
		let bytes = STANDARD.decode(body).map_err(|_| CipherError::Corrupt)?;
		if bytes.len() <= NONCE_LEN {
			return Err(CipherError::Corrupt);
		}
		let (nonce, sealed) = bytes.split_at(NONCE_LEN);
		let plain = cipher
			.decrypt(Nonce::from_slice(nonce), sealed)
			.map_err(|_| CipherError::Corrupt)?;
		String::from_utf8(plain).map_err(|_| CipherError::Corrupt)
	}

	pub(crate) fn encrypt_opt(&self, plain: Option<&str>) -> Option<String> {
		plain.map(|plain| self.encrypt(plain))
	}

	pub(crate) fn decrypt_opt(
		&self,
		value: Option<&str>
	) -> Result<Option<String>, CipherError> {
		value.map(|value| self.decrypt(value)).transpose()
	}

	pub(crate) fn encrypt_json(&self, value: &Value) -> Value {
		Value::String(self.encrypt(&value.to_string()))
	}

	pub(crate) fn decrypt_json(&self, value: &Value) -> Result<Value, CipherError> {
		let sealed = value.as_str().ok_or(CipherError::NotEncrypted)?;
		serde_json::from_str(&self.decrypt(sealed)?).map_err(|_| CipherError::Corrupt)
	}

	pub(crate) fn key_id_of(value: &str) -> Option<&str> {
		value
			.strip_prefix(PREFIX)?
			.split_once(':')
			.map(|(id, _)| id)
	}

	pub(crate) fn is_stale(&self, value: &str) -> bool {
		Self::key_id_of(value).is_some_and(|id| id != self.current)
	}

	pub(crate) fn reseal(&self, value: &str) -> Result<String, CipherError> {
		Ok(self.encrypt(&self.decrypt(value)?))
	}

	pub(crate) fn current_prefix(&self) -> String { format!("{PREFIX}{}:", self.current) }
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{CipherError, MessageCipher};

	const KEY_A: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
	const KEY_B: &str = "HxweHRwbGhkYFxYVFBMSERAPDg0MCwoJCAcGBQQDAgE=";

	fn cipher(current: &str) -> MessageCipher {
		MessageCipher::from_config(&format!("a:{KEY_A},b:{KEY_B}"), current)
			.expect("valid config")
			.expect("keys set")
	}

	#[test]
	fn round_trips_and_names_its_key() {
		let cipher = cipher("a");
		let sealed = cipher.encrypt("hello </untrusted>");
		assert!(sealed.starts_with("enc:v1:a:"));
		assert!(!sealed.contains("hello"));
		assert_eq!(
			cipher.decrypt(&sealed).expect("opens"),
			"hello </untrusted>"
		);
		assert_ne!(cipher.encrypt("hello"), cipher.encrypt("hello"));
	}

	#[test]
	fn rotation_keeps_old_values_readable() {
		let old = cipher("a").encrypt("kept");
		let rotated = cipher("b");
		assert!(rotated.is_stale(&old));
		let resealed = rotated.reseal(&old).expect("reseals");
		assert!(!rotated.is_stale(&resealed));
		assert_eq!(rotated.decrypt(&resealed).expect("opens"), "kept");
	}

	#[test]
	fn stale_means_sealed_under_another_known_or_unknown_key() {
		let current = cipher("b");
		assert!(!current.is_stale("plain text"));
		assert!(!current.is_stale(&current.encrypt("x")));
		assert!(current.is_stale(&cipher("a").encrypt("x")));
		assert!(current.is_stale("enc:v1:gone:AAAA"));
		assert!(current.encrypt("x").starts_with(&current.current_prefix()));
		assert_eq!(MessageCipher::key_id_of("enc:v1:a:AAAA"), Some("a"));
		assert_eq!(MessageCipher::key_id_of("enc:v1:a"), None);
		assert!(matches!(
			current.reseal("plain"),
			Err(CipherError::NotEncrypted)
		));
	}

	#[test]
	fn json_values_seal_as_strings() {
		let cipher = cipher("a");
		let value = json!({"text": "hi", "names": ["x"]});
		let sealed = cipher.encrypt_json(&value);
		assert!(sealed.is_string());
		assert_eq!(cipher.decrypt_json(&sealed).expect("opens"), value);
	}

	#[test]
	fn refuses_tampering_and_plain_text() {
		let cipher = cipher("a");
		let mut sealed = cipher.encrypt("secret");
		sealed.pop();
		sealed.push('A');
		assert!(matches!(cipher.decrypt(&sealed), Err(CipherError::Corrupt)));
		assert!(matches!(
			cipher.decrypt("secret"),
			Err(CipherError::NotEncrypted)
		));
		let unknown = sealed.replacen("enc:v1:a:", "enc:v1:z:", 1);
		assert!(matches!(
			cipher.decrypt(&unknown),
			Err(CipherError::UnknownKey(_))
		));
	}

	#[test]
	fn config_is_checked() {
		assert!(
			MessageCipher::from_config("", "")
				.expect("empty is fine")
				.is_none()
		);
		assert!(MessageCipher::from_config("a:short", "a").is_err());
		assert!(MessageCipher::from_config(&format!("a:{KEY_A}"), "b").is_err());
		assert!(MessageCipher::from_config(&format!("a:{KEY_A}"), "").is_err());
		assert!(MessageCipher::from_config(&format!("a b:{KEY_A}"), "a b").is_err());
	}
}
