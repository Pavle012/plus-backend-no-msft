use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde::Deserialize;
use uuid::Uuid;

const MAX_USERNAME_CHARS: usize = 16;
// without it, a hung Mowojang request would never reach the Mojang fallback.
const MOWOJANG_TIMEOUT: Duration = Duration::from_secs(5);

/// A Minecraft account's UUID and current username.
#[derive(Deserialize)]
pub(in crate::api) struct MojangProfile {
	pub id: Uuid,
	pub name: String,
}

/// Whether `name` could be a Minecraft username.
pub(in crate::api) fn is_minecraft_username(name: &str) -> bool {
	!name.is_empty()
		&& name.len() <= MAX_USERNAME_CHARS
		&& name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Looks up the account behind a username, or `None` if no account has it.
pub(in crate::api) async fn fetch_profile_by_username(
	client: &Client,
	username: &str,
) -> reqwest::Result<Option<MojangProfile>> {
	// Mowojang's endpoint also resolves UUIDs, so anything else must not reach it.
	if !is_minecraft_username(username) {
		return Ok(None);
	}
	fetch_profile(
		client,
		username,
		&format!("https://api.mojang.com/users/profiles/minecraft/{username}"),
	)
	.await
}

/// Looks up the account with a UUID, or `None` if no account has it.
pub(in crate::api) async fn fetch_profile_by_uuid(
	client: &Client,
	uuid: Uuid,
) -> reqwest::Result<Option<MojangProfile>> {
	let uuid = uuid.as_simple();
	fetch_profile(
		client,
		&uuid.to_string(),
		&format!("https://sessionserver.mojang.com/session/minecraft/profile/{uuid}"),
	)
	.await
}

/// Whether Mojang has an account with this UUID. On another host than logins,
/// whose rate limit it must not eat into.
pub(in crate::api) async fn is_account(
	client: &Client,
	uuid: Uuid,
) -> reqwest::Result<bool> {
	let response = client
		.get(format!(
			"https://api.minecraftservices.com/minecraft/profile/lookup/{uuid}"
		))
		.send()
		.await?;
	if response.status() == StatusCode::NOT_FOUND {
		return Ok(false);
	}
	response.error_for_status().map(|_| true)
}

/// Asks the cached Mowojang mirror for `key` (a username or UUID) and falls back
/// to Mojang's rate-limited `mojang_url` when the mirror gives no usable answer.
async fn fetch_profile(
	client: &Client,
	key: &str,
	mojang_url: &str,
) -> reqwest::Result<Option<MojangProfile>> {
	let mirrored = async {
		client
			.get(format!("https://mowojang.matdoes.dev/{key}"))
			.timeout(MOWOJANG_TIMEOUT)
			.send()
			.await?
			.error_for_status()?
			.json::<MojangProfile>()
			.await
	};
	match mirrored.await {
		Ok(profile) => return Ok(Some(profile)),
		Err(error) if error.status() == Some(StatusCode::NOT_FOUND) => return Ok(None),
		Err(error) => {
			tracing::warn!(%error, "Mowojang profile lookup failed, asking Mojang")
		}
	}

	let response = client.get(mojang_url).send().await?;
	if matches!(
		response.status(),
		StatusCode::NOT_FOUND | StatusCode::NO_CONTENT
	) {
		return Ok(None);
	}
	response.error_for_status()?.json().await.map(Some)
}

#[cfg(test)]
mod tests {
	use super::is_minecraft_username;

	#[test]
	fn only_usernames_reach_mowojang() {
		assert!(is_minecraft_username("Notch_1"));
		assert!(!is_minecraft_username(""));
		assert!(!is_minecraft_username("069a79f444e94726a5befca90e38aaf5"));
		assert!(!is_minecraft_username(
			"069a79f4-44e9-4726-a5be-fca90e38aaf5"
		));
		assert!(!is_minecraft_username("users/profiles"));
	}
}
