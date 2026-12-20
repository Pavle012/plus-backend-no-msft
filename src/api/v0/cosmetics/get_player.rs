use std::{collections::HashMap, sync::Arc};

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Query, State},
	http::StatusCode,
	response::IntoResponse,
};
use chrono::{DateTime, FixedOffset};
use entities::{
	player_equipped_cosmetic, player_owned_cosmetic, prelude::*,
	sea_orm_active_enums::CosmeticType, user,
};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait as _, DbErr, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::api::{
	ApiState,
	v0::{
		account::OptionalAuthenticationExtractor,
		cosmetics::{
			Catalog, CosmeticInfo, EmoteInfo, EquippedCosmetics, group_cosmetics,
			may_wear_anything,
		},
	},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum ResponseError {
	#[error("Authentication was not given, so a player query parameter is required")]
	PlayerRequired,
	#[error("Unable to fetch user data from database: {0}")]
	DatabaseFetch(#[from] DbErr),
	#[error("Unable to fetch the cosmetic catalog from database: {0}")]
	Catalog(#[from] Arc<DbErr>),
	#[error("Unable to read assets from object storage: {0}")]
	S3(#[from] s3::error::S3Error),
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("getPlayerCosmetics")
		.summary("Get a player's cosmetic status")
		.description(
			"Lists a player's equipped cosmetics. Every cosmetic they own, or \
			 may wear through a role, is included only when the request is \
			 authenticated as that player; for anyone else the listing is narrowed \
			 to what they currently wear.",
		)
		.tag("cosmetics")
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description(
				"Authentication was not given, so a player query parameter is required",
			)
		})
		.response_with::<{ StatusCode::INTERNAL_SERVER_ERROR.as_u16() }, String, _>(
			|res| {
				res.description(
					"An internal server error occurred while trying to fetch cosmetics",
				)
			},
		)
}

impl IntoResponse for ResponseError {
	fn into_response(self) -> axum::response::Response {
		crate::api::error_response(
			match self {
				ResponseError::PlayerRequired => StatusCode::BAD_REQUEST,
				ResponseError::S3(_) => StatusCode::INTERNAL_SERVER_ERROR,
				ResponseError::DatabaseFetch(_) | ResponseError::Catalog(_) => {
					StatusCode::INTERNAL_SERVER_ERROR
				}
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct QueryParams {
	/// The UUID of the player to look up the cosmetics of. This is only
	/// optional if authentication is passed instead.
	#[serde(default)]
	#[schemars(example = &"f7c77d99-9f15-4a66-a87d-c4a51ef30d19")]
	player: Option<Uuid>,
}

/// Information about the player's cosmetics
#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct Response {
	cosmetics: Vec<CosmeticInfo>,
	emotes: Vec<EmoteInfo>,
	equipped: EquippedCosmetics,
	particle_color: Option<i32>,
	/// Rentals, by cosmetic or emote id, with when each runs out. Anything
	/// not listed is owned for good or wearable through a role.
	expiring: HashMap<i32, DateTime<FixedOffset>>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/player", get_with(self::endpoint, self::endpoint_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
	OptionalAuthenticationExtractor(authenticated): OptionalAuthenticationExtractor,
	Query(query): Query<QueryParams>,
) -> Result<Json<Response>, ResponseError> {
	let mut response = Response::default();
	let Some(uuid) = query.player.or(authenticated) else {
		return Err(ResponseError::PlayerRequired);
	};
	let is_self = Some(uuid) == authenticated;

	{
		let Some(target) = User::find()
			.filter(user::Column::MinecraftUuid.eq(uuid))
			.one(&state.database)
			.await?
		else {
			return Ok(Json(response));
		};

		response.particle_color = target.particle_color;

		response.equipped.extend(
			PlayerEquippedCosmetic::find()
				.filter(player_equipped_cosmetic::Column::PlayerId.eq(target.id))
				.all(&state.database)
				.await?
				.into_iter()
				.map(|equipment| (equipment.slot, equipment.cosmetic_id)),
		);

		let owned = PlayerOwnedCosmetic::find()
			.filter(player_owned_cosmetic::Column::PlayerId.eq(target.id))
			.all(&state.database)
			.await?;
		let wears_anything = UserRole::find()
			.filter(may_wear_anything(target.id))
			.one(&state.database)
			.await?
			.is_some();

		// No enabled check here: a cosmetic the player owns is theirs for good.
		let owned_ids = owned.iter().map(|row| row.cosmetic_id).collect::<Vec<_>>();
		let catalog = Catalog::with(&state, &owned_ids).await?;
		let mut ids = if wears_anything {
			catalog.rows.keys().copied().collect()
		} else {
			owned_ids
		};
		if !is_self {
			ids.retain(|id| response.equipped.values().any(|equipped| equipped == id));
		}
		ids.sort_unstable();
		response.expiring = owned
			.into_iter()
			.filter(|row| ids.binary_search(&row.cosmetic_id).is_ok())
			.filter_map(|row| Some((row.cosmetic_id, row.expires_at?)))
			.collect();
		let cosmetics = catalog.rows(&ids);

		let mut rows = Vec::with_capacity(cosmetics.len());
		let mut emote_tasks = JoinSet::new();
		for (cosmetic, asset, cover_asset, allowed_slots) in cosmetics {
			if matches!(cosmetic.r#type, CosmeticType::Emote) {
				let asset_cache = state.asset_cache.clone();
				let s3_bucket = state.s3_bucket.clone();
				let public_url = state.s3_public_url.clone();
				emote_tasks.spawn(async move {
					EmoteInfo::from_db_model(
						&cosmetic,
						asset.as_ref(),
						asset_cache,
						s3_bucket,
						&public_url,
					)
					.await
				});
				continue;
			}

			rows.push((cosmetic, asset, cover_asset, allowed_slots));
		}

		response.cosmetics = group_cosmetics(
			rows,
			&catalog.groups,
			state.asset_cache.clone(),
			state.s3_bucket.clone(),
			&state.s3_public_url,
		)
		.await?;

		response.emotes.extend(
			emote_tasks
				.join_all()
				.await
				.into_iter()
				.collect::<Result<Vec<_>, _>>()?,
		);
	};

	Ok(Json(response))
}
