use std::{net::IpAddr, sync::LazyLock, time::Duration};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::State,
	http::{StatusCode, header},
	response::{IntoResponse, Response}
};
use chrono::Utc;
use entities::oauth_clients;
use reqwest::Url;
use schemars::JsonSchema;
use sea_orm::{ActiveModelTrait, Set};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{OauthError, SCOPE, SECRET_PREFIX, hashed, secret, usable_redirect};
use crate::api::{
	ApiState,
	lockouts::LockoutLog,
	rate_limit::{ClientAddress, RateLimiter, address_key}
};

const MAX_REDIRECTS: usize = 10;
const MAX_URI_LEN: usize = 2000;
const MAX_NAME_CHARS: usize = 100;
const MAX_FIELD_CHARS: usize = 200;
const DEFAULT_NAME: &str = "MCP client";
const NONE: &str = "none";
const SECRET_POST: &str = "client_secret_post";
const SECRET_BASIC: &str = "client_secret_basic";
const GRANT_TYPES: &[&str] = &["authorization_code", "refresh_token"];
const REGISTRATIONS_PER_HOUR: u32 = 20;

static LIMIT: LazyLock<RateLimiter<IpAddr>> = LazyLock::new(|| {
	RateLimiter::new(
		"oauth_register",
		REGISTRATIONS_PER_HOUR,
		Duration::from_secs(60 * 60),
		LockoutLog::default()
	)
});

#[derive(Debug, Deserialize, JsonSchema)]
pub(in crate::api) struct Registration {
	#[serde(default)]
	redirect_uris: Vec<String>,
	client_name: Option<String>,
	client_uri: Option<String>,
	token_endpoint_auth_method: Option<String>,
	grant_types: Option<Vec<String>>,
	response_types: Option<Vec<String>>,
	software_id: Option<String>,
	software_version: Option<String>
}

#[derive(Debug, Serialize)]
struct Registered {
	client_id: String,
	client_id_issued_at: i64,
	#[serde(skip_serializing_if = "Option::is_none")]
	client_secret: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	client_secret_expires_at: Option<i64>,
	client_name: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	client_uri: Option<String>,
	redirect_uris: Vec<String>,
	grant_types: Vec<&'static str>,
	response_types: Vec<&'static str>,
	token_endpoint_auth_method: String,
	scope: &'static str
}

fn bad_metadata(description: &str) -> OauthError {
	OauthError::new(
		StatusCode::BAD_REQUEST,
		"invalid_client_metadata",
		description
	)
}

fn bad_redirect(description: &str) -> OauthError {
	OauthError::new(StatusCode::BAD_REQUEST, "invalid_redirect_uri", description)
}

fn short(value: Option<String>, limit: usize) -> Option<String> {
	value
		.map(|value| value.trim().chars().take(limit).collect::<String>())
		.filter(|value| !value.is_empty())
}

pub(in crate::api) fn register_doc(op: TransformOperation) -> TransformOperation {
	op.id("oauthRegister")
		.summary("Register an MCP client")
		.description(
			"RFC 7591 dynamic client registration, open to any MCP client. Redirect \
			 URIs must be HTTPS, a loopback `http://127.0.0.1`, `http://[::1]` or \
			 `http://localhost` address (any port), or an app's own scheme. When \
			 `MCP_REDIRECT_ALLOWLIST` is set, only loopback addresses and matching \
			 entries pass. `token_endpoint_auth_method` is `none`, \
			 `client_secret_post` or `client_secret_basic` (the default); the last two \
			 get a `client_secret`. Unused registrations are removed after 7 days. \
			 20 registrations an hour per address."
		)
		.tag("oidc")
}

pub(in crate::api) async fn register(
	State(state): State<ApiState>,
	ClientAddress(address): ClientAddress,
	Json(body): Json<Registration>
) -> Result<Response, OauthError> {
	if let Some(address) = address
		&& LIMIT.check(address_key(address)).await.is_some()
	{
		return Err(OauthError::new(
			StatusCode::TOO_MANY_REQUESTS,
			"slow_down",
			"Too many registrations from this address. Try again later."
		));
	}
	if body.redirect_uris.is_empty() {
		return Err(bad_redirect("redirect_uris is required"));
	}
	if body.redirect_uris.len() > MAX_REDIRECTS {
		return Err(bad_redirect("At most 10 redirect URIs"));
	}
	for uri in &body.redirect_uris {
		let parsed = (uri.len() <= MAX_URI_LEN)
			.then(|| Url::parse(uri).ok())
			.flatten()
			.ok_or_else(|| bad_redirect("A redirect URI isn't a valid absolute URI"))?;
		if !usable_redirect(&parsed) {
			return Err(bad_redirect(
				"Redirect URIs must be HTTPS, a loopback HTTP address, or an app \
				 scheme, with no fragment"
			));
		}
		if !state.oauth.allows(&parsed) {
			return Err(bad_redirect("This server doesn't accept that redirect URI"));
		}
	}
	let auth_method = body
		.token_endpoint_auth_method
		.clone()
		.unwrap_or_else(|| SECRET_BASIC.to_owned());
	if ![NONE, SECRET_POST, SECRET_BASIC].contains(&auth_method.as_str()) {
		return Err(bad_metadata(
			"token_endpoint_auth_method must be none, client_secret_post or \
			 client_secret_basic"
		));
	}
	if body.grant_types.as_ref().is_some_and(|types| {
		types
			.iter()
			.any(|kind| !GRANT_TYPES.contains(&kind.as_str()))
	}) {
		return Err(bad_metadata(
			"Only the authorization_code and refresh_token grant types are supported"
		));
	}
	if body
		.response_types
		.as_ref()
		.is_some_and(|types| types.iter().any(|kind| kind != "code"))
	{
		return Err(bad_metadata("Only the code response type is supported"));
	}
	let client_uri = short(body.client_uri, MAX_URI_LEN).filter(|uri| {
		Url::parse(uri)
			.is_ok_and(|url| url.scheme() == "https" && url.host_str().is_some())
	});
	let name = short(body.client_name, MAX_NAME_CHARS)
		.unwrap_or_else(|| DEFAULT_NAME.to_owned());
	let client_secret = (auth_method != NONE).then(|| secret(SECRET_PREFIX));
	let now = Utc::now();
	let client = oauth_clients::ActiveModel {
		id: Set(Uuid::now_v7()),
		secret_hash: Set(client_secret.as_deref().map(hashed)),
		auth_method: Set(auth_method.clone()),
		name: Set(name.clone()),
		uri: Set(client_uri.clone()),
		redirect_uris: Set(body.redirect_uris.clone()),
		software_id: Set(short(body.software_id, MAX_FIELD_CHARS)),
		software_version: Set(short(body.software_version, MAX_FIELD_CHARS)),
		created_at: Set(now.fixed_offset()),
		last_used_at: Set(None)
	}
	.insert(&state.database)
	.await?;
	Ok((
		StatusCode::CREATED,
		[(header::CACHE_CONTROL, "no-store")],
		Json(Registered {
			client_id: client.id.to_string(),
			client_id_issued_at: now.timestamp(),
			client_secret_expires_at: client_secret.as_ref().map(|_| 0),
			client_secret,
			client_name: name,
			client_uri,
			redirect_uris: body.redirect_uris,
			grant_types: GRANT_TYPES.to_vec(),
			response_types: vec!["code"],
			token_endpoint_auth_method: auth_method,
			scope: SCOPE
		})
	)
		.into_response())
}
