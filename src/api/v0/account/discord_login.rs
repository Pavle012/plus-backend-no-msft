//! "Sign in with Discord" for the mod.
//!
//! The mod starts a sign-in with the player's in-game name and opens the returned Discord
//! authorize URL in the browser. Discord redirects back to the callback, which issues a
//! login key. The mod polls with a secret poll token (never sent through the browser) and
//! receives the key exactly once.

use std::{sync::OnceLock, time::Duration};

use aide::{
        OperationIo,
        axum::{ApiRouter, routing::post_with},
        transform::TransformOperation,
};
use axum::{
        Json,
        extract::{Query, State},
        http::StatusCode,
        response::{Html, IntoResponse},
        routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use moka::future::Cache;
use rand::RngCore;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::login_key::{self, BotError};
use crate::api::ApiState;

const PENDING_TTL: Duration = Duration::from_secs(10 * 60);
const PENDING_CAPACITY: u64 = 10_000;
const DISCORD_TIMEOUT: Duration = Duration::from_secs(10);

/// Discord application used for sign-in, from the environment. Sign-in is disabled
/// unless the client id and secret are set.
struct DiscordLoginConfig {
        client_id: String,
        client_secret: String,
        /// When set, only members of this Discord server can sign in.
        guild_id: Option<String>,
}

impl DiscordLoginConfig {
        fn scope(&self) -> &'static str {
                if self.guild_id.is_some() {
                        "identify guilds"
                } else {
                        "identify"
                }
        }
}

fn config() -> Option<&'static DiscordLoginConfig> {
        static CONFIG: OnceLock<Option<DiscordLoginConfig>> = OnceLock::new();

        CONFIG
                .get_or_init(|| {
                        let get = |name: &str| {
                                std::env::var(name)
                                        .ok()
                                        .map(|value| value.trim().to_owned())
                                        .filter(|value| !value.is_empty())
                        };

                        Some(DiscordLoginConfig {
                                client_id: get("DISCORD_LOGIN_CLIENT_ID")?,
                                client_secret: get("DISCORD_LOGIN_CLIENT_SECRET")?,
                                guild_id: get("DISCORD_LOGIN_GUILD_ID"),
                        })
                })
                .as_ref()
}

fn redirect_uri(state: &ApiState) -> String {
        format!(
                "{}/account/discord-login/callback",
                state.oidc_issuer.trim_end_matches('/')
        )
}

#[derive(Clone)]
enum Outcome {
        Waiting,
        Done { key: String },
        Failed(String),
}

#[derive(Clone)]
struct Pending {
        username: String,
        /// SHA-256 of the poll token, which only the mod that started the sign-in knows
        poll_hash: String,
        outcome: Outcome,
}

/// Sign-ins in progress, keyed by the OAuth `state` value.
fn pending() -> &'static Cache<String, Pending> {
        static CACHE: OnceLock<Cache<String, Pending>> = OnceLock::new();

        CACHE.get_or_init(|| {
                Cache::builder()
                        .time_to_live(PENDING_TTL)
                        .max_capacity(PENDING_CAPACITY)
                        .build()
        })
}

fn random_token() -> String {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        URL_SAFE_NO_PAD.encode(bytes)
}

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum FlowError {
        #[error("Discord sign-in is not configured on this server")]
        NotConfigured,
        #[error("The Minecraft name must be 1-32 letters, digits or underscores")]
        InvalidUsername,
}

impl IntoResponse for FlowError {
        fn into_response(self) -> axum::response::Response {
                crate::api::error_response(
                        match self {
                                Self::NotConfigured => StatusCode::SERVICE_UNAVAILABLE,
                                Self::InvalidUsername => StatusCode::BAD_REQUEST,
                        },
                        self,
                )
        }
}

pub(super) fn router() -> ApiRouter<ApiState> {
        ApiRouter::new()
                .api_route("/discord-login", post_with(self::start, self::start_doc))
                .api_route("/discord-login/poll", post_with(self::poll, self::poll_doc))
                .route("/discord-login/callback", get(self::callback))
}

// ---------------------------------------------------------------------------
// Start
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
struct StartRequest {
        /// The player's in-game name
        #[schemars(example = &"Pavle")]
        username: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct StartResponse {
        /// Open in the player's browser to sign in with Discord
        url: String,
        /// Identifies this sign-in, sent back when polling
        state: String,
        /// Secret that proves who is polling, never put it in a URL
        poll_token: String,
        /// Seconds until the sign-in expires
        expires_in: u64,
}

fn start_doc(op: TransformOperation) -> TransformOperation {
        op.id("startDiscordLogin")
                .summary("Start signing in with Discord")
                .description(
                        "Returns a Discord authorization url to open in the browser. Poll \
                         /account/discord-login/poll with the returned state and poll token to \
                         receive the login key once the player has approved.",
                )
                .tag("account")
}

#[tracing::instrument(level = "debug", skip_all)]
async fn start(
        State(state): State<ApiState>,
        Json(body): Json<StartRequest>,
) -> Result<Json<StartResponse>, FlowError> {
        let config = config().ok_or(FlowError::NotConfigured)?;

        let username = body.username.trim().to_owned();
        if !login_key::is_plausible_username(&username) {
                return Err(FlowError::InvalidUsername);
        }

        let flow_state = random_token();
        let poll_token = random_token();

        pending()
                .insert(
                        flow_state.clone(),
                        Pending {
                                username,
                                poll_hash: login_key::sha256_hex(&poll_token),
                                outcome: Outcome::Waiting,
                        },
                )
                .await;

        // No `prompt=none`: the consent screen is what stops someone completing a
        // sign-in they were sent.
        let redirect = redirect_uri(&state);
        let url = reqwest::Url::parse_with_params(
                "https://discord.com/oauth2/authorize",
                [
                        ("client_id", config.client_id.as_str()),
                        ("response_type", "code"),
                        ("scope", config.scope()),
                        ("redirect_uri", redirect.as_str()),
                        ("state", flow_state.as_str()),
                ],
        )
        .expect("static Discord authorize url is valid");

        Ok(Json(StartResponse {
                url: url.into(),
                state: flow_state,
                poll_token,
                expires_in: PENDING_TTL.as_secs(),
        }))
}

// ---------------------------------------------------------------------------
// Callback (visited by the browser)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct CallbackQuery {
        /// Absent when the player declined on Discord's consent screen.
        code: Option<String>,
        state: String,
}

#[derive(Deserialize)]
struct DiscordToken {
        access_token: String,
}

#[derive(Deserialize)]
struct DiscordUser {
        id: String,
        username: String,
        global_name: Option<String>,
}

#[derive(Deserialize)]
struct DiscordGuild {
        id: String,
}

struct DiscordIdentity {
        id: String,
        display_name: String,
        /// False when a required Discord server is configured and the user is not in it
        allowed: bool,
}

async fn discord_identity(
        state: &ApiState,
        config: &DiscordLoginConfig,
        code: &str,
        redirect: &str,
) -> Result<DiscordIdentity, reqwest::Error> {
        let token: DiscordToken = state
                .client
                .post("https://discord.com/api/oauth2/token")
                .timeout(DISCORD_TIMEOUT)
                .basic_auth(&config.client_id, Some(&config.client_secret))
                .form(&[
                        ("grant_type", "authorization_code"),
                        ("code", code),
                        ("redirect_uri", redirect),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;

        let user: DiscordUser = state
                .client
                .get("https://discord.com/api/users/@me")
                .timeout(DISCORD_TIMEOUT)
                .bearer_auth(&token.access_token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;

        let allowed = match &config.guild_id {
                None => true,
                Some(guild_id) => {
                        let guilds: Vec<DiscordGuild> = state
                                .client
                                .get("https://discord.com/api/users/@me/guilds")
                                .timeout(DISCORD_TIMEOUT)
                                .bearer_auth(&token.access_token)
                                .send()
                                .await?
                                .error_for_status()?
                                .json()
                                .await?;

                        guilds.iter().any(|guild| &guild.id == guild_id)
                }
        };

        Ok(DiscordIdentity {
                id: user.id,
                display_name: user.global_name.unwrap_or(user.username),
                allowed,
        })
}

/// Finishes a sign-in, returning the new login key or a message fit to show the player.
async fn complete(
        state: &ApiState,
        config: &DiscordLoginConfig,
        username: &str,
        code: &str,
) -> Result<String, String> {
        let redirect = redirect_uri(state);

        let identity = discord_identity(state, config, code, &redirect)
                .await
                .map_err(|err| {
                        tracing::warn!(%err, "Discord sign-in failed");
                        "Couldn't complete the sign-in with Discord, please try again.".to_owned()
                })?;

        if !identity.allowed {
                return Err("You need to be a member of the Discord server to sign in.".to_owned());
        }

        login_key::issue_key(
                &state.database,
                &identity.id,
                Some(identity.display_name),
                username,
        )
        .await
        .map_err(|err| match err {
                BotError::Database(err) => {
                        tracing::error!(%err, "Unable to issue a login key");
                        "Something went wrong on the server, please try again.".to_owned()
                }
                other => other.to_string(),
        })
}

fn escape_html(text: &str) -> String {
        text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
}

fn page(status: StatusCode, heading: &str, message: &str) -> (StatusCode, Html<String>) {
        let body = format!(
                "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
                 <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
                 <title>PolyPlus sign-in</title>\
                 <style>body{{font-family:system-ui,sans-serif;background:#14161a;color:#e8eaed;\
                 display:flex;min-height:100vh;align-items:center;justify-content:center;margin:0}}\
                 main{{max-width:28rem;padding:2rem;text-align:center}}\
                 h1{{font-size:1.4rem}}p{{color:#aab0b8;line-height:1.5}}</style>\
                 </head><body><main><h1>{}</h1><p>{}</p></main></body></html>",
                escape_html(heading),
                escape_html(message),
        );

        (status, Html(body))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn callback(
        State(state): State<ApiState>,
        Query(query): Query<CallbackQuery>,
) -> (StatusCode, Html<String>) {
        let Some(config) = config() else {
                return page(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Sign-in unavailable",
                        "Discord sign-in is not configured on this server.",
                );
        };

        let Some(entry) = pending().get(&query.state).await else {
                return page(
                        StatusCode::BAD_REQUEST,
                        "Link expired",
                        "This sign-in link has expired. Start the sign-in again from the game.",
                );
        };

        if !matches!(entry.outcome, Outcome::Waiting) {
                return page(
                        StatusCode::BAD_REQUEST,
                        "Link already used",
                        "This sign-in link was already used. Start the sign-in again from the game.",
                );
        }

        let result = match query.code.as_deref() {
                Some(code) => complete(&state, config, &entry.username, code).await,
                None => Err("Sign-in was cancelled.".to_owned()),
        };

        match result {
                Ok(key) => {
                        let username = entry.username.clone();
                        pending()
                                .insert(
                                        query.state,
                                        Pending {
                                                outcome: Outcome::Done { key },
                                                ..entry
                                        },
                                )
                                .await;

                        page(
                                StatusCode::OK,
                                "You're signed in",
                                &format!(
                                        "{username} is now signed in. You can close this tab and return to the game."
                                ),
                        )
                }
                Err(message) => {
                        let shown = message.clone();
                        pending()
                                .insert(
                                        query.state,
                                        Pending {
                                                outcome: Outcome::Failed(message),
                                                ..entry
                                        },
                                )
                                .await;

                        page(StatusCode::BAD_REQUEST, "Sign-in failed", &shown)
                }
        }
}

// ---------------------------------------------------------------------------
// Poll (called by the mod)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
struct PollRequest {
        state: String,
        poll_token: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PollStatus {
        Waiting,
        Done,
        Failed,
        Expired,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PollResponse {
        status: PollStatus,
        /// The login key, only present once and only when `status` is `done`
        #[serde(skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        /// Why the sign-in failed, only present when `status` is `failed`
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
}

impl PollResponse {
        fn bare(status: PollStatus) -> Json<Self> {
                Json(Self {
                        status,
                        key: None,
                        username: None,
                        error: None,
                })
        }
}

fn poll_doc(op: TransformOperation) -> TransformOperation {
        op.id("pollDiscordLogin")
                .summary("Poll a Discord sign-in")
                .description(
                        "Returns `waiting` until the player has approved in the browser, then \
                         `done` with the login key (once) or `failed` with a message. Unknown, \
                         expired and wrongly authenticated sign-ins all read as `expired`.",
                )
                .tag("account")
}

#[tracing::instrument(level = "debug", skip_all)]
async fn poll(Json(body): Json<PollRequest>) -> Json<PollResponse> {
        let cache = pending();

        let Some(entry) = cache.get(&body.state).await else {
                return PollResponse::bare(PollStatus::Expired);
        };

        if login_key::sha256_hex(&body.poll_token) != entry.poll_hash {
                return PollResponse::bare(PollStatus::Expired);
        }

        match entry.outcome {
                Outcome::Waiting => PollResponse::bare(PollStatus::Waiting),
                Outcome::Done { key } => {
                        // The key is handed out once
                        cache.invalidate(&body.state).await;
                        Json(PollResponse {
                                status: PollStatus::Done,
                                key: Some(key),
                                username: Some(entry.username),
                                error: None,
                        })
                }
                Outcome::Failed(message) => {
                        cache.invalidate(&body.state).await;
                        Json(PollResponse {
                                status: PollStatus::Failed,
                                key: None,
                                username: None,
                                error: Some(message),
                        })
                }
        }
}

#[cfg(test)]
mod tests {
        use super::escape_html;

        #[test]
        fn escapes_html_special_characters() {
                assert_eq!(
                        escape_html("<b>\"a\" & b</b>"),
                        "&lt;b&gt;&quot;a&quot; &amp; b&lt;/b&gt;"
                );
        }
}
