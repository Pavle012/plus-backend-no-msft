use std::{fmt, time::Duration};

use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use chrono::{DateTime, FixedOffset};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};

use crate::{
	api::{
		ApiState,
		support::{
			self, DiscordIdentity, DiscordLinkSource, SupportError, after_discord_unlink,
		},
		v0::account::AuthenticatedPlayer,
	},
	commands::ServeArgs,
	utils::pending_codes::PendingCodes,
};
use entities::{linked_account, prelude::*, sea_orm_active_enums::LinkProvider, user};

const LINK_STATE_TTL: Duration = Duration::from_secs(10 * 60);
const DISCORD_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(crate) struct DiscordOAuth {
	client_id: String,
	client_secret: String,
	redirect_uri: String,
}

impl fmt::Debug for DiscordOAuth {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("DiscordOAuth")
			.field("client_id", &self.client_id)
			.finish_non_exhaustive()
	}
}

impl DiscordOAuth {
	pub(crate) fn from_args(args: &ServeArgs) -> Option<Self> {
		(!args.discord_client_id.is_empty()).then(|| Self {
			client_id: args.discord_client_id.clone(),
			client_secret: args.discord_client_secret.clone(),
			redirect_uri: args.discord_redirect_uri.clone(),
		})
	}

	pub(crate) fn authorize_url(&self, redirect_uri: &str, state: &str) -> String {
		reqwest::Url::parse_with_params(
			"https://discord.com/oauth2/authorize",
			[
				("client_id", self.client_id.as_str()),
				("response_type", "code"),
				("scope", "identify"),
				("redirect_uri", redirect_uri),
				("state", state),
			],
		)
		.expect("static Discord authorize url is valid")
		.into()
	}

	pub(crate) async fn identify(
		&self,
		client: &reqwest::Client,
		code: &str,
		redirect_uri: &str,
	) -> Result<DiscordUser, reqwest::Error> {
		let token: DiscordToken = client
			.post("https://discord.com/api/oauth2/token")
			.timeout(DISCORD_TIMEOUT)
			.basic_auth(&self.client_id, Some(&self.client_secret))
			.form(&[
				("grant_type", "authorization_code"),
				("code", code),
				("redirect_uri", redirect_uri),
			])
			.send()
			.await?
			.error_for_status()?
			.json()
			.await?;

		client
			.get("https://discord.com/api/users/@me")
			.timeout(DISCORD_TIMEOUT)
			.bearer_auth(&token.access_token)
			.send()
			.await?
			.error_for_status()?
			.json()
			.await
	}

	pub(crate) fn client_id(&self) -> &str {
		&self.client_id
	}

	pub(crate) fn client_secret(&self) -> &str {
		&self.client_secret
	}
}

/// Pending OAuth `state` values, each mapped to the user who started the link.
pub(crate) fn new_link_state_cache() -> PendingCodes<i32> {
	PendingCodes::new(LINK_STATE_TTL, 1)
}

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum LinkError {
	#[error("Linking this provider is not configured")]
	NotConfigured,
	#[error("This link request has expired, start linking again")]
	InvalidState,
	#[error("Linking was cancelled")]
	Cancelled,
	#[error("That account is already linked to another player")]
	AlreadyLinked,
	#[error("Unlink your current Discord account first")]
	DiscordAlreadyLinked,
	#[error("Unable to finish linking: {0}")]
	Support(String),
	#[error("Unable to reach the provider: {0}")]
	Provider(#[from] reqwest::Error),
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for LinkError {
	fn into_response(self) -> Response {
		crate::api::error_response(
			match self {
				Self::NotConfigured => StatusCode::SERVICE_UNAVAILABLE,
				Self::InvalidState | Self::Cancelled => StatusCode::BAD_REQUEST,
				Self::AlreadyLinked | Self::DiscordAlreadyLinked => StatusCode::CONFLICT,
				Self::Provider(_) => StatusCode::BAD_GATEWAY,
				Self::Database(_) | Self::Support(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Serialize, JsonSchema)]
struct LinkedAccountInfo {
	provider: LinkProvider,
	provider_user_id: String,
	username: Option<String>,
	linked_at: DateTime<FixedOffset>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct StartLinkResponse {
	/// Open in the player's browser to authorize the link.
	url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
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
pub(crate) struct DiscordUser {
	pub(crate) id: String,
	username: String,
	global_name: Option<String>,
	avatar: Option<String>,
}

impl From<SupportError> for LinkError {
	fn from(error: SupportError) -> Self {
		match error {
			SupportError::Conflict {
				code: "minecraft_taken",
				..
			} => Self::DiscordAlreadyLinked,
			SupportError::Conflict { .. } => Self::AlreadyLinked,
			SupportError::Database(error) => Self::Database(error),
			SupportError::Provider(error) => Self::Provider(error),
			other => Self::Support(other.to_string()),
		}
	}
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listLinkedAccounts")
		.summary("List the caller's linked external accounts")
		.tag("account")
}

fn start_discord_doc(op: TransformOperation) -> TransformOperation {
	op.id("startDiscordLink")
		.summary("Start linking a Discord account")
		.description(
			"Returns a Discord authorization url to open in the player's \
			 browser. Discord redirects back to the callback, which completes \
			 the link. A player who already linked a different Discord account \
			 has to unlink it first.",
		)
		.tag("account")
}

fn discord_callback_doc(op: TransformOperation) -> TransformOperation {
	op.id("discordLinkCallback")
		.summary("Discord OAuth2 redirect target")
		.description("Visited by the player's browser, not called directly.")
		.tag("account")
}

fn unlink_doc(op: TransformOperation) -> TransformOperation {
	op.id("unlinkAccount")
		.summary("Unlink the caller's account for a provider")
		.tag("account")
}

fn unlink_discord_doc(op: TransformOperation) -> TransformOperation {
	op.id("unlinkDiscord")
		.summary("Unlink the caller's Discord account")
		.tag("account")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/links", get_with(self::list, self::list_doc))
		.api_route(
			"/links/discord",
			post_with(self::start_discord, self::start_discord_doc)
				.delete_with(self::unlink_discord, self::unlink_discord_doc),
		)
		.api_route(
			"/links/discord/callback",
			get_with(self::discord_callback, self::discord_callback_doc),
		)
		.api_route("/links/{provider}", delete_with(self::unlink, self::unlink_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn list(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<Vec<LinkedAccountInfo>>, LinkError> {
	let links = LinkedAccount::find()
		.filter(linked_account::Column::UserId.eq(player.id))
		.all(&state.database)
		.await?;

	Ok(Json(
		links
			.into_iter()
			.map(|link| LinkedAccountInfo {
				provider: link.provider,
				provider_user_id: link.provider_user_id,
				username: link.username,
				linked_at: link.linked_at,
			})
			.collect(),
	))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn start_discord(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<StartLinkResponse>, LinkError> {
	let discord = state.discord.as_ref().ok_or(LinkError::NotConfigured)?;

	let link_state = state.link_states.issue(player.id, player.id).await;

	// No `prompt=none`: the consent screen is what stops someone completing a
	// link they were sent, which would tie their Discord to the sender.
	Ok(Json(StartLinkResponse {
		url: discord.authorize_url(&discord.redirect_uri, &link_state),
	}))
}

#[tracing::instrument(level = "debug", skip(state, query))]
async fn discord_callback(
	State(state): State<ApiState>,
	Query(query): Query<CallbackQuery>,
) -> Result<&'static str, LinkError> {
	let discord = state.discord.as_ref().ok_or(LinkError::NotConfigured)?;
	let user_id = state
		.link_states
		.redeem(&query.state)
		.await
		.ok_or(LinkError::InvalidState)?;
	let code = query.code.ok_or(LinkError::Cancelled)?;

	let discord_user = discord
		.identify(&state.client, &code, &discord.redirect_uri)
		.await?;

	let user = User::find_by_id(user_id)
		.one(&state.database)
		.await?
		.ok_or(LinkError::InvalidState)?;
	let identity = DiscordIdentity {
		avatar: DiscordIdentity::avatar_url(&discord_user.id, discord_user.avatar.as_deref()),
		display_name: discord_user
			.global_name
			.unwrap_or_else(|| discord_user.username.clone()),
		username: discord_user.username,
		id: discord_user.id,
	};
	support::link_discord(&state, &user, &identity, DiscordLinkSource::AccountSettings).await?;

	Ok("Your Discord account is now linked. You can close this tab.")
}

#[tracing::instrument(level = "debug", skip(state))]
async fn unlink(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Path(provider): Path<LinkProvider>,
) -> Result<StatusCode, LinkError> {
	remove_link(&state, &player, provider).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn unlink_discord(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<StatusCode, LinkError> {
	remove_link(&state, &player, LinkProvider::Discord).await
}

async fn remove_link(
	state: &ApiState,
	player: &user::Model,
	provider: LinkProvider,
) -> Result<StatusCode, LinkError> {
	if provider == LinkProvider::Discord {
		after_discord_unlink(state, player, None, DiscordLinkSource::Game).await?;
		return Ok(StatusCode::NO_CONTENT);
	}
	LinkedAccount::delete_by_id((player.id, provider))
		.exec(&state.database)
		.await?;

	Ok(StatusCode::NO_CONTENT)
}
