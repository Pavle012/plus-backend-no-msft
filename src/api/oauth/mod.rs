mod authorize;
mod register;
mod tokens;

use std::time::Duration;

use aide::{
	OperationInput,
	OperationIo,
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, post_with}
	}
};
use axum::{
	Form,
	Json,
	extract::{FromRequest, Request},
	http::{HeaderMap, HeaderValue, StatusCode, header},
	response::{IntoResponse, Response}
};
use base64::{
	Engine as _,
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{oauth_clients, oauth_grants, oauth_requests, oauth_tokens, prelude::*};
use rand::RngCore;
use reqwest::Url;
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, Condition, DbErr, EntityTrait, QueryFilter, sea_query::Expr};
use serde::de::DeserializeOwned;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(in crate::api) use self::{
	authorize::authorize_page,
	register::{register, register_doc},
	tokens::{TokenForm, grant_tokens, resolve_access, revoke, revoke_doc}
};
use crate::{
	api::{ApiState, INTERNAL_MESSAGE, mcp::PATH},
	utils::hash::sha256_hex
};

pub(in crate::api) const SCOPE: &str = "mcp";
pub(in crate::api) const ACCESS_PREFIX: &str = "pfa_";
const REFRESH_PREFIX: &str = "pfr_";
const CODE_PREFIX: &str = "pfc_";
const SECRET_PREFIX: &str = "pfs_";
const ACCESS_TTL: Duration = Duration::from_secs(60 * 60);
const REFRESH_TTL: Duration = Duration::from_secs(60 * 60 * 24 * 30);
const CODE_TTL: Duration = Duration::from_secs(5 * 60);
const REQUEST_TTL: Duration = Duration::from_secs(10 * 60);
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);
const UNUSED_CLIENT_DAYS: i64 = 7;
const BLOCKED_SCHEMES: &[&str] =
	&["javascript", "data", "file", "vbscript", "about", "blob"];

#[derive(Debug, Clone)]
pub(in crate::api) struct OauthConfig {
	consent_url: String,
	redirect_allowlist: Vec<String>
}

impl OauthConfig {
	pub(in crate::api) fn new(
		consent_url: &str,
		allowlist: &str,
		dashboard: &[HeaderValue]
	) -> Self {
		let consent_url = if consent_url.trim().is_empty() {
			let origin = dashboard
				.first()
				.and_then(|origin| origin.to_str().ok())
				.unwrap_or("https://plus-admin.polyfrost.org");
			format!("{}/#/connect", origin.trim_end_matches('/'))
		} else {
			consent_url.trim().to_owned()
		};
		Self {
			consent_url,
			redirect_allowlist: allowlist
				.split(',')
				.map(str::trim)
				.filter(|entry| !entry.is_empty())
				.map(str::to_owned)
				.collect()
		}
	}

	fn allows(&self, uri: &Url) -> bool {
		is_loopback(uri)
			|| self.redirect_allowlist.is_empty()
			|| self
				.redirect_allowlist
				.iter()
				.any(|entry| matches_entry(entry, uri))
	}
}

fn matches_entry(entry: &str, uri: &Url) -> bool {
	if let Some(scheme) = entry
		.strip_suffix("://")
		.or_else(|| entry.strip_suffix(':'))
	{
		return uri.scheme().eq_ignore_ascii_case(scheme);
	}
	let Ok(allowed) = Url::parse(entry) else {
		return false;
	};
	allowed.scheme() == uri.scheme()
		&& allowed.host_str().is_some()
		&& allowed.host_str() == uri.host_str()
		&& allowed.port_or_known_default() == uri.port_or_known_default()
		&& uri.path().starts_with(allowed.path())
}

fn is_loopback(uri: &Url) -> bool {
	uri.scheme() == "http"
		&& matches!(uri.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
}

fn usable_redirect(uri: &Url) -> bool {
	if uri.fragment().is_some() || BLOCKED_SCHEMES.contains(&uri.scheme()) {
		return false;
	}
	match uri.scheme() {
		"https" => uri.host_str().is_some(),
		"http" => is_loopback(uri),
		_ => true
	}
}

fn same_redirect(registered: &str, given: &str) -> bool {
	if registered == given {
		return true;
	}
	let (Ok(mut registered), Ok(mut given)) = (Url::parse(registered), Url::parse(given))
	else {
		return false;
	};
	if !is_loopback(&registered) || !is_loopback(&given) {
		return false;
	}
	registered.set_port(None).is_ok()
		&& given.set_port(None).is_ok()
		&& registered == given
}

pub(in crate::api) fn issuer(state: &ApiState) -> &str {
	state.oidc_issuer.trim_end_matches('/')
}

pub(in crate::api) fn resource(state: &ApiState) -> String {
	format!("{}{PATH}", issuer(state))
}

pub(in crate::api) fn resource_metadata_url(state: &ApiState) -> String {
	format!(
		"{}/.well-known/oauth-protected-resource{PATH}",
		issuer(state)
	)
}

fn secret(prefix: &str) -> String {
	let mut bytes = [0u8; 32];
	rand::rng().fill_bytes(&mut bytes);
	format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes))
}

fn hashed(value: &str) -> String { sha256_hex(value.as_bytes()) }

fn pkce_matches(verifier: &str, challenge: &str) -> bool {
	let digest = Sha256::digest(verifier.as_bytes());
	URL_SAFE_NO_PAD.encode(digest) == challenge
}

fn after(ttl: Duration) -> DateTime<FixedOffset> {
	(Utc::now() + TimeDelta::from_std(ttl).unwrap_or(TimeDelta::zero())).fixed_offset()
}

#[derive(Debug, OperationIo)]
pub(in crate::api) struct OauthError {
	status: StatusCode,
	error: &'static str,
	description: String
}

impl OauthError {
	fn new(
		status: StatusCode,
		error: &'static str,
		description: impl Into<String>
	) -> Self {
		Self {
			status,
			error,
			description: description.into()
		}
	}

	fn invalid_request(description: impl Into<String>) -> Self {
		Self::new(StatusCode::BAD_REQUEST, "invalid_request", description)
	}

	fn invalid_grant(description: impl Into<String>) -> Self {
		Self::new(StatusCode::BAD_REQUEST, "invalid_grant", description)
	}

	fn invalid_client() -> Self {
		Self::new(
			StatusCode::UNAUTHORIZED,
			"invalid_client",
			"Client authentication failed"
		)
	}

	fn server(error: impl std::fmt::Display) -> Self {
		tracing::error!(%error, "OAuth request failed");
		Self::new(
			StatusCode::INTERNAL_SERVER_ERROR,
			"server_error",
			INTERNAL_MESSAGE
		)
	}
}

impl From<DbErr> for OauthError {
	fn from(error: DbErr) -> Self { Self::server(error) }
}

impl IntoResponse for OauthError {
	fn into_response(self) -> Response {
		let mut response = (
			self.status,
			[(header::CACHE_CONTROL, "no-store")],
			Json(json!({ "error": self.error, "error_description": self.description }))
		)
			.into_response();
		if self.status == StatusCode::UNAUTHORIZED {
			response
				.headers_mut()
				.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic"));
		}
		response
	}
}

pub(in crate::api) struct FormOrJson<T>(pub(in crate::api) T);

impl<T: JsonSchema> OperationInput for FormOrJson<T> {
	fn operation_input(
		ctx: &mut aide::generate::GenContext,
		operation: &mut aide::openapi::Operation
	) {
		Json::<T>::operation_input(ctx, operation);
	}
}

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequest<S> for FormOrJson<T> {
	type Rejection = OauthError;

	async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
		let json = request
			.headers()
			.get(header::CONTENT_TYPE)
			.and_then(|value| value.to_str().ok())
			.is_some_and(|value| value.contains("json"));
		let parsed = if json {
			Json::<T>::from_request(request, state)
				.await
				.map(|Json(value)| value)
				.map_err(|rejection| rejection.body_text())
		} else {
			Form::<T>::from_request(request, state)
				.await
				.map(|Form(value)| value)
				.map_err(|rejection| rejection.body_text())
		};
		parsed.map(Self).map_err(OauthError::invalid_request)
	}
}

fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
	let encoded = headers
		.get(header::AUTHORIZATION)?
		.to_str()
		.ok()?
		.strip_prefix("Basic ")?;
	let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
	let (id, secret) = decoded.split_once(':')?;
	Some((
		urlencoding::decode(id).ok()?.into_owned(),
		urlencoding::decode(secret).ok()?.into_owned()
	))
}

async fn authenticate_client(
	state: &ApiState,
	headers: &HeaderMap,
	client_id: Option<&str>,
	client_secret: Option<&str>
) -> Result<oauth_clients::Model, OauthError> {
	let basic = basic_credentials(headers);
	let id = basic
		.as_ref()
		.map(|(id, _)| id.as_str())
		.or(client_id)
		.ok_or_else(OauthError::invalid_client)?;
	let secret = basic
		.as_ref()
		.map(|(_, secret)| secret.as_str())
		.or(client_secret);
	let id = Uuid::parse_str(id).map_err(|_| OauthError::invalid_client())?;
	let client = OauthClients::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or_else(OauthError::invalid_client)?;
	if let Some(expected) = &client.secret_hash
		&& secret.map(hashed).as_ref() != Some(expected)
	{
		return Err(OauthError::invalid_client());
	}
	Ok(client)
}

pub(in crate::api) fn staff_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/oauth/requests/{id}",
			get_with(authorize::request_view, authorize::request_view_doc)
		)
		.api_route(
			"/oauth/requests/{id}/approve",
			post_with(authorize::approve, authorize::approve_doc)
		)
		.api_route(
			"/oauth/requests/{id}/deny",
			post_with(authorize::deny, authorize::deny_doc)
		)
		.api_route(
			"/oauth/grants",
			get_with(tokens::list_grants, tokens::list_grants_doc)
		)
		.api_route(
			"/oauth/grants/{id}",
			delete_with(tokens::revoke_grant, tokens::revoke_grant_doc)
				.patch_with(tokens::update_limits, tokens::update_limits_doc)
		)
}

pub(in crate::api) fn spawn_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut ticker = tokio::time::interval(SWEEP_EVERY);
		loop {
			ticker.tick().await;
			if let Err(error) = sweep(&state).await {
				tracing::warn!(%error, "couldn't sweep OAuth rows");
			}
		}
	});
}

async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let now = Utc::now().fixed_offset();
	OauthRequests::delete_many()
		.filter(oauth_requests::Column::ExpiresAt.lt(now))
		.exec(db)
		.await?;
	OauthTokens::delete_many()
		.filter(oauth_tokens::Column::ExpiresAt.lt(now))
		.exec(db)
		.await?;
	OauthGrants::delete_many()
		.filter(
			Condition::any()
				.add(oauth_grants::Column::RevokedAt.is_not_null())
				.add(Expr::cust(
					"NOT EXISTS (SELECT 1 FROM oauth_tokens t WHERE t.grant_id = \
					 oauth_grants.id)"
				))
		)
		.exec(db)
		.await?;
	OauthClients::delete_many()
		.filter(
			oauth_clients::Column::CreatedAt
				.lt((Utc::now() - TimeDelta::days(UNUSED_CLIENT_DAYS)).fixed_offset())
		)
		.filter(oauth_clients::Column::LastUsedAt.is_null())
		.filter(Expr::cust(
			"NOT EXISTS (SELECT 1 FROM oauth_requests r WHERE r.client_id = \
			 oauth_clients.id)"
		))
		.exec(db)
		.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn url(value: &str) -> Url { Url::parse(value).expect("test URL") }

	#[test]
	fn loopback_redirects_match_on_any_port() {
		assert!(same_redirect(
			"http://127.0.0.1:3000/callback",
			"http://127.0.0.1:51234/callback"
		));
		assert!(same_redirect(
			"http://localhost/cb",
			"http://localhost:8080/cb"
		));
		assert!(!same_redirect(
			"http://127.0.0.1:3000/callback",
			"http://127.0.0.1:3000/other"
		));
		assert!(!same_redirect(
			"https://example.com:443/cb",
			"https://example.com:8443/cb"
		));
	}

	#[test]
	fn only_safe_redirects_register() {
		assert!(usable_redirect(&url("http://127.0.0.1:4000/cb")));
		assert!(usable_redirect(&url(
			"https://claude.ai/api/mcp/auth_callback"
		)));
		assert!(usable_redirect(&url(
			"cursor://anysphere.cursor-retrieval/oauth/callback"
		)));
		assert!(!usable_redirect(&url("http://example.com/cb")));
		assert!(!usable_redirect(&url("javascript:alert(1)")));
		assert!(!usable_redirect(&url("https://example.com/cb#frag")));
	}

	#[test]
	fn allowlist_entries_match_origin_and_scheme() {
		let config = OauthConfig::new("", "https://claude.ai, cursor://", &[]);
		assert!(config.allows(&url("https://claude.ai/api/mcp/auth_callback")));
		assert!(!config.allows(&url("https://claude.ai.evil.example/cb")));
		assert!(config.allows(&url("cursor://anysphere.cursor-retrieval/cb")));
		assert!(config.allows(&url("http://localhost:9000/cb")));
		assert!(!config.allows(&url("https://example.com/cb")));
		assert_eq!(
			config.consent_url,
			"https://plus-admin.polyfrost.org/#/connect"
		);
	}

	#[test]
	fn pkce_uses_s256() {
		assert!(pkce_matches(
			"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
			"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
		));
		assert!(!pkce_matches(
			"wrong",
			"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
		));
	}
}
