use aide::{axum::routing::get_with, transform::TransformOperation};
use axum::{Json, extract::{Path, State}};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use serde::Serialize;
use uuid::Uuid;

use entities::sea_orm_active_enums::LinkProvider;

use super::{PlayerError, mojang::fetch_profile_by_username};
use crate::{
	api::{
		ApiState, permissions::{Require, perm},
		v0::account::AuthenticatedPlayer,
	},
	database::DatabaseUserExt,
};

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("lookupPlayerByUsername")
		.summary("Look up a player by username")
		.description(
			"Resolves a case-insensitive exact username match to a player \
			 UUID. Falls back to Mojang if the player hasn't logged into \
			 PolyPlus yet, so they can still be looked up (e.g. to friend \
			 them). 404 if the username doesn't correspond to any Minecraft \
			 account.",
		)
		.tag("players")
}

fn by_link_doc(op: TransformOperation) -> TransformOperation {
	op.id("lookupPlayerByLinkedAccount")
		.summary("Look up a player by a linked account")
		.description(
			"Resolves a provider user id (e.g. a Discord user id) to the \
			 player who linked it. 404 if nobody has. Requires `VIEW_PLAYERS`.",
		)
		.tag("players")
}

#[derive(Debug, Serialize, JsonSchema)]
struct LinkedPlayer {
	id: Uuid,
	username: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct LookupResponse {
	pub id: Uuid,
	pub username: String,
}

pub(super) fn router() -> aide::axum::ApiRouter<ApiState> {
	aide::axum::ApiRouter::new()
		.api_route(
			"/by-username/{username}",
			get_with(self::endpoint, self::endpoint_doc),
		)
		.api_route(
			"/by-link/{provider}/{provider_user_id}",
			get_with(self::by_link, self::by_link_doc),
		)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn by_link(
	State(state): State<ApiState>,
	_auth: Require<{ perm::VIEW_PLAYERS }>,
	Path((provider, provider_user_id)): Path<(LinkProvider, String)>,
) -> Result<Json<LinkedPlayer>, PlayerError> {
	use entities::{linked_account, prelude::*};

	let (_, player) = LinkedAccount::find()
		.filter(linked_account::Column::Provider.eq(provider))
		.filter(linked_account::Column::ProviderUserId.eq(provider_user_id))
		.find_also_related(User)
		.one(&state.database)
		.await?
		.ok_or(PlayerError::PlayerMissing)?;
	let player = player.ok_or(PlayerError::PlayerMissing)?;

	Ok(Json(LinkedPlayer {
		id: player.minecraft_uuid,
		username: player.username,
	}))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
	AuthenticatedPlayer(_player): AuthenticatedPlayer,
	Path(username): Path<String>,
) -> Result<Json<LookupResponse>, PlayerError> {
	Ok(Json(resolve_username(&state, &username).await?))
}

/// Resolves a username to the player behind it, creating the player row from
/// the Mojang profile when they have never logged into PolyPlus.
pub(in crate::api) async fn resolve_username(
	state: &ApiState,
	username: &str,
) -> Result<LookupResponse, PlayerError> {
	use entities::{prelude::*, user};

	let existing = User::find()
		.filter(user::Column::Username.is_not_null())
		// Exact, case-insensitive: `ILIKE` would read `_` and `%` in a name as
		// wildcards, and this decides who receives a role.
		.filter(Expr::cust_with_values("lower(username) = lower($1)", [username]))
		.one(&state.database)
		.await?;

	if let Some(player) = existing {
		return Ok(LookupResponse {
			id: player.minecraft_uuid,
			username: player.username.expect("filtered to non-null above"),
		});
	}

	let profile = fetch_profile_by_username(&state.client, username)
		.await
		.ok()
		.flatten()
		.ok_or(PlayerError::PlayerMissing)?;

	let player = User::get_or_create(&state.database, profile.id).await?;
	if player.username.as_deref() != Some(profile.name.as_str()) {
		User::set_username(&state.database, player.id, &profile.name).await?;
	}

	Ok(LookupResponse {
		id: profile.id,
		username: profile.name,
	})
}
