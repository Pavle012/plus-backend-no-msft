use std::collections::{HashMap, HashSet};

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::State,
	http::StatusCode,
	response::{IntoResponse, Response},
};
use entities::{
	cosmetic, linked_account, ownership_grant,
	prelude::*,
	sea_orm_active_enums::{
		CosmeticType, LinkProvider, OwnershipEventKind, TransactionProvider, TransactionStatus,
	},
	transaction, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
	QueryFilter, Set, TransactionTrait, prelude::Expr,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState, error_response,
		permissions::{Require, perm},
		v0::websocket::{send_to_owner_connections, structs::ClientBoundPacket, unequip_revoked},
	},
	database::{DatabaseUserExt, record_ownership_events},
	store::ownership::{self, Settled, Term},
};

const MAX_PLAYERS: usize = 500;
const MAX_COSMETICS: usize = 100;

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum GrantError {
	#[error("The requested cosmetic does not exist")]
	MissingCosmetic,
	#[error("At most {MAX_PLAYERS} players and {MAX_COSMETICS} cosmetics per request")]
	TooMany,
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for GrantError {
	fn into_response(self) -> Response {
		error_response(
			match self {
				Self::MissingCosmetic => StatusCode::NOT_FOUND,
				Self::TooMany => StatusCode::BAD_REQUEST,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("grantCosmetic")
		.summary("Grant a cosmetic to a player")
		.description("Grants cosmetic ownership to a player. Admin role required.")
		.tag("cosmetics")
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GrantRequest {
	player: Uuid,
	cosmetic_id: i32,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/grant", post_with(self::endpoint, self::endpoint_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_PLAYERS }>,
	Json(body): Json<GrantRequest>,
) -> Result<StatusCode, GrantError> {
	grant_cosmetics(&state, &[body.player], &[body.cosmetic_id]).await?;

	Ok(StatusCode::NO_CONTENT)
}

/// Grants every cosmetic to every player and tells any connected client.
/// Returns the granted ids, each group expanded to all its variants.
pub(in crate::api) async fn grant_cosmetics(
	state: &ApiState,
	players: &[Uuid],
	cosmetic_ids: &[i32],
) -> Result<Vec<i32>, GrantError> {
	check_size(players, cosmetic_ids)?;
	let players: HashSet<Uuid> = players.iter().copied().collect();

	let txn = state.database.begin().await?;
	let cosmetics = expand_groups(&txn, cosmetic_ids).await?;
	let mut ids: Vec<i32> = cosmetics.iter().map(|cosmetic| cosmetic.id).collect();
	ids.sort_unstable();

	if !ids.is_empty() {
		let mut player_ids = Vec::with_capacity(players.len());
		for &player_uuid in &players {
			player_ids.push(User::get_or_create(&txn, player_uuid).await?.id);
		}
		player_ids.sort_unstable();
		ownership::lock_players(&txn, player_ids.iter().copied()).await?;
		for player_id in player_ids {
			record_grant(
				&txn,
				player_id,
				&ids,
				TransactionProvider::AdminGrant,
				json!({ "reason": "admin_grant" }),
			)
			.await?;
		}
	}

	txn.commit().await?;

	if !ids.is_empty() {
		let (cosmetic_ids, emote_ids) = split_emotes(cosmetics.iter());
		for player in players {
			notify(state, player, &cosmetic_ids, &emote_ids, false).await;
		}
	}

	Ok(ids)
}

/// Takes the cosmetics away from each player, whatever granted them, paid
/// grants included. Returns what each player lost; players who never logged
/// in or owned none of it are left out.
pub(in crate::api) async fn revoke_cosmetics(
	state: &ApiState,
	players: &[Uuid],
	cosmetic_ids: &[i32],
) -> Result<HashMap<Uuid, Vec<i32>>, GrantError> {
	check_size(players, cosmetic_ids)?;

	let txn = state.database.begin().await?;
	let cosmetics: HashMap<i32, cosmetic::Model> = expand_groups(&txn, cosmetic_ids)
		.await?
		.into_iter()
		.map(|cosmetic| (cosmetic.id, cosmetic))
		.collect();
	let ids: Vec<i32> = cosmetics.keys().copied().collect();

	let found = if ids.is_empty() {
		Vec::new()
	} else {
		User::find()
			.filter(user::Column::MinecraftUuid.is_in(players.iter().copied()))
			.all(&txn)
			.await?
	};

	ownership::lock_players(&txn, found.iter().map(|player| player.id)).await?;
	let mut removed = HashMap::new();
	for player in found {
		OwnershipGrant::update_many()
			.col_expr(ownership_grant::Column::Active, Expr::value(false))
			.filter(ownership_grant::Column::PlayerId.eq(player.id))
			.filter(ownership_grant::Column::CosmeticId.is_in(ids.clone()))
			.filter(ownership_grant::Column::Active.eq(true))
			.exec(&txn)
			.await?;

		let mut gone: Vec<i32> = ownership::settle(&txn, player.id, &ids)
			.await?
			.into_iter()
			.filter(|(_, settled)| *settled == Settled::Removed)
			.map(|(id, _)| id)
			.collect();
		if gone.is_empty() {
			continue;
		}
		gone.sort_unstable();

		record_ownership_events(
			&txn,
			player.id,
			&gone,
			OwnershipEventKind::Revoked,
			TransactionProvider::AdminGrant,
			None,
			None,
			None,
		)
		.await?;
		removed.insert(player.minecraft_uuid, gone);
	}

	txn.commit().await?;

	let split: HashMap<Uuid, (Vec<i32>, Vec<i32>)> = removed
		.iter()
		.map(|(player, gone)| {
			(*player, split_emotes(gone.iter().filter_map(|id| cosmetics.get(id))))
		})
		.collect();
	let unequip = split
		.iter()
		.map(|(player, (cosmetic_ids, _))| (*player, cosmetic_ids.clone()))
		.collect();
	unequip_revoked(state, &unequip).await;
	for (player, (cosmetic_ids, emote_ids)) in split {
		notify(state, player, &cosmetic_ids, &emote_ids, true).await;
	}

	Ok(removed)
}

/// Grants a cosmetic, and the rest of its group, inside `txn`, returning
/// `(cosmetic_ids, emote_ids)` to [`notify`] with once it commits.
pub(in crate::api) async fn grant_in(
	txn: &DatabaseTransaction,
	player_id: i32,
	cosmetic_id: i32,
	provider: TransactionProvider,
	metadata: Value,
) -> Result<(Vec<i32>, Vec<i32>), GrantError> {
	let cosmetics = expand_groups(txn, &[cosmetic_id]).await?;
	let ids: Vec<i32> = cosmetics.iter().map(|cosmetic| cosmetic.id).collect();
	record_grant(txn, player_id, &ids, provider, metadata).await?;
	Ok(split_emotes(cosmetics.iter()))
}

async fn record_grant(
	txn: &impl ConnectionTrait,
	player_id: i32,
	ids: &[i32],
	provider: TransactionProvider,
	metadata: Value,
) -> Result<(), DbErr> {
	let transaction = transaction::ActiveModel {
		player_id: Set(player_id),
		provider: Set(provider.clone()),
		provider_transaction_id: Set(None),
		status: Set(TransactionStatus::Completed),
		raw_metadata: Set(metadata),
		..Default::default()
	}
	.insert(txn)
	.await?;

	// Owned for good, including over a rental the player already holds.
	ownership::record(
		txn,
		player_id,
		ids,
		provider.clone(),
		Some(transaction.id),
		None,
		Term::Permanent,
	)
	.await?;
	ownership::settle(txn, player_id, ids).await?;

	record_ownership_events(
		txn,
		player_id,
		ids,
		OwnershipEventKind::Granted,
		provider,
		Some(transaction.id),
		None,
		None,
	)
	.await
}

fn check_size(players: &[Uuid], cosmetic_ids: &[i32]) -> Result<(), GrantError> {
	if players.len() > MAX_PLAYERS || cosmetic_ids.len() > MAX_COSMETICS {
		return Err(GrantError::TooMany);
	}
	Ok(())
}

/// The cosmetics behind these ids, each grouped one bringing its whole group.
async fn expand_groups(
	db: &impl ConnectionTrait,
	cosmetic_ids: &[i32],
) -> Result<Vec<cosmetic::Model>, GrantError> {
	let requested: HashSet<i32> = cosmetic_ids.iter().copied().collect();
	if requested.is_empty() {
		return Ok(Vec::new());
	}

	let found = Cosmetic::find()
		.filter(cosmetic::Column::Id.is_in(requested.iter().copied()))
		.all(db)
		.await?;
	if found.len() != requested.len() {
		return Err(GrantError::MissingCosmetic);
	}

	let groups: HashSet<i32> = found.iter().filter_map(|cosmetic| cosmetic.group_id).collect();
	let mut cosmetics: HashMap<i32, cosmetic::Model> = if groups.is_empty() {
		HashMap::new()
	} else {
		Cosmetic::find()
			.filter(cosmetic::Column::GroupId.is_in(groups))
			.all(db)
			.await?
			.into_iter()
			.map(|cosmetic| (cosmetic.id, cosmetic))
			.collect()
	};
	cosmetics.extend(found.into_iter().map(|cosmetic| (cosmetic.id, cosmetic)));

	Ok(cosmetics.into_values().collect())
}

pub(in crate::api) fn split_emotes<'a>(cosmetics: impl Iterator<Item = &'a cosmetic::Model>) -> (Vec<i32>, Vec<i32>) {
	let (emotes, cosmetics): (Vec<_>, Vec<_>) =
		cosmetics.partition(|cosmetic| matches!(cosmetic.r#type, CosmeticType::Emote));
	(
		cosmetics.into_iter().map(|cosmetic| cosmetic.id).collect(),
		emotes.into_iter().map(|cosmetic| cosmetic.id).collect(),
	)
}

/// Tells each player's clients about the cosmetics they were just given,
/// keyed by player id. Runs after the grants are committed, so a failure is
/// only logged.
pub(in crate::api) async fn notify_given(state: &ApiState, given: &HashMap<i32, Vec<i32>>) {
	if let Err(error) = try_notify_given(state, given).await {
		tracing::warn!(%error, "could not notify players of given cosmetics");
	}
}

async fn try_notify_given(
	state: &ApiState,
	given: &HashMap<i32, Vec<i32>>,
) -> Result<(), DbErr> {
	if given.is_empty() {
		return Ok(());
	}
	let ids: HashSet<i32> = given.values().flatten().copied().collect();
	let cosmetics: HashMap<i32, cosmetic::Model> = Cosmetic::find()
		.filter(cosmetic::Column::Id.is_in(ids))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|cosmetic| (cosmetic.id, cosmetic))
		.collect();
	for player in User::find()
		.filter(user::Column::Id.is_in(given.keys().copied()))
		.all(&state.database)
		.await?
	{
		let (cosmetic_ids, emote_ids) =
			split_emotes(given[&player.id].iter().filter_map(|id| cosmetics.get(id)));
		notify(state, player.minecraft_uuid, &cosmetic_ids, &emote_ids, false).await;
	}
	Ok(())
}

pub(in crate::api) async fn notify(
	state: &ApiState,
	player: Uuid,
	cosmetic_ids: &[i32],
	emote_ids: &[i32],
	revoked: bool,
) {
	send_to_owner_connections(&state.realtime, player, || {
		ClientBoundPacket::OwnershipUpdated {
			player,
			cosmetic_ids: cosmetic_ids.to_vec(),
			emote_ids: emote_ids.to_vec(),
			revoked,
		}
	})
	.await;
}

/// Grants every enabled cosmetic unlocked by linking `provider` to every
/// player who has linked it.
pub(in crate::api) async fn backfill_link_unlocks(
	state: &ApiState,
	provider: LinkProvider,
) -> Result<(), DbErr> {
	let linked: Vec<i32> = LinkedAccount::find()
		.filter(linked_account::Column::Provider.eq(provider))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|link| link.user_id)
		.collect();
	// Chunks keep each transaction's player locks short and its binds under
	// PostgreSQL's limit.
	for chunk in linked.chunks(1000) {
		grant_link_unlocks(state, provider, chunk).await?;
	}
	Ok(())
}

/// Grants every enabled cosmetic unlocked by linking `provider` to those of
/// `player_ids` that don't hold a link grant for it yet, then tells their
/// clients. A purchase doesn't count, so a later refund keeps the item.
pub(in crate::api) async fn grant_link_unlocks(
	state: &ApiState,
	provider: LinkProvider,
	player_ids: &[i32],
) -> Result<(), DbErr> {
	if player_ids.is_empty() {
		return Ok(());
	}
	let txn = state.database.begin().await?;
	let cosmetics = Cosmetic::find()
		.filter(cosmetic::Column::UnlockLink.eq(provider))
		.filter(cosmetic::Column::Enabled.eq(true))
		.filter(super::in_enabled_group())
		.all(&txn)
		.await?;
	if cosmetics.is_empty() {
		return Ok(());
	}
	let ids: Vec<i32> = cosmetics.iter().map(|cosmetic| cosmetic.id).collect();

	ownership::lock_players(&txn, player_ids.iter().copied()).await?;
	let owned: HashSet<(i32, i32)> = OwnershipGrant::find()
		.filter(ownership_grant::Column::PlayerId.is_in(player_ids.iter().copied()))
		.filter(ownership_grant::Column::CosmeticId.is_in(ids.clone()))
		.filter(ownership_grant::Column::Provider.eq(TransactionProvider::AccountLink))
		.filter(ownership_grant::Column::Active.eq(true))
		.all(&txn)
		.await?
		.into_iter()
		.map(|row| (row.player_id, row.cosmetic_id))
		.collect();
	let uuids: HashMap<i32, Uuid> = User::find()
		.filter(user::Column::Id.is_in(player_ids.iter().copied()))
		.all(&txn)
		.await?
		.into_iter()
		.map(|player| (player.id, player.minecraft_uuid))
		.collect();

	let mut granted = Vec::new();
	for &player_id in player_ids {
		let missing: Vec<&cosmetic::Model> =
			cosmetics.iter().filter(|cosmetic| !owned.contains(&(player_id, cosmetic.id))).collect();
		let Some(&uuid) = uuids.get(&player_id) else { continue };
		if missing.is_empty() {
			continue;
		}
		let missing_ids: Vec<i32> = missing.iter().map(|cosmetic| cosmetic.id).collect();
		record_grant(
			&txn,
			player_id,
			&missing_ids,
			TransactionProvider::AccountLink,
			json!({ "reason": "account_link", "provider": provider }),
		)
		.await?;
		granted.push((uuid, split_emotes(missing.into_iter())));
	}
	txn.commit().await?;

	for (uuid, (cosmetic_ids, emote_ids)) in granted {
		notify(state, uuid, &cosmetic_ids, &emote_ids, false).await;
	}
	Ok(())
}
