use aide::{
	axum::{
		ApiRouter,
		routing::{delete_with, patch_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{game_sessions, prelude::*, sea_orm_active_enums::GameLoader};
use schemars::JsonSchema;
use sea_orm::{ActiveModelTrait, ActiveValue, EntityTrait, Set};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{SessionError, invites::expire_invites_for_sessions, load_session, session_ttl};
use crate::api::{
	ApiState,
	v0::{
		account::{AuthenticatedPlayer, mods::valid_version},
		social::activity::refresh_hosted,
	},
	v1::party::cancel_hosted_joins_for_session,
};

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateSessionRequest {
	eos_session_id: Option<String>,
	minecraft_version: Option<String>,
	loader: Option<GameLoader>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateSessionRequest {
	eos_session_id: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SessionResponse {
	id: Uuid,
	eos_session_id: Option<String>,
	expires_at: DateTime<FixedOffset>,
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createGameSession")
		.summary("Host a multiplayer session")
		.description(
			"Registers a session the caller is hosting so friend invites can \
			 be sent for it. The actual P2P transport is established \
			 client-side over EOS; this only tracks invite lifecycle.",
		)
		.tag("sessions")
}

fn close_doc(op: TransformOperation) -> TransformOperation {
	op.id("closeGameSession")
		.summary("Close a hosted session early")
		.tag("sessions")
}

fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateGameSession")
		.summary("Set a hosted session's EOS session id")
		.description(
			"The EOS P2P socket a session is reachable on can only be derived \
			 once the session has been created (its id seeds the socket name), \
			 so the host backfills it here right after creation.",
		)
		.tag("sessions")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/", post_with(self::create, self::create_doc))
		.api_route("/{id}", delete_with(self::close, self::close_doc))
		.api_route("/{id}", patch_with(self::update, self::update_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn create(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Json(body): Json<CreateSessionRequest>,
) -> Result<(StatusCode, Json<SessionResponse>), SessionError> {
	let expires_at = Utc::now() + session_ttl();

	let session = GameSessions::insert(game_sessions::ActiveModel {
		id: Set(Uuid::now_v7()),
		host_id: Set(player.id),
		eos_session_id: Set(body.eos_session_id),
		created_at: ActiveValue::NotSet,
		expires_at: Set(expires_at.into()),
		minecraft_version: Set(body.minecraft_version.filter(|version| valid_version(version))),
		loader: Set(body.loader),
	})
	.exec_with_returning(&state.database)
	.await?;
	refresh_hosted(&state, &player).await;

	Ok((
		StatusCode::CREATED,
		Json(SessionResponse {
			id: session.id,
			eos_session_id: session.eos_session_id,
			expires_at: session.expires_at,
		}),
	))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn update(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Path(id): Path<Uuid>,
	Json(body): Json<UpdateSessionRequest>,
) -> Result<Json<SessionResponse>, SessionError> {
	let session = load_session(&state, id).await?;
	if session.host_id != player.id {
		return Err(SessionError::NotHost);
	}

	let mut active: game_sessions::ActiveModel = session.into();
	active.eos_session_id = Set(Some(body.eos_session_id));
	let session = active.update(&state.database).await?;

	Ok(Json(SessionResponse {
		id: session.id,
		eos_session_id: session.eos_session_id,
		expires_at: session.expires_at,
	}))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn close(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Path(id): Path<Uuid>,
) -> Result<StatusCode, SessionError> {
	let session = load_session(&state, id).await?;
	if session.host_id != player.id {
		return Err(SessionError::NotHost);
	}

	// Ended in place rather than deleted: event requirements count hosted time.
	let mut active: game_sessions::ActiveModel = session.into();
	active.expires_at = Set(Utc::now().into());
	active.update(&state.database).await?;
	cancel_hosted_joins_for_session(&state, id).await;
	expire_invites_for_sessions(&state, vec![id]).await?;
	refresh_hosted(&state, &player).await;

	Ok(StatusCode::NO_CONTENT)
}
