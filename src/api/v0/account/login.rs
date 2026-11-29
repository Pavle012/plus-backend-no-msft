use std::{sync::OnceLock, time::Duration};

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::post_with},
	operation::OperationInput,
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{FromRequestParts, Query, State, rejection::QueryRejection},
	http::{StatusCode, request::Parts},
	response::IntoResponse,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
	api::ApiState,
	database::{
		ClientInfo, DatabaseUserExt, record_client_day, record_client_info,
		record_daily_login, record_monthly_active_login, record_player_geo,
	},
};

const MOJANG_HAS_JOINED: &str = "https://sessionserver.mojang.com/session/minecraft/hasJoined";

/// Login behaviour, read once from the environment.
struct LoginConfig {
	/// Full URL of a Mojang-compatible `hasJoined` endpoint
	/// (env `SESSION_SERVER_URL`, defaults to Mojang).
	has_joined_url: String,
	/// Skip session verification and trust the `player` UUID sent by the
	/// client (env `TRUST_CLIENT_LOGIN=true`). Anyone can claim any identity.
	trust_client: bool,
}

fn login_config() -> &'static LoginConfig {
	static CONFIG: OnceLock<LoginConfig> = OnceLock::new();

	CONFIG.get_or_init(|| {
		let has_joined_url = std::env::var("SESSION_SERVER_URL")
		.ok()
		.map(|url| url.trim().to_owned())
		.filter(|url| !url.is_empty())
		.unwrap_or_else(|| MOJANG_HAS_JOINED.to_owned());
		let trust_client = matches!(
			std::env::var("TRUST_CLIENT_LOGIN").as_deref(),
									Ok("1" | "true" | "yes")
		);

		if trust_client {
			tracing::warn!(
				"TRUST_CLIENT_LOGIN is enabled: logins are NOT verified, anyone can impersonate any player"
			);
		} else if has_joined_url != MOJANG_HAS_JOINED {
			tracing::info!(%has_joined_url, "using a custom session server for login");
		}

		LoginConfig {
			has_joined_url,
			trust_client,
		}
	})
}

#[derive(Deserialize)]
pub struct SessionserverLoginSuccess {
	id: Uuid,
}

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum LoginError {
	#[error("The passed player UUID was not a valid UUID: {0}")]
	InvalidUuid(#[from] QueryRejection),
	#[error("Unable to authenticate with the session server: {0}")]
	SessionserverAuthentication(#[source] reqwest::Error),
	#[error("Unable to construct authentication token: {0}")]
	TokenCreation(#[from] pasetors::errors::Error),
	#[error("Unable to update login analytics: {0}")]
	Database(#[from] sea_orm::error::DbErr),
	#[error("Session server authentication did not succeed")]
	Unauthorized,
	#[error("Trusted login requires the `player` UUID query parameter")]
	MissingPlayer,
	#[error("The username is not valid for trusted login")]
	InvalidUsername,
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("login")
	.summary("Log in as a minecraft player")
	.description(
		"Logs in using Minecraft session server authentication (Mojang by default, \
or SESSION_SERVER_URL). With TRUST_CLIENT_LOGIN enabled the `player` UUID \
is trusted without verification.",
	)
	.tag("account")
	.response_with::<{ StatusCode::INTERNAL_SERVER_ERROR.as_u16() }, String, _>(
		|res| {
			res.description(
				"An internal server error occurred while trying to log in",
			)
		},
	)
}

impl IntoResponse for LoginError {
	fn into_response(self) -> axum::response::Response {
		crate::api::error_response(
			match self {
				Self::InvalidUuid(_) => StatusCode::BAD_REQUEST,
								   Self::SessionserverAuthentication(_) => StatusCode::INTERNAL_SERVER_ERROR,
								   Self::TokenCreation(_) => StatusCode::INTERNAL_SERVER_ERROR,
								   Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
								   Self::Unauthorized => StatusCode::UNAUTHORIZED,
								   Self::MissingPlayer => StatusCode::BAD_REQUEST,
								   Self::InvalidUsername => StatusCode::BAD_REQUEST,
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LoginQuery {
	/// The username of the player to login as
	#[schemars(example = &"Hypixel")]
	username: String,
	/// The serverId that was given to Mojang for authentication
	///
	/// This should ideally be randomly generated on the client
	#[schemars(example = &"FnuhJQCStLeUOIwnrHgBjiTolqWRBBSe")]
	server_id: String,
	/// The player's UUID. Only used when the backend runs with
	/// `TRUST_CLIENT_LOGIN` enabled; ignored otherwise.
	player: Option<Uuid>,
	/// Version of the PolyPlus mod. Optional; older clients omit it.
	#[schemars(example = &"1.4.2")]
	client_version: Option<String>,
	#[schemars(example = &"1.21.4")]
	minecraft_version: Option<String>,
	#[schemars(example = &"fabric")]
	loader: Option<String>,
	#[schemars(example = &"windows")]
	os: Option<String>,
	#[schemars(example = &"10.0.22631")]
	os_version: Option<String>,
	#[schemars(example = &"21.0.5")]
	java_version: Option<String>,
}

struct ClientCountry(Option<String>);

/// Cloudflare's placeholders: `XX` for an unresolvable address, `T1` for Tor.
const UNRESOLVED_COUNTRIES: [&str; 2] = ["XX", "T1"];

fn normalize_country(value: &str) -> Option<String> {
	let country = value.trim().to_ascii_uppercase();

	(country.len() == 2
	&& country.bytes().all(|b| b.is_ascii_uppercase())
	&& !UNRESOLVED_COUNTRIES.contains(&country.as_str()))
	.then_some(country)
}

impl OperationInput for ClientCountry {
	fn operation_input(
		_ctx: &mut aide::generate::GenContext,
		_operation: &mut aide::openapi::Operation,
	) {
	}
}

impl<S: Sync> FromRequestParts<S> for ClientCountry {
	type Rejection = std::convert::Infallible;

	async fn from_request_parts(
		parts: &mut Parts,
		_state: &S,
	) -> Result<Self, Self::Rejection> {
		Ok(Self(
			parts
			.headers
			.get("cf-ipcountry")
			.and_then(|value| value.to_str().ok())
			.and_then(normalize_country),
		))
	}
}

/// Drops anything that does not look like a version or platform string, so
/// a malformed value cannot skew the rollup.
fn normalize_client_field(value: Option<String>) -> Option<String> {
	let value = value?.trim().to_owned();

	if value.is_empty() || value.len() > MAX_CLIENT_FIELD_LEN {
		return None;
	}

	value
	.chars()
	.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | ' '))
	.then_some(value)
}

const MAX_CLIENT_FIELD_LEN: usize = 64;

/// Minecraft-style usernames: 1-32 letters, digits or underscores.
fn is_plausible_username(name: &str) -> bool {
	(1..=32).contains(&name.len())
	&& name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A response given on successful a payment restore
#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct LoginResponse {
	/// The authentication token to use for requests to the plus backend.
	/// These tokens are valid for 2 hours after their issue date.
	token: String,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/login", post_with(self::endpoint, self::endpoint_doc))
}

/// Asks a Mojang-compatible session server whether `username` has joined
/// `server_id`, returning the verified player UUID.
async fn verify_has_joined(
	state: &ApiState,
	has_joined_url: &str,
	username: &str,
	server_id: &str,
) -> Result<Uuid, LoginError> {
	let response = state
	.client
	.get(has_joined_url)
	.query(&[("username", username), ("serverId", server_id)])
	.send()
	.await
	.map_err(LoginError::SessionserverAuthentication)?;

	// Mojang answers 204 when the player has not joined; some
	// authlib-injector servers answer 403 or 404 instead.
	if matches!(
		response.status(),
				StatusCode::NO_CONTENT | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
	) {
		return Err(LoginError::Unauthorized);
	}

	let response = response
	.error_for_status()
	.map_err(LoginError::SessionserverAuthentication)?;

	// 200 w/ JSON data is returned on success
	if response.status() != StatusCode::OK {
		return Err(LoginError::Unauthorized);
	}

	let body = response
	.text()
	.await
	.map_err(LoginError::SessionserverAuthentication)?;

	let parsed: SessionserverLoginSuccess =
	serde_json::from_str(&body).map_err(|_| LoginError::Unauthorized)?;

	Ok(parsed.id)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
				  ClientCountry(country): ClientCountry,
				  Query(query): Query<LoginQuery>,
) -> Result<Json<LoginResponse>, LoginError> {
	let config = login_config();

	let player_uuid = if config.trust_client {
		if !is_plausible_username(&query.username) {
			return Err(LoginError::InvalidUsername);
		}
		query.player.ok_or(LoginError::MissingPlayer)?
	} else {
		verify_has_joined(
			&state,
			&config.has_joined_url,
			&query.username,
			&query.server_id,
		)
		.await?
	};

	let player =
	entities::prelude::User::get_or_create(&state.database, player_uuid).await?;
	entities::prelude::User::set_username(&state.database, player.id, &query.username)
	.await?;

	record_monthly_active_login(&state.database, player.id).await?;
	record_daily_login(&state.database, player.id).await?;

	let client_info = ClientInfo {
		client_version: normalize_client_field(query.client_version),
		minecraft_version: normalize_client_field(query.minecraft_version),
		loader: normalize_client_field(query.loader),
		os: normalize_client_field(query.os),
		os_version: normalize_client_field(query.os_version),
		java_version: normalize_client_field(query.java_version),
	};
	// Only the mod reports these, so they are what marks a token as a game client.
	let is_game_client = !client_info.is_empty();

	record_client_day(&state.database, player.id, &client_info, country.as_deref())
	.await?;
	record_client_info(&state.database, player.id, client_info).await?;

	if let Some(country) = country {
		record_player_geo(&state.database, player.id, &country).await?;
	}

	let token = super::mint_token(
		&state,
		player_uuid,
		is_game_client,
		Duration::from_secs(60 * 60 * 2 /* 2h */),
								  super::TokenAccess::Player,
	)?;

	#[cfg(debug_assertions)]
	tracing::debug!(%token, %player.id, "authenticated player");

	Ok(Json(LoginResponse { token }))
}

#[cfg(test)]
mod tests {
	use super::{is_plausible_username, normalize_country};

	#[test]
	fn keeps_country_codes_and_drops_everything_else() {
		assert_eq!(normalize_country("pl").as_deref(), Some("PL"));
		assert_eq!(normalize_country("DE").as_deref(), Some("DE"));

		for unresolved in ["XX", "T1", "", "GBR", "1", "P1", "  "] {
			assert_eq!(
				normalize_country(unresolved),
					   None,
			  "{unresolved:?} is not a country we can store",
			);
		}
	}

	#[test]
	fn accepts_only_minecraft_style_usernames() {
		for good in ["Pavle", "a", "Some_Name_12", "A23456789012345678901234567890_2"] {
			assert!(is_plausible_username(good), "{good:?} should be accepted");
		}

		for bad in ["", "has space", "bad-name", "ünï", "A234567890123456789012345678901_2_"] {
			assert!(!is_plausible_username(bad), "{bad:?} should be rejected");
		}
	}
}
