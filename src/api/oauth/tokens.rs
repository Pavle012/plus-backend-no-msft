use aide::{OperationIo, transform::TransformOperation};
use axum::{
	Json,
	extract::{Path, State},
	http::{HeaderMap, StatusCode, header},
	response::{IntoResponse, Response}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	oauth_clients,
	oauth_grants,
	oauth_requests,
	oauth_tokens,
	prelude::*,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DatabaseTransaction,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

use super::{
	ACCESS_PREFIX,
	ACCESS_TTL,
	CODE_PREFIX,
	FormOrJson,
	OauthError,
	REFRESH_PREFIX,
	REFRESH_TTL,
	after,
	authenticate_client,
	hashed,
	pkce_matches,
	resource,
	secret
};
use crate::api::{
	ApiState,
	admin_alerts,
	admin_audit::{self, HighRisk},
	error_response,
	mcp::limits::{ClientLimits, LimitsError},
	permissions::{RequirePlayer, roles_of, union}
};

const ACCESS: &str = "access";
const REFRESH: &str = "refresh";
const TOUCH_AFTER_SECS: i64 = 5 * 60;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(in crate::api) struct TokenForm {
	pub(in crate::api) grant_type: Option<String>,
	pub(in crate::api) code: Option<String>,
	pub(in crate::api) client_id: Option<String>,
	pub(in crate::api) client_secret: Option<String>,
	pub(in crate::api) redirect_uri: Option<String>,
	pub(in crate::api) code_verifier: Option<String>,
	pub(in crate::api) refresh_token: Option<String>,
	pub(in crate::api) resource: Option<String>
}

#[derive(Debug, Serialize)]
struct IssuedTokens {
	access_token: String,
	token_type: &'static str,
	expires_in: u64,
	refresh_token: String,
	scope: String
}

pub(in crate::api) struct Access {
	pub(in crate::api) user: user::Model,
	pub(in crate::api) grant: Uuid,
	pub(in crate::api) limits: Option<ClientLimits>
}

fn same_resource(state: &ApiState, given: Option<&str>) -> bool {
	given.is_none_or(|given| given.trim_end_matches('/') == resource(state))
}

async fn issue(
	txn: &DatabaseTransaction,
	grant: &oauth_grants::Model
) -> Result<IssuedTokens, DbErr> {
	let access = secret(ACCESS_PREFIX);
	let refresh = secret(REFRESH_PREFIX);
	let now = Utc::now().fixed_offset();
	for (kind, token, ttl) in [
		(ACCESS, &access, ACCESS_TTL),
		(REFRESH, &refresh, REFRESH_TTL)
	] {
		oauth_tokens::ActiveModel {
			id: Set(Uuid::now_v7()),
			grant_id: Set(grant.id),
			kind: Set(kind.to_owned()),
			token_hash: Set(hashed(token)),
			expires_at: Set(after(ttl)),
			used_at: Set(None),
			created_at: Set(now)
		}
		.insert(txn)
		.await?;
	}
	OauthClients::update_many()
		.col_expr(oauth_clients::Column::LastUsedAt, Expr::value(now))
		.filter(oauth_clients::Column::Id.eq(grant.client_id))
		.exec(txn)
		.await?;
	Ok(IssuedTokens {
		access_token: access,
		token_type: "Bearer",
		expires_in: ACCESS_TTL.as_secs(),
		refresh_token: refresh,
		scope: grant.scope.clone()
	})
}

fn answer(tokens: IssuedTokens) -> Response {
	(
		[
			(header::CACHE_CONTROL, "no-store"),
			(header::PRAGMA, "no-cache")
		],
		Json(tokens)
	)
		.into_response()
}

async fn may_connect(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<Option<user::Model>, DbErr> {
	let Some(user) = User::find_by_id(user_id).one(db).await? else {
		return Ok(None);
	};
	if user.blacklisted || union(&roles_of(db, user.id).await?) == 0 {
		return Ok(None);
	}
	Ok(Some(user))
}

async fn end_grant(db: &impl ConnectionTrait, grant_id: Uuid) -> Result<(), DbErr> {
	OauthGrants::update_many()
		.col_expr(
			oauth_grants::Column::RevokedAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(oauth_grants::Column::Id.eq(grant_id))
		.exec(db)
		.await?;
	OauthTokens::delete_many()
		.filter(oauth_tokens::Column::GrantId.eq(grant_id))
		.exec(db)
		.await?;
	Ok(())
}

pub(in crate::api) async fn grant_tokens(
	state: &ApiState,
	headers: &HeaderMap,
	form: &TokenForm
) -> Result<Option<Response>, OauthError> {
	match form.grant_type.as_deref() {
		Some("authorization_code") => exchange_code(state, headers, form).await,
		Some("refresh_token") => refresh(state, headers, form).await.map(Some),
		_ => Ok(None)
	}
}

async fn exchange_code(
	state: &ApiState,
	headers: &HeaderMap,
	form: &TokenForm
) -> Result<Option<Response>, OauthError> {
	let Some(code) = form.code.as_deref() else {
		return Ok(None);
	};
	let txn = state.database.begin().await?;
	let Some(request) = OauthRequests::find()
		.filter(oauth_requests::Column::CodeHash.eq(hashed(code)))
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		if code.starts_with(CODE_PREFIX) {
			return Err(OauthError::invalid_grant(
				"The authorization code is invalid, expired, or already used"
			));
		}
		return Ok(None);
	};
	OauthRequests::delete_by_id(request.id).exec(&txn).await?;
	txn.commit().await?;

	let client = authenticate_client(
		state,
		headers,
		form.client_id.as_deref(),
		form.client_secret.as_deref()
	)
	.await?;
	let expired = request.expires_at < Utc::now().fixed_offset();
	if client.id != request.client_id || expired {
		return Err(OauthError::invalid_grant(
			"The authorization code is invalid, expired, or already used"
		));
	}
	let redirect_matches = match form.redirect_uri.as_deref() {
		Some(given) => given == request.redirect_uri,
		None => !request.redirect_uri_given
	};
	if !redirect_matches {
		return Err(OauthError::invalid_grant(
			"redirect_uri doesn't match the authorization request"
		));
	}
	let verifier = form.code_verifier.as_deref().unwrap_or_default();
	if !pkce_matches(verifier, &request.code_challenge) {
		return Err(OauthError::invalid_grant("PKCE verification failed"));
	}
	if !same_resource(state, form.resource.as_deref()) {
		return Err(OauthError::new(
			StatusCode::BAD_REQUEST,
			"invalid_target",
			"This server only issues tokens for its MCP endpoint"
		));
	}
	let Some(user_id) = request.user_id else {
		return Err(OauthError::invalid_grant("The sign-in wasn't approved"));
	};
	let txn = state.database.begin().await?;
	if may_connect(&txn, user_id).await?.is_none() {
		return Err(OauthError::invalid_grant(
			"This account can't use the staff tools"
		));
	}
	let now = Utc::now().fixed_offset();
	let grant = oauth_grants::ActiveModel {
		id: Set(Uuid::now_v7()),
		client_id: Set(client.id),
		user_id: Set(user_id),
		scope: Set(request.scope.clone()),
		created_at: Set(now),
		last_used_at: Set(now),
		revoked_at: Set(None),
		limits: Set(request.limits.clone())
	}
	.insert(&txn)
	.await?;
	let tokens = issue(&txn, &grant).await?;
	txn.commit().await?;
	tracing::info!(user_id, client = %client.id, "MCP client connected");
	Ok(Some(answer(tokens)))
}

async fn refresh(
	state: &ApiState,
	headers: &HeaderMap,
	form: &TokenForm
) -> Result<Response, OauthError> {
	let client = authenticate_client(
		state,
		headers,
		form.client_id.as_deref(),
		form.client_secret.as_deref()
	)
	.await?;
	let invalid =
		|| OauthError::invalid_grant("The refresh token is invalid, expired, or revoked");
	let token = form.refresh_token.as_deref().ok_or_else(invalid)?;
	let txn = state.database.begin().await?;
	let row = OauthTokens::find()
		.filter(oauth_tokens::Column::TokenHash.eq(hashed(token)))
		.filter(oauth_tokens::Column::Kind.eq(REFRESH))
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or_else(invalid)?;
	let grant = OauthGrants::find_by_id(row.grant_id)
		.one(&txn)
		.await?
		.ok_or_else(invalid)?;
	if grant.client_id != client.id || grant.revoked_at.is_some() {
		return Err(invalid());
	}
	if row.used_at.is_some() {
		end_grant(&txn, grant.id).await?;
		txn.commit().await?;
		tracing::warn!(grant = %grant.id, "a used MCP refresh token came back; the grant is revoked");
		return Err(invalid());
	}
	let now = Utc::now().fixed_offset();
	if row.expires_at < now || may_connect(&txn, grant.user_id).await?.is_none() {
		end_grant(&txn, grant.id).await?;
		txn.commit().await?;
		return Err(invalid());
	}
	if !same_resource(state, form.resource.as_deref()) {
		return Err(OauthError::new(
			StatusCode::BAD_REQUEST,
			"invalid_target",
			"This server only issues tokens for its MCP endpoint"
		));
	}
	let mut used: oauth_tokens::ActiveModel = row.into();
	used.used_at = Set(Some(now));
	used.update(&txn).await?;
	OauthTokens::delete_many()
		.filter(oauth_tokens::Column::GrantId.eq(grant.id))
		.filter(oauth_tokens::Column::Kind.eq(ACCESS))
		.filter(oauth_tokens::Column::ExpiresAt.lt(now))
		.exec(&txn)
		.await?;
	let mut touched: oauth_grants::ActiveModel = grant.clone().into();
	touched.last_used_at = Set(now);
	let grant = touched.update(&txn).await?;
	let tokens = issue(&txn, &grant).await?;
	txn.commit().await?;
	Ok(answer(tokens))
}

pub(in crate::api) async fn resolve_access(
	state: &ApiState,
	token: &str
) -> Result<Option<Access>, DbErr> {
	let db = &state.database;
	let now = Utc::now().fixed_offset();
	let Some(row) = OauthTokens::find()
		.filter(oauth_tokens::Column::TokenHash.eq(hashed(token)))
		.filter(oauth_tokens::Column::Kind.eq(ACCESS))
		.filter(oauth_tokens::Column::ExpiresAt.gt(now))
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let Some(grant) = OauthGrants::find_by_id(row.grant_id)
		.filter(oauth_grants::Column::RevokedAt.is_null())
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let Some(user) = User::find_by_id(grant.user_id).one(db).await? else {
		return Ok(None);
	};
	if user.blacklisted {
		return Ok(None);
	}
	if grant.last_used_at < now - TimeDelta::seconds(TOUCH_AFTER_SECS) {
		OauthGrants::update_many()
			.col_expr(oauth_grants::Column::LastUsedAt, Expr::value(now))
			.filter(oauth_grants::Column::Id.eq(grant.id))
			.exec(db)
			.await?;
	}
	Ok(Some(Access {
		user,
		grant: grant.id,
		limits: ClientLimits::from_column(grant.limits.as_ref())
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(in crate::api) struct RevokeForm {
	token: Option<String>,
	client_id: Option<String>,
	client_secret: Option<String>
}

pub(in crate::api) fn revoke_doc(op: TransformOperation) -> TransformOperation {
	op.id("oauthRevoke")
		.summary("Revoke an MCP access or refresh token")
		.description(
			"RFC 7009. Revoking a refresh token disconnects the client: its grant and \
			 every token on it stop working. Revoking an access token ends only that \
			 token. Answers `200` for tokens it doesn't know too. Takes form or JSON \
			 fields; client authentication as at the token endpoint."
		)
		.tag("oidc")
}

pub(in crate::api) async fn revoke(
	State(state): State<ApiState>,
	headers: HeaderMap,
	FormOrJson(form): FormOrJson<RevokeForm>
) -> Result<StatusCode, OauthError> {
	let client = authenticate_client(
		&state,
		&headers,
		form.client_id.as_deref(),
		form.client_secret.as_deref()
	)
	.await?;
	let Some(token) = form.token.as_deref() else {
		return Err(OauthError::invalid_request("token is required"));
	};
	let txn = state.database.begin().await?;
	let Some(row) = OauthTokens::find()
		.filter(oauth_tokens::Column::TokenHash.eq(hashed(token)))
		.one(&txn)
		.await?
	else {
		return Ok(StatusCode::OK);
	};
	let owned = OauthGrants::find_by_id(row.grant_id)
		.one(&txn)
		.await?
		.is_some_and(|grant| grant.client_id == client.id);
	if !owned {
		return Ok(StatusCode::OK);
	}
	if row.kind == REFRESH {
		end_grant(&txn, row.grant_id).await?;
	} else {
		OauthTokens::delete_by_id(row.id).exec(&txn).await?;
	}
	txn.commit().await?;
	Ok(StatusCode::OK)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GrantClient {
	id: Uuid,
	name: String,
	uri: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GrantView {
	id: Uuid,
	client: GrantClient,
	scope: String,
	limits: Option<ClientLimits>,
	created_at: DateTime<FixedOffset>,
	last_used_at: DateTime<FixedOffset>
}

impl GrantView {
	fn new(grant: oauth_grants::Model, client: oauth_clients::Model) -> Self {
		Self {
			id: grant.id,
			client: GrantClient {
				id: client.id,
				name: client.name,
				uri: client.uri
			},
			limits: ClientLimits::from_column(grant.limits.as_ref()),
			scope: grant.scope,
			created_at: grant.created_at,
			last_used_at: grant.last_used_at
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct GrantLimits {
	limits: Option<ClientLimits>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct GrantPath {
	id: Uuid
}

#[derive(Debug, Error, OperationIo)]
pub(super) enum GrantError {
	#[error("No connected client with that ID")]
	NotFound,
	#[error(transparent)]
	Limits(#[from] LimitsError),
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr)
}

impl IntoResponse for GrantError {
	fn into_response(self) -> Response {
		error_response(
			match self {
				Self::NotFound => StatusCode::NOT_FOUND,
				Self::Limits(_) => StatusCode::BAD_REQUEST,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR
			},
			self
		)
	}
}

pub(super) fn list_grants_doc(op: TransformOperation) -> TransformOperation {
	op.id("listOauthGrants")
		.summary("Your connected MCP clients")
		.description(
			"Clients you signed in to the staff MCP server, newest first, for the \
			 panel's Connect a client card. `limits` is null for full access, or \
			 `{read_only, areas}` as chosen on the consent page or with \
			 `updateOauthGrantLimits`. Needs a dashboard session."
		)
		.tag("oauth")
}

pub(super) async fn list_grants(
	State(state): State<ApiState>,
	RequirePlayer(user): RequirePlayer<0>
) -> Result<Json<Vec<GrantView>>, GrantError> {
	let rows = OauthGrants::find()
		.find_also_related(OauthClients)
		.filter(oauth_grants::Column::UserId.eq(user.id))
		.filter(oauth_grants::Column::RevokedAt.is_null())
		.filter(Expr::cust(
			"EXISTS (SELECT 1 FROM oauth_tokens t WHERE t.grant_id = oauth_grants.id \
			 AND t.kind = 'refresh' AND t.used_at IS NULL AND t.expires_at > now())"
		))
		.order_by_desc(oauth_grants::Column::CreatedAt)
		.all(&state.database)
		.await?;
	Ok(Json(
		rows.into_iter()
			.filter_map(|(grant, client)| Some(GrantView::new(grant, client?)))
			.collect()
	))
}

pub(super) fn update_limits_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateOauthGrantLimits")
		.summary("Change what a connected MCP client can do")
		.description(
			"Replaces the client's limits and applies them to its next call. `limits: \
			 null` is full access; `read_only` keeps only tools that read; `areas` \
			 keeps only tools in those areas. Narrowing needs no confirm. The panel \
			 asks before widening, since that gives the client more than before. Only \
			 your own clients. Needs a dashboard session. `400` for an empty `areas` \
			 list."
		)
		.tag("oauth")
}

pub(super) async fn update_limits(
	State(state): State<ApiState>,
	RequirePlayer(user): RequirePlayer<0>,
	Path(path): Path<GrantPath>,
	Json(body): Json<GrantLimits>
) -> Result<Json<GrantView>, GrantError> {
	let limits = match body.limits {
		Some(limits) => limits.normalized()?,
		None => None
	};
	let (grant, client) = OauthGrants::find_by_id(path.id)
		.find_also_related(OauthClients)
		.filter(oauth_grants::Column::UserId.eq(user.id))
		.filter(oauth_grants::Column::RevokedAt.is_null())
		.one(&state.database)
		.await?
		.ok_or(GrantError::NotFound)?;
	let client = client.ok_or(GrantError::NotFound)?;
	let before = ClientLimits::from_column(grant.limits.as_ref());
	let mut changed: oauth_grants::ActiveModel = grant.into();
	changed.limits = Set(ClientLimits::to_column(limits.as_ref()));
	let grant = changed.update(&state.database).await?;
	if ClientLimits::widens(before.as_ref(), limits.as_ref()) {
		tracing::info!(
			user_id = user.id,
			grant = %grant.id,
			full = limits.is_none(),
			"an MCP client's limits were widened"
		);
		if limits.is_none() {
			admin_audit::note_alert(HighRisk {
				action: admin_alerts::FULL_ACCESS,
				object: format!("oauth_grant:{}", grant.id),
				details: json!({
					"grant_id": grant.id,
					"client": client.name,
				})
			});
		}
	}
	Ok(Json(GrantView::new(grant, client)))
}

pub(super) fn revoke_grant_doc(op: TransformOperation) -> TransformOperation {
	op.id("revokeOauthGrant")
		.summary("Disconnect an MCP client")
		.description(
			"Its access and refresh tokens stop working at once. Only your own clients. \
			 Needs a dashboard session."
		)
		.tag("oauth")
}

pub(super) async fn revoke_grant(
	State(state): State<ApiState>,
	RequirePlayer(user): RequirePlayer<0>,
	Path(path): Path<GrantPath>
) -> Result<StatusCode, GrantError> {
	let txn = state.database.begin().await?;
	let grant = OauthGrants::find_by_id(path.id)
		.filter(oauth_grants::Column::UserId.eq(user.id))
		.filter(oauth_grants::Column::RevokedAt.is_null())
		.one(&txn)
		.await?
		.ok_or(GrantError::NotFound)?;
	end_grant(&txn, grant.id).await?;
	txn.commit().await?;
	Ok(StatusCode::NO_CONTENT)
}
