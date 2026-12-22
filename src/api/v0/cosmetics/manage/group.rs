use aide::{
	OperationIo,
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set, TransactionTrait,
	sea_query::Expr,
};
use serde::{Deserialize, Serialize};

use crate::{
	api::{
		ApiState,
		permissions::{Require, perm},
		v0::{bonuses::sets_changed, cosmetics::grant::notify_given},
	},
	store::{ownership, storefront},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum GroupError {
	#[error("The requested cosmetic does not exist")]
	MissingCosmetic,
	#[error("The cosmetic is already in a group")]
	AlreadyGrouped,
	#[error("The cosmetic is not in a group")]
	NotGrouped,
	#[error("The group name is empty")]
	EmptyName,
	#[error("A group of this type is already named {0:?}")]
	NameTaken(String),
	#[error("Database error: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for GroupError {
	fn into_response(self) -> axum::response::Response {
		crate::api::admin_error_response(
			match self {
				Self::MissingCosmetic => StatusCode::NOT_FOUND,
				Self::AlreadyGrouped | Self::NameTaken(_) => StatusCode::CONFLICT,
				Self::NotGrouped | Self::EmptyName => StatusCode::BAD_REQUEST,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GroupRequest {
	/// The ungrouped cosmetic to turn into the first variant of a new group.
	cosmetic_id: i32,
	/// The new group's name.
	group: String,
	/// Optional label for the cosmetic within the group (e.g. "Blue").
	variant_name: Option<String>,
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("groupCosmetic")
		.summary("Turn a cosmetic into a group")
		.description(
			"Moves an ungrouped cosmetic into a new group of the given name, so \
			 variants can be uploaded into it with `create`. Its owners, product, \
			 price, past sales, store settings, regional prices and discounts \
			 move to the group, and owners get each variant added later. Admin \
			 password required.",
		)
		.tag("cosmetics")
		.response_with::<{ StatusCode::NO_CONTENT.as_u16() }, (), _>(|res| {
			res.description("The cosmetic is now the group's first variant")
		})
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No cosmetic exists with the given id")
		})
		.response_with::<{ StatusCode::CONFLICT.as_u16() }, String, _>(|res| {
			res.description("The cosmetic is already grouped, or the name is taken")
		})
		.response_with::<{ StatusCode::UNAUTHORIZED.as_u16() }, String, _>(|res| {
			res.description("Missing or invalid credentials, or lacking the permission")
		})
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/group", post_with(self::endpoint, self::endpoint_doc))
		.api_route("/fill-group", post_with(self::fill, self::fill_doc))
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FillRequest {
	/// Any cosmetic in the group.
	cosmetic_id: i32,
}

#[derive(Debug, Serialize, JsonSchema)]
struct FillResponse {
	/// Players given at least one variant.
	players: usize,
	/// Variants given across all players.
	cosmetics: usize,
}

fn fill_doc(op: TransformOperation) -> TransformOperation {
	op.id("fillCosmeticGroup")
		.summary("Give a group's owners its missing variants")
		.description(
			"Gives every player who bought or was granted the whole group any \
			 variant they are missing, for groups whose variants were added \
			 outside `create`. Admin password required.",
		)
		.tag("cosmetics")
		.response_with::<200, Json<FillResponse>, _>(|res| res.description("What was given"))
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No cosmetic exists with the given id")
		})
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("The cosmetic is not in a group")
		})
		.response_with::<{ StatusCode::UNAUTHORIZED.as_u16() }, String, _>(|res| {
			res.description("Missing or invalid credentials, or lacking the permission")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn fill(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_COSMETICS }>,
	Json(body): Json<FillRequest>,
) -> Result<Json<FillResponse>, GroupError> {
	use entities::prelude::*;

	let group_id = Cosmetic::find_by_id(body.cosmetic_id)
		.one(&state.database)
		.await?
		.ok_or(GroupError::MissingCosmetic)?
		.group_id
		.ok_or(GroupError::NotGrouped)?;

	let txn = state.database.begin().await?;
	CosmeticGroup::find_by_id(group_id)
		.lock_exclusive()
		.one(&txn)
		.await?;
	let given = ownership::fill_group(&txn, group_id).await?;
	txn.commit().await?;
	notify_given(&state, &given).await;

	Ok(Json(FillResponse {
		players: given.len(),
		cosmetics: given.values().map(Vec::len).sum(),
	}))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn endpoint(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_COSMETICS }>,
	Json(body): Json<GroupRequest>,
) -> Result<StatusCode, GroupError> {
	use entities::{
		cosmetic, cosmetic_allowed_slot, cosmetic_group, cosmetic_group_allowed_slot,
		discount_target, prelude::*, product_region_price, product_settings, transaction_line,
	};

	let name = body.group.trim().to_string();
	if name.is_empty() {
		return Err(GroupError::EmptyName);
	}
	let txn = state.database.begin().await?;

	let cosmetic = Cosmetic::find_by_id(body.cosmetic_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(GroupError::MissingCosmetic)?;
	if cosmetic.group_id.is_some() {
		return Err(GroupError::AlreadyGrouped);
	}
	if CosmeticGroup::find()
		.filter(cosmetic_group::Column::Name.eq(name.clone()))
		.filter(cosmetic_group::Column::Type.eq(cosmetic.r#type.clone()))
		.one(&txn)
		.await?
		.is_some()
	{
		return Err(GroupError::NameTaken(name));
	}

	let group = cosmetic_group::ActiveModel {
		name: Set(name),
		r#type: Set(cosmetic.r#type.clone()),
		enabled: Set(cosmetic.enabled),
		..Default::default()
	}
	.insert(&txn)
	.await?;

	let slots = CosmeticAllowedSlot::find()
		.filter(cosmetic_allowed_slot::Column::CosmeticId.eq(cosmetic.id))
		.all(&txn)
		.await?;
	if !slots.is_empty() {
		CosmeticGroupAllowedSlot::insert_many(slots.into_iter().map(|slot| {
			cosmetic_group_allowed_slot::ActiveModel {
				group_id: Set(group.id),
				slot: Set(slot.slot),
			}
		}))
		.exec(&txn)
		.await?;
	}

	// Store rows are keyed by what is sold, and a grouped cosmetic is sold as
	// its group (`Key::of_cosmetic`), so they follow it there.
	let no_cosmetic = Expr::value(Option::<i32>::None);
	ProductSettings::update_many()
		.col_expr(product_settings::Column::CosmeticGroupId, Expr::value(group.id))
		.col_expr(product_settings::Column::CosmeticId, no_cosmetic.clone())
		.filter(product_settings::Column::CosmeticId.eq(cosmetic.id))
		.exec(&txn)
		.await?;
	ProductRegionPrice::update_many()
		.col_expr(product_region_price::Column::CosmeticGroupId, Expr::value(group.id))
		.col_expr(product_region_price::Column::CosmeticId, no_cosmetic.clone())
		.filter(product_region_price::Column::CosmeticId.eq(cosmetic.id))
		.exec(&txn)
		.await?;
	DiscountTarget::update_many()
		.col_expr(discount_target::Column::CosmeticGroupId, Expr::value(group.id))
		.col_expr(discount_target::Column::CosmeticId, no_cosmetic.clone())
		.filter(discount_target::Column::CosmeticId.eq(cosmetic.id))
		.exec(&txn)
		.await?;
	// Past sales too, so stock and per-customer limits keep counting them.
	TransactionLine::update_many()
		.col_expr(transaction_line::Column::CosmeticGroupId, Expr::value(group.id))
		.col_expr(transaction_line::Column::CosmeticId, no_cosmetic)
		.filter(transaction_line::Column::CosmeticId.eq(cosmetic.id))
		.exec(&txn)
		.await?;

	let mut active: cosmetic::ActiveModel = cosmetic.into();
	active.group_id = Set(Some(group.id));
	// Grouped rows stay enabled; the group carries visibility.
	active.enabled = Set(true);
	active.variant_name = Set(body.variant_name);
	active.update(&txn).await?;

	txn.commit().await?;

	crate::api::v0::cosmetics::notify_catalog_updated(&state);
	sets_changed(&state).await;
	storefront::sync_cosmetic_tags_or_warn(
		&state.database,
		&state.paynow.client,
		&[body.cosmetic_id],
	)
	.await;

	Ok(StatusCode::NO_CONTENT)
}
