use std::{
	collections::{HashMap, HashSet},
	sync::Arc,
};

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
use entities::{
	cosmetic, player_equipped_cosmetic, prelude::*, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, DbErr, EntityTrait, QueryFilter, QuerySelect, Select,
	sea_query::{Expr, Query as SubQuery, extension::postgres::PgFunc},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	state::PlayerRuntimeState,
	v0::{
		account::OptionalAuthenticationExtractor,
		cosmetics::{Catalog, CosmeticInfo, Groups, group_cosmetics, may_wear},
	},
};

const MAX_IDS: usize = 100;

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum ResponseError {
	#[error("No cosmetic ids were given")]
	NoIds,
	#[error("At most {} cosmetic ids can be looked up at once", MAX_IDS)]
	TooManyIds,
	#[error("The ids must be a comma-separated list of cosmetic ids")]
	Malformed,
	#[error("Unable to fetch cosmetic data from database: {0}")]
	DatabaseFetch(#[from] DbErr),
	#[error("Unable to fetch the cosmetic catalog from database: {0}")]
	Catalog(#[from] Arc<DbErr>),
	#[error("Unable to read assets from object storage: {0}")]
	S3(#[from] s3::error::S3Error),
}

impl IntoResponse for ResponseError {
	fn into_response(self) -> axum::response::Response {
		crate::api::error_response(
			match self {
				Self::NoIds | Self::TooManyIds | Self::Malformed => {
					StatusCode::BAD_REQUEST
				}
				Self::DatabaseFetch(_) | Self::Catalog(_) | Self::S3(_) => {
					StatusCode::INTERNAL_SERVER_ERROR
				}
			},
			self,
		)
	}
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("getCosmeticDefinitions")
		.summary("Look up cosmetics by id")
		.description(
			"Returns the definitions of the given cosmetic variant ids in the same \
			 shape as the cosmetic list, including variants the list leaves out. \
			 A hidden cosmetic is only returned while someone has it equipped, or \
			 when the request is authenticated as a player who may wear it. Unknown \
			 ids are left out.",
		)
		.tag("cosmetics")
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description(
				"No ids were given, more than 100 were given, or the list is malformed",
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

#[derive(Debug, Deserialize, JsonSchema)]
struct QueryParams {
	#[serde(default)]
	#[schemars(
		description = "Comma-separated cosmetic variant ids, at most 100",
		example = &"12,40,41"
	)]
	ids: String,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct Response {
	cosmetics: Vec<CosmeticInfo>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/definitions", get_with(self::endpoint, self::endpoint_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
	OptionalAuthenticationExtractor(authenticated): OptionalAuthenticationExtractor,
	Query(query): Query<QueryParams>,
) -> Result<Json<Response>, ResponseError> {
	let ids = parse_ids(&query.ids)?;

	let catalog = Catalog::of(&state).await?;
	let groups = &catalog.groups;
	let found = catalog
		.rows(&ids)
		.into_iter()
		.map(|(cosmetic, asset, cover, slots)| (cosmetic, (asset, cover, slots)))
		.collect::<Vec<_>>();

	let hidden = hidden_ids(&found, groups);
	let shared = if hidden.is_empty() {
		HashSet::new()
	} else {
		shared_hidden(&state, authenticated, &hidden).await?
	};

	let rows = visible_rows(found, groups, &shared)
		.into_iter()
		.map(|(cosmetic, (asset, cover, slots))| (cosmetic, asset, cover, slots))
		.collect();
	let cosmetics = group_cosmetics(
		rows,
		groups,
		state.asset_cache.clone(),
		state.s3_bucket.clone(),
		&state.s3_public_url,
	)
	.await?;

	Ok(Json(Response { cosmetics }))
}

fn parse_ids(raw: &str) -> Result<Vec<i32>, ResponseError> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Err(ResponseError::NoIds);
	}

	let parts: Vec<&str> = raw.split(',').collect();
	if parts.len() > MAX_IDS {
		return Err(ResponseError::TooManyIds);
	}

	let mut ids = Vec::with_capacity(parts.len());
	for part in parts {
		let id = part
			.trim()
			.parse::<i32>()
			.map_err(|_| ResponseError::Malformed)?;
		if !ids.contains(&id) {
			ids.push(id);
		}
	}
	Ok(ids)
}

fn publicly_listed(cosmetic: &cosmetic::Model, groups: &Groups) -> bool {
	cosmetic.enabled
		&& cosmetic
			.group_id
			.is_none_or(|id| groups.get(&id).is_some_and(|(group, _)| group.enabled))
}

fn hidden_ids<T>(found: &[(cosmetic::Model, T)], groups: &Groups) -> Vec<i32> {
	found
		.iter()
		.map(|(cosmetic, _)| cosmetic)
		.filter(|cosmetic| !publicly_listed(cosmetic, groups))
		.map(|cosmetic| cosmetic.id)
		.collect()
}

fn visible_rows<T>(
	found: Vec<(cosmetic::Model, T)>,
	groups: &Groups,
	shared: &HashSet<i32>,
) -> Vec<(cosmetic::Model, T)> {
	found
		.into_iter()
		.filter(|(cosmetic, _)| {
			publicly_listed(cosmetic, groups) || shared.contains(&cosmetic.id)
		})
		.collect()
}

fn worn_live(
	runtime: &HashMap<Uuid, Box<PlayerRuntimeState>>,
	hidden: &[i32],
) -> HashSet<i32> {
	runtime
		.values()
		.flat_map(|player| player.equipped.values())
		.filter(|id| hidden.contains(id))
		.copied()
		.collect()
}

fn worn_among(ids: Vec<i32>) -> Select<Cosmetic> {
	let worn = SubQuery::select()
		.expr(Expr::val(1))
		.from(player_equipped_cosmetic::Entity)
		.and_where(
			Expr::col((
				player_equipped_cosmetic::Entity,
				player_equipped_cosmetic::Column::CosmeticId,
			))
			.equals((cosmetic::Entity, cosmetic::Column::Id)),
		)
		.to_owned();
	Cosmetic::find()
		.select_only()
		.column(cosmetic::Column::Id)
		.filter(cosmetic::Column::Id.into_expr().eq(PgFunc::any(ids)))
		.filter(Expr::exists(worn))
}

async fn shared_hidden(
	state: &ApiState,
	authenticated: Option<Uuid>,
	hidden: &[i32],
) -> Result<HashSet<i32>, DbErr> {
	let mut shared = worn_live(&*state.realtime.player_runtime.read().await, hidden);

	let unseen =
		hidden.iter().copied().filter(|id| !shared.contains(id)).collect::<Vec<_>>();
	if !unseen.is_empty() {
		shared.extend(worn_among(unseen).into_tuple::<i32>().all(&state.database).await?);
	}

	if let Some(uuid) = authenticated
		&& let Some(player) = User::find()
			.filter(user::Column::MinecraftUuid.eq(uuid))
			.one(&state.database)
			.await?
	{
		shared.extend(
			Cosmetic::find()
				.select_only()
				.column(cosmetic::Column::Id)
				.filter(may_wear(player.id))
				.filter(cosmetic::Column::Id.into_expr().eq(PgFunc::any(hidden.to_vec())))
				.into_tuple::<i32>()
				.all(&state.database)
				.await?,
		);
	}

	Ok(shared)
}

#[cfg(test)]
mod tests {
	use std::collections::{HashMap, HashSet};

	use axum::{http::StatusCode, response::IntoResponse};
	use entities::{
		cosmetic, cosmetic_group,
		sea_orm_active_enums::{BodySlot, CosmeticType},
	};
	use uuid::Uuid;

	use super::{
		Groups, MAX_IDS, Response, ResponseError, hidden_ids, parse_ids, visible_rows, worn_live,
	};
	use crate::api::state::PlayerRuntimeState;

	fn cosmetic(id: i32, enabled: bool, group_id: Option<i32>) -> (cosmetic::Model, ()) {
		(cosmetic::Model { enabled, group_id, ..super::super::tests::cosmetic(id, CosmeticType::Cape) }, ())
	}

	fn groups() -> Groups {
		let group = |id, enabled| {
			let name = format!("Group {id}");
			let (created_at, updated_at) = (Default::default(), Default::default());
			let model = cosmetic_group::Model { id, r#type: CosmeticType::Cape, name, enabled, created_at, updated_at };
			(id, (model, vec![BodySlot::Cape]))
		};
		HashMap::from([group(1, true), group(2, false)])
	}

	fn ids(rows: &[(cosmetic::Model, ())]) -> Vec<i32> {
		rows.iter().map(|(c, _)| c.id).collect()
	}

	#[test]
	fn id_lists_are_bounded_and_well_formed() {
		assert_eq!(parse_ids("1, 2,3,2").ok(), Some(vec![1, 2, 3]));
		let list = |count: i32| (1..=count).map(|id| id.to_string()).collect::<Vec<_>>().join(",");
		assert_eq!(parse_ids(&list(MAX_IDS as i32)).map(|ids| ids.len()).ok(), Some(MAX_IDS));
		assert!(matches!(parse_ids(&list(MAX_IDS as i32 + 1)), Err(ResponseError::TooManyIds)));
		for raw in ["1,,2", "1,a", "1;2", "1,", "99999999999"] {
			assert!(matches!(parse_ids(raw), Err(ResponseError::Malformed)), "{raw}");
		}
		for raw in ["", "  "] {
			assert!(matches!(parse_ids(raw), Err(ResponseError::NoIds)));
		}
		for error in [ResponseError::TooManyIds, ResponseError::Malformed, ResponseError::NoIds] {
			assert_eq!(error.into_response().status(), StatusCode::BAD_REQUEST);
		}
		assert_eq!(serde_json::to_value(Response::default()).unwrap(), serde_json::json!({ "cosmetics": [] }));
	}

	#[test]
	fn hidden_cosmetics_are_returned_only_while_someone_wears_them() {
		let groups = groups();
		let wearing = |ids: &[i32]| {
			let equipped = ids.iter().zip([BodySlot::Cape, BodySlot::Hat]).map(|(id, slot)| (slot, *id)).collect();
			HashMap::from([(Uuid::new_v4(), Box::new(PlayerRuntimeState { equipped, ..Default::default() }))])
		};
		let found = || vec![cosmetic(10, true, None), cosmetic(11, true, Some(1)), cosmetic(20, false, None), cosmetic(21, true, Some(2))];

		let hidden = hidden_ids(&found(), &groups);
		assert_eq!(hidden, [20, 21]);
		assert!(hidden_ids(&found()[..2], &groups).is_empty());
		assert_eq!(ids(&visible_rows(found(), &groups, &HashSet::new())), [10, 11]);
		let shared = worn_live(&wearing(&[20, 21]), &hidden);
		assert_eq!(ids(&visible_rows(found(), &groups, &shared)), [10, 11, 20, 21]);
		let shared = worn_live(&wearing(&[10, 99]), &hidden);
		assert!(shared.is_empty());
		assert_eq!(ids(&visible_rows(found(), &groups, &HashSet::from([404, 405]))), [10, 11]);
	}
}
