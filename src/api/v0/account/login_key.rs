//! Per-player login keys issued through the Discord bot or the in-game Discord sign-in.
//!
//! A key is registered for a Discord account and a Minecraft name. The player puts it
//! into the mod. At login the key proves the caller is the Discord account's owner, and
//! the first login binds the key to the player's UUID.

use std::sync::OnceLock;

use aide::{
        OperationIo,
        axum::{
                ApiRouter,
                routing::{delete_with, post_with},
        },
        operation::OperationInput,
        transform::TransformOperation,
};
use axum::{
        Json,
        extract::{FromRequestParts, Path, State},
        http::{StatusCode, request::Parts},
        response::IntoResponse,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, SqlErr, Statement, Value};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{api::ApiState, database::DatabaseUserExt};

const LOGIN_KEY_HEADER: &str = "x-plus-key";
const BOT_SECRET_HEADER: &str = "x-bot-secret";
const KEY_PREFIX: &str = "ppk_";

fn header_value(parts: &Parts, name: &str) -> Option<String> {
        parts
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
}

/// The player's login key from the `X-Plus-Key` header, if sent.
pub struct LoginKeyHeader(pub Option<String>);

impl OperationInput for LoginKeyHeader {}

impl<S: Sync> FromRequestParts<S> for LoginKeyHeader {
        type Rejection = std::convert::Infallible;

        async fn from_request_parts(
                parts: &mut Parts,
                _state: &S,
        ) -> Result<Self, Self::Rejection> {
                Ok(Self(header_value(parts, LOGIN_KEY_HEADER)))
        }
}

/// The Discord bot's shared secret from the `X-Bot-Secret` header, if sent.
struct BotSecretHeader(Option<String>);

impl OperationInput for BotSecretHeader {}

impl<S: Sync> FromRequestParts<S> for BotSecretHeader {
        type Rejection = std::convert::Infallible;

        async fn from_request_parts(
                parts: &mut Parts,
                _state: &S,
        ) -> Result<Self, Self::Rejection> {
                Ok(Self(header_value(parts, BOT_SECRET_HEADER)))
        }
}

pub(super) fn sha256_hex(input: &str) -> String {
        Sha256::digest(input.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
}

/// Minecraft-style usernames: 1-32 letters, digits or underscores.
pub(super) fn is_plausible_username(name: &str) -> bool {
        (1..=32).contains(&name.len())
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn bot_secret() -> Option<&'static str> {
        static SECRET: OnceLock<Option<String>> = OnceLock::new();

        SECRET
                .get_or_init(|| {
                        std::env::var("BOT_API_SECRET")
                                .ok()
                                .map(|secret| secret.trim().to_owned())
                                .filter(|secret| !secret.is_empty())
                })
                .as_deref()
}

fn statement(sql: &str, values: Vec<Value>) -> Statement {
        Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn is_unique_violation(err: &DbErr) -> bool {
        matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)))
}

// ---------------------------------------------------------------------------
// Login-time check, used by /account/login
// ---------------------------------------------------------------------------

#[derive(thiserror::Error, Debug)]
pub enum KeyAuthError {
        #[error("A login key is required, sign in with Discord from the game")]
        Missing,
        #[error("Invalid login key")]
        Invalid,
        #[error("This key is registered to a different player name")]
        NameMismatch,
        #[error("This key is bound to a different player, sign in with Discord again to rebind")]
        PlayerMismatch,
        #[error("This player is already registered to another Discord account")]
        PlayerTaken,
        #[error("Unable to query database: {0}")]
        Database(#[from] DbErr),
}

/// Checks that `key` is valid for `username`, binding it to `player` on first use.
pub(super) async fn authenticate(
        db: &DatabaseConnection,
        key: &str,
        username: &str,
        player: Uuid,
) -> Result<(), KeyAuthError> {
        let row = db
                .query_one(statement(
                        "SELECT id, username, user_id FROM login_key WHERE key_hash = $1",
                        vec![Value::from(sha256_hex(key))],
                ))
                .await?
                .ok_or(KeyAuthError::Invalid)?;

        let key_id: i32 = row.try_get("", "id")?;
        let registered: String = row.try_get("", "username")?;
        let bound: Option<i32> = row.try_get("", "user_id")?;

        if !registered.eq_ignore_ascii_case(username) {
                return Err(KeyAuthError::NameMismatch);
        }

        let user = entities::prelude::User::get_or_create(db, player).await?;

        match bound {
                Some(user_id) if user_id == user.id => {}
                Some(_) => return Err(KeyAuthError::PlayerMismatch),
                None => bind(db, key_id, user.id).await?,
        }

        // Only informational, a failure here must not block the login
        let _ = db
                .execute(statement(
                        "UPDATE login_key SET last_login_at = now() WHERE id = $1",
                        vec![Value::from(key_id)],
                ))
                .await;

        Ok(())
}

async fn bind(db: &DatabaseConnection, key_id: i32, user_id: i32) -> Result<(), KeyAuthError> {
        let result = db
                .execute(statement(
                        "UPDATE login_key SET user_id = $1 WHERE id = $2 AND user_id IS NULL",
                        vec![Value::from(user_id), Value::from(key_id)],
                ))
                .await;

        match result {
                Ok(done) if done.rows_affected() == 1 => Ok(()),
                Ok(_) => {
                        // Bound by a concurrent login, fine only if it was this same player
                        let row = db
                                .query_one(statement(
                                        "SELECT user_id FROM login_key WHERE id = $1",
                                        vec![Value::from(key_id)],
                                ))
                                .await?;
                        let bound = row
                                .map(|row| row.try_get::<Option<i32>>("", "user_id"))
                                .transpose()?
                                .flatten();

                        if bound == Some(user_id) {
                                Ok(())
                        } else {
                                Err(KeyAuthError::PlayerMismatch)
                        }
                }
                Err(err) if is_unique_violation(&err) => Err(KeyAuthError::PlayerTaken),
                Err(err) => Err(err.into()),
        }
}

// ---------------------------------------------------------------------------
// Issuing keys, shared by the bot endpoint and the Discord sign-in
// ---------------------------------------------------------------------------

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum BotError {
        #[error("The bot API is not configured (BOT_API_SECRET is unset)")]
        NotConfigured,
        #[error("Invalid bot secret")]
        Unauthorized,
        #[error("The Minecraft name must be 1-32 letters, digits or underscores")]
        InvalidUsername,
        #[error("The Discord id must be a numeric snowflake")]
        InvalidDiscordId,
        #[error("That Minecraft name is already registered to another Discord account")]
        NameTaken,
        #[error("Unable to query database: {0}")]
        Database(#[from] DbErr),
}

impl IntoResponse for BotError {
        fn into_response(self) -> axum::response::Response {
                crate::api::error_response(
                        match self {
                                Self::NotConfigured => StatusCode::SERVICE_UNAVAILABLE,
                                Self::Unauthorized => StatusCode::UNAUTHORIZED,
                                Self::InvalidUsername | Self::InvalidDiscordId => StatusCode::BAD_REQUEST,
                                Self::NameTaken => StatusCode::CONFLICT,
                                Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
                        },
                        self,
                )
        }
}

const UPSERT_KEY: &str = "INSERT INTO login_key \
        (discord_id, discord_name, username, username_lower, key_hash) \
        VALUES ($1, $2, $3, $4, $5) \
        ON CONFLICT (discord_id) DO UPDATE SET \
                discord_name = EXCLUDED.discord_name, \
                username = EXCLUDED.username, \
                username_lower = EXCLUDED.username_lower, \
                key_hash = EXCLUDED.key_hash, \
                user_id = NULL, \
                created_at = now(), \
                last_login_at = NULL";

/// Registers `username` for the Discord account and returns a fresh login key.
/// Calling it again for the same Discord account replaces its key and name and
/// clears the player binding.
pub(super) async fn issue_key(
        db: &DatabaseConnection,
        discord_id: &str,
        discord_name: Option<String>,
        username: &str,
) -> Result<String, BotError> {
        let username = username.trim();
        if !is_plausible_username(username) {
                return Err(BotError::InvalidUsername);
        }

        let discord_id = discord_id.trim();
        if !(1..=24).contains(&discord_id.len())
                || !discord_id.bytes().all(|byte| byte.is_ascii_digit())
        {
                return Err(BotError::InvalidDiscordId);
        }

        let discord_name = discord_name.map(|name| name.chars().take(64).collect::<String>());

        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let key = format!("{KEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));

        let values: Vec<Value> = vec![
                Value::from(discord_id.to_owned()),
                Value::from(discord_name),
                Value::from(username.to_owned()),
                Value::from(username.to_ascii_lowercase()),
                Value::from(sha256_hex(&key)),
        ];

        match db.execute(statement(UPSERT_KEY, values)).await {
                Ok(_) => Ok(key),
                // The Discord id conflict is handled by the upsert, so this is the name
                Err(err) if is_unique_violation(&err) => Err(BotError::NameTaken),
                Err(err) => Err(err.into()),
        }
}

// ---------------------------------------------------------------------------
// Bot-facing endpoints
// ---------------------------------------------------------------------------

fn check_bot_secret(provided: Option<&str>) -> Result<(), BotError> {
        let expected = bot_secret().ok_or(BotError::NotConfigured)?;

        // Comparing digests keeps the comparison from depending on how much of the
        // secret matched.
        match provided {
                Some(provided)
                        if Sha256::digest(provided.as_bytes())
                                == Sha256::digest(expected.as_bytes()) =>
                {
                        Ok(())
                }
                _ => Err(BotError::Unauthorized),
        }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RegisterRequest {
        /// The Discord user id (snowflake) of the person the key is for
        #[schemars(example = &"123456789012345678")]
        discord_id: String,
        /// The Discord display name, kept only for admin reference
        discord_name: Option<String>,
        /// The Minecraft name the player uses in game
        #[schemars(example = &"Pavle")]
        username: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RegisterResponse {
        /// The login key, shown only now, it cannot be recovered later
        key: String,
        username: String,
}

fn register_doc(op: TransformOperation) -> TransformOperation {
        op.id("registerLoginKey")
                .summary("Issue a login key for a Discord account (bot only)")
                .description(
                        "Registers the Minecraft name for the Discord account and returns a new \
                         key. Calling it again for the same Discord account replaces the key and \
                         name and clears the player binding. Requires the X-Bot-Secret header.",
                )
                .tag("account")
}

fn revoke_doc(op: TransformOperation) -> TransformOperation {
        op.id("revokeLoginKey")
                .summary("Revoke a Discord account's login key (bot only)")
                .tag("account")
}

pub(super) fn router() -> ApiRouter<ApiState> {
        ApiRouter::new()
                .api_route("/login-keys", post_with(self::register, self::register_doc))
                .api_route(
                        "/login-keys/{discord_id}",
                        delete_with(self::revoke, self::revoke_doc),
                )
}

#[tracing::instrument(level = "debug", skip_all)]
async fn register(
        State(state): State<ApiState>,
        BotSecretHeader(secret): BotSecretHeader,
        Json(body): Json<RegisterRequest>,
) -> Result<Json<RegisterResponse>, BotError> {
        check_bot_secret(secret.as_deref())?;

        let username = body.username.trim().to_owned();
        let key = issue_key(&state.database, &body.discord_id, body.discord_name, &username).await?;

        Ok(Json(RegisterResponse { key, username }))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn revoke(
        State(state): State<ApiState>,
        BotSecretHeader(secret): BotSecretHeader,
        Path(discord_id): Path<String>,
) -> Result<StatusCode, BotError> {
        check_bot_secret(secret.as_deref())?;

        state
                .database
                .execute(statement(
                        "DELETE FROM login_key WHERE discord_id = $1",
                        vec![Value::from(discord_id)],
                ))
                .await?;

        Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
        use super::{is_plausible_username, sha256_hex};

        #[test]
        fn accepts_only_minecraft_style_usernames() {
                for good in ["Pavle", "a", "Some_Name_12", "A23456789012345678901234567890_2"] {
                        assert!(is_plausible_username(good), "{good:?} should be accepted");
                }

                for bad in ["", "has space", "bad-name", "ünï", "A234567890123456789012345678901_2_"] {
                        assert!(!is_plausible_username(bad), "{bad:?} should be rejected");
                }
        }

        #[test]
        fn hashes_keys_as_lowercase_sha256_hex() {
                assert_eq!(
                        sha256_hex("abc"),
                        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                );
        }
}
