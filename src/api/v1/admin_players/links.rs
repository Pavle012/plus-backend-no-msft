use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{linked_account, prelude::*, sea_orm_active_enums::LinkProvider};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, Set, SqlErr, sea_query::OnConflict};
use serde::Deserialize;
use uuid::Uuid;

use super::{AdminPlayerError, ManagePlayers, find_player};
use crate::api::{
	ApiState,
	support::{DiscordLinkSource, SupportError, after_discord_unlink},
	v0::cosmetics::grant::grant_link_unlocks,
};

const DISCORD_REFUSAL: &str = "Staff can't link Discord accounts. Use Send link button on one of the player's tickets so they link it themselves.";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LinkRequest {
	/// The account's id on the provider: a Discord user id.
	provider_user_id: String,
	username: Option<String>,
}

pub(super) fn link_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminLinkPlayerAccount")
		.summary("Link an account to a player")
		.description(
			"Links an outside account to the player without its OAuth flow, replacing \
			 any account they linked on that provider. Discord is refused with `400`: \
			 players link Discord themselves through the support link button. \
			 Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::CONFLICT.as_u16() }, String, _>(|res| {
			res.description("That account is linked to another player")
		})
}

pub(super) fn unlink_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminUnlinkPlayerAccount")
		.summary("Unlink a player's account")
		.description("Removes the player's linked account on that provider. Requires `MANAGE_PLAYERS`.")
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No such player, or nothing linked on that provider")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn link(
	State(state): State<ApiState>,
	_auth: ManagePlayers,
	Path((uuid, provider)): Path<(Uuid, LinkProvider)>,
	Json(body): Json<LinkRequest>,
) -> Result<StatusCode, AdminPlayerError> {
	if provider == LinkProvider::Discord {
		return Err(AdminPlayerError::Invalid(DISCORD_REFUSAL));
	}
	let provider_user_id = body.provider_user_id.trim().to_owned();
	let valid = match provider {
		LinkProvider::Discord => {
			(1..=20).contains(&provider_user_id.len())
				&& provider_user_id.bytes().all(|byte| byte.is_ascii_digit())
		}
	};
	if !valid {
		return Err(AdminPlayerError::Invalid("That is not a valid account id for the provider"));
	}
	let player = find_player(&state.database, uuid).await?;

	LinkedAccount::insert(linked_account::ActiveModel {
		user_id: Set(player.id),
		provider: Set(provider),
		provider_user_id: Set(provider_user_id),
		username: Set(body.username.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty())),
		linked_at: Set(Utc::now().fixed_offset()),
	})
	.on_conflict(
		OnConflict::columns([linked_account::Column::UserId, linked_account::Column::Provider])
			.update_columns([
				linked_account::Column::ProviderUserId,
				linked_account::Column::Username,
				linked_account::Column::LinkedAt,
			])
			.to_owned(),
	)
	.exec_without_returning(&state.database)
	.await
	.map_err(|error| match error.sql_err() {
		Some(SqlErr::UniqueConstraintViolation(_)) => {
			AdminPlayerError::Conflict("That account is linked to another player")
		}
		_ => error.into(),
	})?;
	grant_link_unlocks(&state, provider, &[player.id]).await?;

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn unlink(
	State(state): State<ApiState>,
	_auth: ManagePlayers,
	Path((uuid, provider)): Path<(Uuid, LinkProvider)>,
) -> Result<StatusCode, AdminPlayerError> {
	let player = find_player(&state.database, uuid).await?;
	let removed = if provider == LinkProvider::Discord {
		after_discord_unlink(&state, &player, None, DiscordLinkSource::Admin)
			.await
			.map_err(|error| match error {
				SupportError::Database(error) => AdminPlayerError::Database(error),
				other => AdminPlayerError::Database(DbErr::Custom(other.to_string())),
			})?
			.is_some()
	} else {
		LinkedAccount::delete_many()
			.filter(linked_account::Column::UserId.eq(player.id))
			.filter(linked_account::Column::Provider.eq(provider))
			.exec(&state.database)
			.await?
			.rows_affected
			> 0
	};
	if !removed {
		return Err(AdminPlayerError::Missing("Nothing is linked on that provider"));
	}
	Ok(StatusCode::NO_CONTENT)
}
