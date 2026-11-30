use std::time::Duration;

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
		record_daily_login, record_first_login, record_monthly_active_login,
		record_player_geo,
	},
};

#[derive(Deserialize)]
pub struct SessionserverLoginSuccess {
	id: Uuid,
}

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum LoginError {
	#[error("The passed player UUID was not a valid UUID: {0}")]
	InvalidUuid(#[from] QueryRejection),
	#[error("Unable to authenticate with mojang API: {0}")]
	SessionserverAuthentication(#[source] reqwest::Error),
	#[error("Unable to construct authentication token: {0}")]
	TokenCreation(#[from] pasetors::errors::Error),
	#[error("Unable to update login analytics: {0}")]
	Database(#[from] sea_orm::error::DbErr),
	#[error("Mojang sessionserver authentication did not suceeed")]
	Unauthorized,
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("login")
		.summary("Log in as a minecraft player")
		.description("Logs in using mojang sessionserver authentication")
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

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
	ClientCountry(country): ClientCountry,
	Query(query): Query<LoginQuery>,
) -> Result<Json<LoginResponse>, LoginError> {
	let response = state
		.client
		.get("https://sessionserver.mojang.com/session/minecraft/hasJoined")
		.query(&[
			("username", query.username.clone()),
			("serverId", query.server_id),
		])
		.send()
		.await
		.map_err(LoginError::SessionserverAuthentication)?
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
	let player =
		entities::prelude::User::get_or_create(&state.database, parsed.id).await?;
	entities::prelude::User::set_username(&state.database, player.id, &query.username)
		.await?;

	record_first_login(&state.database, &player).await?;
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
		parsed.id,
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
	use super::normalize_country;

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
}
