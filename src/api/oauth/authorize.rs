use aide::{OperationIo, transform::TransformOperation};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::{StatusCode, header},
	response::{Html, IntoResponse, Redirect, Response}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{oauth_requests, prelude::*};
use reqwest::Url;
use schemars::JsonSchema;
use sea_orm::{ActiveModelTrait, DbErr, EntityTrait, Set};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use super::{
	CODE_PREFIX,
	CODE_TTL,
	REQUEST_TTL,
	SCOPE,
	after,
	hashed,
	is_loopback,
	issuer,
	resource,
	same_redirect,
	secret
};
use crate::api::{
	ApiState,
	error_response,
	mcp::limits::{ClientLimits, LimitsError},
	permissions::{RequirePlayer, roles_of, union}
};

#[derive(Debug, Deserialize, JsonSchema)]
pub(in crate::api) struct AuthorizeQuery {
	response_type: Option<String>,
	client_id: Option<String>,
	redirect_uri: Option<String>,
	code_challenge: Option<String>,
	code_challenge_method: Option<String>,
	state: Option<String>,
	resource: Option<String>
}

fn escape(text: &str) -> String {
	text.replace('&', "&amp;")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
		.replace('"', "&quot;")
}

fn error_page(text: &str) -> Response {
	let page = format!(
		"<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta \
		 name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>Can't \
		 connect · Polyfrost</title><style>body{{margin:0;min-height:100vh;display:grid;\
		 place-items:center;padding:16px;font:16px/1.5 \
		 system-ui,sans-serif;background:#f4f6fa;color:#141821}}main{{max-width:440px;\
		 background:#fff;border:1px solid #dde2ec;border-radius:14px;padding:28px \
		 24px;text-align:center}}@media \
		 (prefers-color-scheme:dark){{body{{background:#0f1218;color:#\
		 e8ecf3}}main{{background:#171b23;border-color:#262c38}}}}</style></\
		 head><body><main><h1 style=\"font-size:1.25rem;margin:0 0 8px\">Can't \
		 connect</h1><p>{}</p></main></body></html>",
		escape(text)
	);
	(StatusCode::BAD_REQUEST, Html(page)).into_response()
}

fn redirect_with(redirect_uri: &str, pairs: &[(&str, &str)]) -> Option<String> {
	let mut url = Url::parse(redirect_uri).ok()?;
	{
		let mut query = url.query_pairs_mut();
		for (key, value) in pairs {
			query.append_pair(key, value);
		}
	}
	Some(url.into())
}

fn refuse(
	state: &ApiState,
	redirect_uri: &str,
	client_state: Option<&str>,
	error: &str,
	description: &str
) -> Response {
	let iss = issuer(state).to_owned();
	let mut pairs = vec![
		("error", error),
		("error_description", description),
		("iss", &iss),
	];
	if let Some(client_state) = client_state {
		pairs.push(("state", client_state));
	}
	match redirect_with(redirect_uri, &pairs) {
		Some(target) => Redirect::to(&target).into_response(),
		None => error_page(description)
	}
}

pub(in crate::api) async fn authorize_page(
	State(state): State<ApiState>,
	Query(query): Query<AuthorizeQuery>
) -> Response {
	let invalid_link =
		"This sign-in link isn't valid. Start connecting again from your app.";
	let Some(client_id) = query
		.client_id
		.as_deref()
		.and_then(|id| Uuid::parse_str(id).ok())
	else {
		return error_page(invalid_link);
	};
	let client = match OauthClients::find_by_id(client_id)
		.one(&state.database)
		.await
	{
		Ok(Some(client)) => client,
		Ok(None) => return error_page(invalid_link),
		Err(error) => {
			tracing::error!(%error, "couldn't load an OAuth client");
			return error_page(
				"Something went wrong on our side. Try again in a minute."
			);
		}
	};
	let redirect_uri = match query.redirect_uri.as_deref() {
		Some(given) => client
			.redirect_uris
			.iter()
			.any(|registered| same_redirect(registered, given))
			.then(|| given.to_owned()),
		None if client.redirect_uris.len() == 1 => client.redirect_uris.first().cloned(),
		None => None
	};
	let Some(redirect_uri) = redirect_uri else {
		return error_page(invalid_link);
	};
	let client_state = query.state.as_deref();
	if query.response_type.as_deref() != Some("code") {
		return refuse(
			&state,
			&redirect_uri,
			client_state,
			"unsupported_response_type",
			"Only the code response type is supported"
		);
	}
	let Some(code_challenge) = query
		.code_challenge
		.filter(|challenge| !challenge.is_empty())
	else {
		return refuse(
			&state,
			&redirect_uri,
			client_state,
			"invalid_request",
			"PKCE is required: send code_challenge with method S256"
		);
	};
	if query.code_challenge_method.as_deref() != Some("S256") {
		return refuse(
			&state,
			&redirect_uri,
			client_state,
			"invalid_request",
			"Only the S256 code challenge method is supported"
		);
	}
	if query
		.resource
		.as_deref()
		.is_some_and(|given| given.trim_end_matches('/') != resource(&state))
	{
		return refuse(
			&state,
			&redirect_uri,
			client_state,
			"invalid_target",
			"This server only issues tokens for its MCP endpoint"
		);
	}
	let id = Uuid::now_v7();
	let saved = oauth_requests::ActiveModel {
		id: Set(id),
		client_id: Set(client.id),
		redirect_uri: Set(redirect_uri.clone()),
		redirect_uri_given: Set(query.redirect_uri.is_some()),
		state: Set(query.state.clone()),
		code_challenge: Set(code_challenge),
		scope: Set(SCOPE.to_owned()),
		resource: Set(query.resource.clone()),
		user_id: Set(None),
		code_hash: Set(None),
		created_at: Set(Utc::now().fixed_offset()),
		expires_at: Set(after(REQUEST_TTL)),
		limits: Set(None)
	}
	.insert(&state.database)
	.await;
	if let Err(error) = saved {
		tracing::error!(%error, "couldn't save an OAuth request");
		return refuse(
			&state,
			&redirect_uri,
			client_state,
			"server_error",
			"The sign-in couldn't start. Try again."
		);
	}
	match redirect_with(&state.oauth.consent_url, &[("request", &id.to_string())]) {
		Some(target) =>
			([(header::CACHE_CONTROL, "no-store")], Redirect::to(&target)).into_response(),
		None => error_page("Staff sign-in isn't set up on this server.")
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RequestPath {
	id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RequestClient {
	id: Uuid,
	name: String,
	uri: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RequestView {
	id: Uuid,
	client: RequestClient,
	redirect_uri: String,
	redirect_host: Option<String>,
	local_app: bool,
	scope: String,
	expires_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Decision {
	redirect_to: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	limits: Option<Option<ClientLimits>>
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(super) struct Approval {
	#[serde(default)]
	limits: Option<ClientLimits>
}

#[derive(Debug, Error, OperationIo)]
pub(super) enum RequestError {
	#[error(
		"This sign-in request has expired or was already answered. Start again from \
		 your app."
	)]
	Gone,
	#[error("Your account has no dashboard permissions")]
	NoPermissions,
	#[error("The app's redirect address is invalid")]
	BadRedirect,
	#[error(transparent)]
	Limits(#[from] LimitsError),
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr)
}

impl IntoResponse for RequestError {
	fn into_response(self) -> Response {
		error_response(
			match self {
				Self::Gone => StatusCode::GONE,
				Self::NoPermissions => StatusCode::FORBIDDEN,
				Self::BadRedirect | Self::Limits(_) => StatusCode::BAD_REQUEST,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR
			},
			self
		)
	}
}

async fn pending(
	state: &ApiState,
	id: Uuid
) -> Result<oauth_requests::Model, RequestError> {
	OauthRequests::find_by_id(id)
		.one(&state.database)
		.await?
		.filter(|request| {
			request.user_id.is_none()
				&& request.code_hash.is_none()
				&& request.expires_at > Utc::now().fixed_offset()
		})
		.ok_or(RequestError::Gone)
}

pub(super) fn request_view_doc(op: TransformOperation) -> TransformOperation {
	op.id("getOauthRequest")
		.summary("An MCP client's pending sign-in request")
		.description(
			"What the panel's connect page shows before you allow or deny it: the app's \
			 name and where it sends you back. `local_app` is true when it returns to \
			 this computer. `410` once the request is answered or older than 10 \
			 minutes. Needs a dashboard session."
		)
		.tag("oauth")
}

pub(super) async fn request_view(
	State(state): State<ApiState>,
	RequirePlayer(_user): RequirePlayer<0>,
	Path(path): Path<RequestPath>
) -> Result<Json<RequestView>, RequestError> {
	let request = pending(&state, path.id).await?;
	let client = OauthClients::find_by_id(request.client_id)
		.one(&state.database)
		.await?
		.ok_or(RequestError::Gone)?;
	let parsed = Url::parse(&request.redirect_uri).ok();
	Ok(Json(RequestView {
		id: request.id,
		client: RequestClient {
			id: client.id,
			name: client.name,
			uri: client.uri
		},
		redirect_host: parsed
			.as_ref()
			.and_then(|url| url.host_str().map(str::to_owned)),
		local_app: parsed.as_ref().is_some_and(|url| {
			is_loopback(url) || !matches!(url.scheme(), "http" | "https")
		}),
		redirect_uri: request.redirect_uri,
		scope: request.scope,
		expires_at: request.expires_at
	}))
}

pub(super) fn approve_doc(op: TransformOperation) -> TransformOperation {
	op.id("approveOauthRequest")
		.summary("Allow an MCP client to act as you")
		.description(
			"Issues a one-time code for the request and returns `redirect_to`, where \
			 the panel sends the browser so the app can finish signing in. By default \
			 the app gets everything your permissions allow, as in the panel. Send \
			 `limits` to narrow it: `read_only` keeps only tools that read, and `areas` \
			 keeps only tools in those areas (`support`, `issues`, `players`, \
			 `catalog`, `store`, `events`, `links`, `analytics`, `chat`, `access`, \
			 `settings`, `audit`). Both can be combined; `limits: null` or no body is \
			 full access. The response echoes the limits saved. Needs a dashboard \
			 session and at least one permission. `400` for an empty `areas` list, \
			 `410` once the request is answered or expired."
		)
		.tag("oauth")
}

pub(super) async fn approve(
	State(state): State<ApiState>,
	RequirePlayer(user): RequirePlayer<0>,
	Path(path): Path<RequestPath>,
	approval: Option<Json<Approval>>
) -> Result<Json<Decision>, RequestError> {
	let limits = match approval.and_then(|Json(approval)| approval.limits) {
		Some(limits) => limits.normalized()?,
		None => None
	};
	if user.blacklisted || union(&roles_of(&state.database, user.id).await?) == 0 {
		return Err(RequestError::NoPermissions);
	}
	let request = pending(&state, path.id).await?;
	let code = secret(CODE_PREFIX);
	let iss = issuer(&state).to_owned();
	let mut pairs = vec![("code", code.as_str()), ("iss", iss.as_str())];
	if let Some(client_state) = request.state.as_deref() {
		pairs.push(("state", client_state));
	}
	let redirect_to =
		redirect_with(&request.redirect_uri, &pairs).ok_or(RequestError::BadRedirect)?;
	let mut approved: oauth_requests::ActiveModel = request.into();
	approved.user_id = Set(Some(user.id));
	approved.code_hash = Set(Some(hashed(&code)));
	approved.expires_at = Set(after(CODE_TTL));
	approved.limits = Set(ClientLimits::to_column(limits.as_ref()));
	approved.update(&state.database).await?;
	Ok(Json(Decision {
		redirect_to,
		limits: Some(limits)
	}))
}

pub(super) fn deny_doc(op: TransformOperation) -> TransformOperation {
	op.id("denyOauthRequest")
		.summary("Refuse an MCP client's sign-in request")
		.description(
			"Drops the request and returns `redirect_to`, which tells the app the \
			 sign-in was refused (`access_denied`). Needs a dashboard session."
		)
		.tag("oauth")
}

pub(super) async fn deny(
	State(state): State<ApiState>,
	RequirePlayer(_user): RequirePlayer<0>,
	Path(path): Path<RequestPath>
) -> Result<Json<Decision>, RequestError> {
	let request = pending(&state, path.id).await?;
	OauthRequests::delete_by_id(request.id)
		.exec(&state.database)
		.await?;
	let iss = issuer(&state).to_owned();
	let mut pairs = vec![
		("error", "access_denied"),
		("error_description", "The sign-in was refused"),
		("iss", iss.as_str()),
	];
	if let Some(client_state) = request.state.as_deref() {
		pairs.push(("state", client_state));
	}
	let redirect_to =
		redirect_with(&request.redirect_uri, &pairs).ok_or(RequestError::BadRedirect)?;
	Ok(Json(Decision {
		redirect_to,
		limits: None
	}))
}
