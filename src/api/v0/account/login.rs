use std::{sync::OnceLock, time::Duration};

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Query, State, rejection::QueryRejection},
	http::{HeaderValue, StatusCode, header::RETRY_AFTER},
	response::IntoResponse,
};
use chrono::{DateTime, TimeDelta, Utc};
use entities::user;
use schemars::JsonSchema;
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tracing::warn;
use uuid::Uuid;

use super::{
	AuthTime, AuthenticatedPlayer, TokenAccess,
	login_key::{self, KeyAuthError, LoginKeyHeader},
	mint_token,
};
use crate::{
	api::{ApiState, buyer::ClientCountry},
	database::{
		ClientInfo, DatabaseUserExt, record_client_day, record_client_info,
		record_daily_login, record_first_login, record_monthly_active_login,
		record_player_geo,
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
        /// Require a personal login key issued by the Discord bot
        /// (env `REQUIRE_LOGIN_KEY=true`). The client still supplies the UUID, the
        /// key is what proves who is calling. Takes precedence over the two modes above.
        require_key: bool,
}

fn env_flag(name: &str) -> bool {
        matches!(std::env::var(name).as_deref(), Ok("1" | "true" | "yes"))
}

fn login_config() -> &'static LoginConfig {
        static CONFIG: OnceLock<LoginConfig> = OnceLock::new();

        CONFIG.get_or_init(|| {
                let has_joined_url = std::env::var("SESSION_SERVER_URL")
                        .ok()
                        .map(|url| url.trim().to_owned())
                        .filter(|url| !url.is_empty())
                        .unwrap_or_else(|| MOJANG_HAS_JOINED.to_owned());
                let trust_client = env_flag("TRUST_CLIENT_LOGIN");
                let require_key = env_flag("REQUIRE_LOGIN_KEY");

                if require_key {
                        tracing::info!("REQUIRE_LOGIN_KEY is enabled: logins need a bot-issued key");
                } else if trust_client {
                        tracing::warn!(
                                "TRUST_CLIENT_LOGIN is enabled: logins are NOT verified, anyone can impersonate any player"
                        );
                } else if has_joined_url != MOJANG_HAS_JOINED {
                        tracing::info!(%has_joined_url, "using a custom session server for login");
                }

                LoginConfig {
                        has_joined_url,
                        trust_client,
                        require_key,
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
	#[error("Mojang sessionserver is rate limiting us")]
	SessionserverRateLimited,
	#[error("Unable to construct authentication token: {0}")]
	TokenCreation(#[from] pasetors::errors::Error),
	#[error("Unable to update login analytics: {0}")]
	Database(#[from] sea_orm::error::DbErr),
	#[error("Session server authentication did not succeed")]
	Unauthorized,
	#[error("The token's Mojang login is too old to refresh")]
	RefreshExpired,
	#[error("This login mode requires the `player` UUID query parameter")]
	MissingPlayer,
	#[error("The username is not valid for this login mode")]
	InvalidUsername,
	#[error("{0}")]
	Key(#[from] KeyAuthError),
}

/// How long `/refresh` keeps extending a Mojang login before `/login` is needed again.
const REFRESH_WINDOW: TimeDelta = TimeDelta::days(7);
const TOKEN_TTL: Duration = Duration::from_secs(60 * 60 * 2);
const MOJANG_TIMEOUT: Duration = Duration::from_secs(10);
static LOGIN_WRITES: Semaphore = Semaphore::const_new(8);
/// Each one holds a connection to Mojang besides the client's own.
static MOJANG_CHECKS: Semaphore = Semaphore::const_new(128);
/// Mojang sends no `Retry-After`, so we pick the back-off.
const RATE_LIMITED_RETRY_SECS: &str = "60";

fn refresh_endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("refreshToken")
		.summary("Swap a valid login token for a fresh one")
		.description(
			"Mints a new token without asking Mojang, as long as the bearer token is unexpired \
			 and its `/login` was less than 7 days ago. On 401, call `/login` again.",
		)
		.tag("account")
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
        op.id("login")
                .summary("Log in as a minecraft player")
                .description(
                        "Logs in using Minecraft session server authentication (Mojang by default, \
                         or SESSION_SERVER_URL). With REQUIRE_LOGIN_KEY the player sends the key \
                         from the Discord bot in the X-Plus-Key header. With TRUST_CLIENT_LOGIN \
                         the `player` UUID is trusted without verification.",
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
		let rate_limited = matches!(self, Self::SessionserverRateLimited);
		let mut response = crate::api::error_response(
			match self {
				Self::InvalidUuid(_) => StatusCode::BAD_REQUEST,
				Self::SessionserverAuthentication(_) => StatusCode::INTERNAL_SERVER_ERROR,
				Self::SessionserverRateLimited => StatusCode::SERVICE_UNAVAILABLE,
				Self::TokenCreation(_) => StatusCode::INTERNAL_SERVER_ERROR,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
				Self::Unauthorized | Self::RefreshExpired => StatusCode::UNAUTHORIZED,
				Self::MissingPlayer => StatusCode::BAD_REQUEST,
				Self::InvalidUsername => StatusCode::BAD_REQUEST,
				Self::Key(KeyAuthError::Database(_)) => StatusCode::INTERNAL_SERVER_ERROR,
				Self::Key(_) => StatusCode::UNAUTHORIZED,
			},
			self,
		);
		if rate_limited {
			response
				.headers_mut()
				.insert(RETRY_AFTER, HeaderValue::from_static(RATE_LIMITED_RETRY_SECS));
		}
		response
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
	/// The player's UUID. Used when the backend runs with `REQUIRE_LOGIN_KEY`
	/// or `TRUST_CLIENT_LOGIN`; ignored otherwise.
	player: Option<Uuid>,
	#[serde(flatten)]
	client: ClientQuery,
}

/// What the game reports about itself; launchers and scripts send none of it.
#[derive(Debug, Deserialize, JsonSchema)]
struct ClientQuery {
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
	ApiRouter::new()
		.api_route("/login", post_with(self::endpoint, self::endpoint_doc))
		.api_route(
			"/refresh",
			post_with(self::refresh_endpoint, self::refresh_endpoint_doc),
		)
}

/// Asks a Mojang-compatible session server whether `username` has joined
/// `server_id`, returning the verified player UUID.
async fn verify_has_joined(
        state: &ApiState,
        has_joined_url: &str,
        username: &str,
        server_id: &str,
) -> Result<Uuid, LoginError> {
        let checking = MOJANG_CHECKS.acquire().await;
        let response = state
                .client
                .get(has_joined_url)
                .query(&[("username", username), ("serverId", server_id)])
                .timeout(MOJANG_TIMEOUT)
                .send()
                .await
                .map_err(LoginError::SessionserverAuthentication)?;

        if response.status() == StatusCode::TOO_MANY_REQUESTS {
                return Err(LoginError::SessionserverRateLimited);
        }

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
        drop(checking);

        let parsed: SessionserverLoginSuccess =
                serde_json::from_str(&body).map_err(|_| LoginError::Unauthorized)?;

        Ok(parsed.id)
}

// skip_all: the login key must never end up in the logs
#[tracing::instrument(level = "debug", skip_all)]
async fn endpoint(
        State(state): State<ApiState>,
        ClientCountry(country): ClientCountry,
        LoginKeyHeader(key): LoginKeyHeader,
        Query(query): Query<LoginQuery>,
) -> Result<Json<LoginResponse>, LoginError> {
        let config = login_config();

        let player_uuid = if config.require_key || config.trust_client {
                if !login_key::is_plausible_username(&query.username) {
                        return Err(LoginError::InvalidUsername);
                }
                let player = query.player.ok_or(LoginError::MissingPlayer)?;

                if config.require_key {
                        let key = key.ok_or(KeyAuthError::Missing)?;
                        login_key::authenticate(&state.database, &key, &query.username, player)
                                .await?;
                }

                player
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
	if player.username.as_deref() != Some(query.username.as_str()) {
		entities::prelude::User::set_username(&state.database, player.id, &query.username)
			.await?;
	}

	let token = sign_in(&state, &player, query.client, country, Utc::now()).await?;

	#[cfg(debug_assertions)]
	tracing::debug!(%token, %player.id, "authenticated player");

	Ok(Json(LoginResponse { token }))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn refresh_endpoint(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	AuthTime(authenticated_at): AuthTime,
	ClientCountry(country): ClientCountry,
	Query(client): Query<ClientQuery>,
) -> Result<Json<LoginResponse>, LoginError> {
	if Utc::now() - authenticated_at > REFRESH_WINDOW {
		return Err(LoginError::RefreshExpired);
	}

	let token = sign_in(&state, &player, client, country, authenticated_at).await?;

	Ok(Json(LoginResponse { token }))
}

/// Mints the token and records the login; shared by `/login` and `/refresh`.
async fn sign_in(
	state: &ApiState,
	player: &user::Model,
	client: ClientQuery,
	country: Option<String>,
	authenticated_at: DateTime<Utc>,
) -> Result<String, LoginError> {
	record_first_login(&state.database, player).await?;

	let client_info = ClientInfo {
		client_version: normalize_client_field(client.client_version),
		minecraft_version: normalize_client_field(client.minecraft_version),
		loader: normalize_client_field(client.loader),
		os: normalize_client_field(client.os),
		os_version: normalize_client_field(client.os_version),
		java_version: normalize_client_field(client.java_version),
	};
	// Only the mod reports these, so they are what marks a token as a game client.
	let is_game_client = !client_info.is_empty();

	let token = mint_token(
		state,
		player.minecraft_uuid,
		is_game_client,
		TOKEN_TTL,
		TokenAccess::Player,
		Some(authenticated_at),
	)?;
	tokio::spawn(record_login(state.database.clone(), player.id, client_info, country));

	Ok(token)
}

async fn record_login(
	db: DatabaseConnection,
	player_id: i32,
	client: ClientInfo,
	country: Option<String>,
) {
	let Ok(_permit) = LOGIN_WRITES.acquire().await else {
		return;
	};

	let results = [
		record_monthly_active_login(&db, player_id).await,
		record_daily_login(&db, player_id).await,
		record_client_day(&db, player_id, &client, country.as_deref()).await,
		record_client_info(&db, player_id, client).await,
		match country {
			Some(country) => record_player_geo(&db, player_id, &country).await,
			None => Ok(()),
		},
	];
	for error in results.into_iter().filter_map(Result::err) {
		warn!(player_id, "Unable to update login analytics: {error}");
	}
}

#[cfg(test)]
mod tests {
	use axum::{
		extract::Query,
		http::{StatusCode, Uri, header::RETRY_AFTER},
		response::IntoResponse,
	};

	use super::{LoginError, LoginQuery};

	#[test]
	fn login_query_still_takes_the_client_fields_inline() {
		let uri: Uri = "/login?username=Hypixel&server_id=abc&client_version=1.4.2&os=windows"
			.parse()
			.unwrap();
		let Query(query) = Query::<LoginQuery>::try_from_uri(&uri).unwrap();

		assert_eq!(query.username, "Hypixel");
		assert_eq!(query.client.client_version.as_deref(), Some("1.4.2"));
		assert_eq!(query.client.os.as_deref(), Some("windows"));
		assert_eq!(query.client.loader, None);
	}

	#[test]
	fn mojang_rate_limits_ask_clients_to_back_off() {
		let response = LoginError::SessionserverRateLimited.into_response();

		assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
		assert!(response.headers().contains_key(RETRY_AFTER));
	}
}

