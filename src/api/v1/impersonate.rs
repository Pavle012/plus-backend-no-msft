//! Lets administrators act as another player, mainly to try endpoints from the API docs.

use std::time::Duration;

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use entities::{prelude::*, sea_orm_active_enums::StaffAccessScope, user};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use tracing::info;
use uuid::Uuid;

use crate::api::{
	ApiState, admin_error_response,
	permissions::{RequirePlayer, perm},
	v0::account::{TokenAccess, mint_token},
	v1::staff_access::{Access, MAX_REASON_CHARS, reason, record},
};

const IMPERSONATION_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum ImpersonateError {
	#[error("No player with that UUID has signed in")]
	UnknownPlayer,
	#[error(
		"Give a reason of up to {} characters. It goes in the staff access log.",
		MAX_REASON_CHARS
	)]
	ReasonRequired,
	#[error("Unable to construct token: {0}")]
	Token(#[from] pasetors::errors::Error),
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for ImpersonateError {
	fn into_response(self) -> Response {
		admin_error_response(
			match self {
				Self::UnknownPlayer => StatusCode::NOT_FOUND,
				Self::ReasonRequired => StatusCode::BAD_REQUEST,
				Self::Token(_) | Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ImpersonationRequest {
	reason: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ImpersonationToken {
	/// A bearer token for the player, as `/login` would give them.
	token: String,
	expires_at: DateTime<Utc>,
}

fn doc(op: TransformOperation) -> TransformOperation {
	op.id("impersonatePlayer")
		.summary("Mint a token to act as a player")
		.description(
			"Mints a one hour bearer token for the player, carrying none of their \
			 roles, for trying endpoints as them. `reason` is required and goes in the \
			 staff access log. Requires `ADMINISTRATOR`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("The reason is missing or too long")
		})
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/admin/players/{uuid}/impersonate",
		post_with(self::impersonate, self::doc),
	)
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn impersonate(
	State(state): State<ApiState>,
	RequirePlayer(admin): RequirePlayer<{ perm::ADMINISTRATOR }>,
	Path(uuid): Path<Uuid>,
	Json(body): Json<ImpersonationRequest>,
) -> Result<Json<ImpersonationToken>, ImpersonateError> {
	let reason = reason(Some(&body.reason)).ok_or(ImpersonateError::ReasonRequired)?;
	let target = User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(&state.database)
		.await?
		.ok_or(ImpersonateError::UnknownPlayer)?;
	record(
		&state.database,
		StaffAccessScope::Impersonation,
		Access {
			staff_id: Some(admin.id),
			target_id: Some(target.id),
			reason: Some(reason),
			..Access::default()
		},
	)
	.await?;

	// A plain player token: never the target's dashboard roles.
	let expires_at = Utc::now() + IMPERSONATION_TTL;
	let token = mint_token(
		&state,
		target.minecraft_uuid,
		false,
		IMPERSONATION_TTL,
		TokenAccess::Player,
		None,
	)?;

	info!(
		admin = %admin.minecraft_uuid,
		target = %target.minecraft_uuid,
		"Minted an impersonation token"
	);
	Ok(Json(ImpersonationToken { token, expires_at }))
}
