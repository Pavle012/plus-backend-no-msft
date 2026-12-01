//! Discord sign-in for the admin dashboard.

use std::time::Duration;

use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{FromRequestParts, Query, State},
	http::{HeaderValue, StatusCode, header, request::Parts},
	response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore as _;
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
	api::{
		ApiState, permissions,
		rate_limit::ClientAddress,
		v0::account::{SESSION_COOKIE, TokenAccess, mint_token},
	},
	database::DatabaseUserExt,
};

const SESSION_TTL: Duration = Duration::from_secs(60 * 60 * 12);

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum DashboardError {
	#[error("Sign-in is only accepted from the admin dashboard")]
	WrongOrigin,
	#[error("Discord sign-in is not configured on this server")]
	NotConfigured,
	#[error("The dashboard OAuth callback must use this dashboard's origin")]
	InvalidRedirect,
	#[error("This Discord sign-in link has expired or was already used")]
	InvalidState,
	#[error("Discord sign-in was cancelled")]
	Cancelled,
	#[error("This Discord account is not bound to a player")]
	UnboundAccount,
	#[error("Your account has no dashboard permissions")]
	NoPermissions,
	#[error("Your account is blacklisted")]
	Blacklisted,
	#[error("Too many sign-in attempts, try again in a minute")]
	RateLimited,
	#[error("Unable to reach Discord: {0}")]
	Discord(#[from] reqwest::Error),
	#[error("Unable to construct session token: {0}")]
	Token(#[from] pasetors::errors::Error),
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for DashboardError {
	fn into_response(self) -> Response {
		crate::api::error_response(
			match self {
				Self::WrongOrigin
				| Self::InvalidRedirect
				| Self::NoPermissions
				| Self::Blacklisted => StatusCode::FORBIDDEN,
				Self::Cancelled | Self::UnboundAccount => StatusCode::UNAUTHORIZED,
				Self::InvalidState => StatusCode::BAD_REQUEST,
				Self::NotConfigured => StatusCode::SERVICE_UNAVAILABLE,
				Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
				Self::Discord(_) => StatusCode::BAD_GATEWAY,
				Self::Token(_) | Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

/// Requests from a page other than the configured dashboard must not start or
/// clear its session.
struct DashboardOrigin(HeaderValue);

impl aide::OperationInput for DashboardOrigin {}

impl FromRequestParts<ApiState> for DashboardOrigin {
	type Rejection = DashboardError;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState,
	) -> Result<Self, Self::Rejection> {
		let origin = parts
			.headers
			.get(http::header::ORIGIN)
			.filter(|origin| state.dashboard_origins.contains(origin))
			.ok_or(DashboardError::WrongOrigin)?;
		Ok(Self(origin.clone()))
	}
}

#[derive(Debug, Serialize, JsonSchema)]
struct DiscordStartResponse {
	/// Open in the browser to sign in.
	url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DiscordCallbackQuery {
	code: Option<String>,
	state: String,
	#[serde(default)]
	error: Option<String>,
}

fn start_doc(op: TransformOperation) -> TransformOperation {
	op.id("startDashboardDiscordLogin")
		.summary("Start Discord sign-in to the admin dashboard")
		.description(
			"Returns a Discord authorization URL. The Discord account must already \
			 be bound to a player who has dashboard permissions.",
		)
		.tag("dashboard")
}

fn callback_doc(op: TransformOperation) -> TransformOperation {
	op.id("dashboardDiscordCallback")
		.summary("Complete Discord sign-in to the admin dashboard")
		.description("Discord redirects the browser here after authorization.")
		.tag("dashboard")
}

fn logout_doc(op: TransformOperation) -> TransformOperation {
	op.id("dashboardLogout")
		.summary("Sign out of the admin dashboard")
		.tag("dashboard")
}

fn redirect_origin_matches(origin: &str, redirect_uri: &str) -> bool {
	reqwest::Url::parse(redirect_uri)
		.ok()
		.is_some_and(|url| url.origin().ascii_serialization() == origin)
}

pub(super) fn router() -> ApiRouter<ApiState> {
	let router = ApiRouter::new()
		.api_route(
			"/dashboard/discord/start",
			post_with(self::start_discord, self::start_doc),
		)
		.api_route(
			"/dashboard/discord/callback",
			get_with(self::discord_callback, self::callback_doc),
		)
		.api_route(
			"/dashboard/logout",
			post_with(self::logout, self::logout_doc),
		);

	#[cfg(debug_assertions)]
	let router = router.api_route(
		"/dashboard/dev-login",
		post_with(dev::dev_login, |op| {
			op.id("dashboardDevLogin")
				.summary("Debug builds only: sign in as any player")
				.tag("dashboard")
		}),
	);

	router
}

fn session_cookie(token: &str, max_age: Duration) -> HeaderValue {
	HeaderValue::from_str(&format!(
		"{SESSION_COOKIE}={token}; Max-Age={}; Path=/; HttpOnly; Secure; SameSite=Strict",
		max_age.as_secs()
	))
	.expect("paseto tokens are header safe")
}

/// Signs in a known player only when they still hold a dashboard role.
async fn start_session(state: &ApiState, uuid: Uuid) -> Result<String, DashboardError> {
	let player = entities::prelude::User::get_or_create(&state.database, uuid).await?;
	if player.blacklisted {
		return Err(DashboardError::Blacklisted);
	}

	let roles = permissions::roles_of(&state.database, player.id).await?;
	if permissions::union(&roles) == 0 {
		return Err(DashboardError::NoPermissions);
	}

	tracing::info!(%uuid, "Signed in to the dashboard with Discord");
	Ok(mint_token(
		state,
		uuid,
		false,
		SESSION_TTL,
		TokenAccess::Dashboard,
	)?)
}

#[tracing::instrument(level = "debug", skip(state, origin))]
async fn start_discord(
	State(state): State<ApiState>,
	origin: DashboardOrigin,
	ClientAddress(address): ClientAddress,
) -> Result<Json<DiscordStartResponse>, DashboardError> {
	if let Some(address) = address
		&& state
			.dashboard_login_limit
			.check(crate::api::rate_limit::address_key(address))
			.await
			.is_some()
	{
		return Err(DashboardError::RateLimited);
	}

	let discord = state
		.discord
		.as_ref()
		.ok_or(DashboardError::NotConfigured)?;
	let redirect_uri = state
		.dashboard_discord_redirect_uri
		.as_deref()
		.ok_or(DashboardError::NotConfigured)?;
	let origin = origin.0.to_str().map_err(|_| DashboardError::WrongOrigin)?;
	if !redirect_origin_matches(origin, redirect_uri) {
		return Err(DashboardError::InvalidRedirect);
	}

	let mut bytes = [0u8; 32];
	rand::rng().fill_bytes(&mut bytes);
	let oauth_state = URL_SAFE_NO_PAD.encode(bytes);
	state
		.dashboard_discord_states
		.insert(oauth_state.clone(), ())
		.await;

	Ok(Json(DiscordStartResponse {
		url: discord.authorize_url(redirect_uri, &oauth_state),
	}))
}

#[tracing::instrument(level = "debug", skip(state, query))]
async fn discord_callback(
	State(state): State<ApiState>,
	Query(query): Query<DiscordCallbackQuery>,
) -> Result<Response, DashboardError> {
	if state
		.dashboard_discord_states
		.remove(&query.state)
		.await
		.is_none()
	{
		return Err(DashboardError::InvalidState);
	}
	if query.error.is_some() {
		return Err(DashboardError::Cancelled);
	}
	let code = query.code.ok_or(DashboardError::Cancelled)?;
	let discord = state
		.discord
		.as_ref()
		.ok_or(DashboardError::NotConfigured)?;
	let redirect_uri = state
		.dashboard_discord_redirect_uri
		.as_deref()
		.ok_or(DashboardError::NotConfigured)?;
	let identity = discord.identify(&state.client, &code, redirect_uri).await?;

	let row = state
		.database
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"SELECT u.minecraft_uuid \
			 FROM login_key lk \
			 INNER JOIN \"user\" u ON u.id = lk.user_id \
			 WHERE lk.discord_id = $1 AND lk.user_id IS NOT NULL",
			vec![Value::from(identity.id)],
		))
		.await?
		.ok_or(DashboardError::UnboundAccount)?;
	let uuid: Uuid = row.try_get("", "minecraft_uuid")?;
	let token = start_session(&state, uuid).await?;

	Ok((
		StatusCode::SEE_OTHER,
		[
			(header::LOCATION, HeaderValue::from_static("/")),
			(header::SET_COOKIE, session_cookie(&token, SESSION_TTL)),
		],
	)
		.into_response())
}

#[tracing::instrument(level = "debug", skip(_origin))]
async fn logout(_origin: DashboardOrigin) -> Response {
	(
		StatusCode::NO_CONTENT,
		[(header::SET_COOKIE, session_cookie("", Duration::ZERO))],
	)
		.into_response()
}

/// Debug builds only: lets local seed scripts and a local dashboard sign in
/// without Discord.
#[cfg(debug_assertions)]
mod dev {
	use super::*;

	/// The socket's own peer address, which no forwarding header can change.
	pub(super) struct Peer(std::net::SocketAddr);

	impl aide::OperationInput for Peer {}

	impl FromRequestParts<ApiState> for Peer {
		type Rejection = DashboardError;

		async fn from_request_parts(
			parts: &mut Parts,
			_state: &ApiState,
		) -> Result<Self, Self::Rejection> {
			parts
				.extensions
				.get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
				.map(|info| Self(info.0))
				.ok_or(DashboardError::WrongOrigin)
		}
	}

	#[cfg(test)]
	mod tests {
		use super::redirect_origin_matches;

		#[test]
		fn dashboard_callback_must_use_the_same_origin() {
			assert!(redirect_origin_matches(
				"https://admin.example.test:8443",
				"https://admin.example.test:8443/api/v1/dashboard/discord/callback",
			));
			assert!(!redirect_origin_matches(
				"https://admin.example.test",
				"https://admin.example.test:8443/api/v1/dashboard/discord/callback",
			));
			assert!(!redirect_origin_matches(
				"https://admin.example.test",
				"https://attacker.example.test/api/v1/dashboard/discord/callback",
			));
			assert!(!redirect_origin_matches(
				"https://admin.example.test",
				"not a url",
			));
		}
	}

	#[derive(Debug, Deserialize, JsonSchema)]
	pub(super) struct DevLoginRequest {
		player: Uuid,
		/// Mint a plain player token, as `/login` gives the game, to test that
		/// those never carry permissions.
		#[serde(default)]
		game: bool,
	}

	#[tracing::instrument(level = "debug", skip(state))]
	pub(super) async fn dev_login(
		State(state): State<ApiState>,
		Peer(peer): Peer,
		Json(body): Json<DevLoginRequest>,
	) -> Result<Response, DashboardError> {
		if !peer.ip().to_canonical().is_loopback() {
			return Err(DashboardError::WrongOrigin);
		}
		let token = if body.game {
			mint_token(&state, body.player, true, SESSION_TTL, TokenAccess::Player)?
		} else {
			start_session(&state, body.player).await?
		};

		Ok((
			[(header::SET_COOKIE, session_cookie(&token, SESSION_TTL))],
			Json(serde_json::json!({ "token": token })),
		)
			.into_response())
	}
}
