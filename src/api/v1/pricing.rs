use std::collections::HashMap;

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::{get_with, patch_with, post_with, put_with}},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{prelude::*, pricing_region, product_region_price};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait as _, ActiveValue, ColumnTrait as _, DbErr, EntityTrait,
	QueryFilter as _, QueryOrder as _, Set,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::listings::{Kind, SettingsError, key_of};
use crate::{
	api::{ApiState, admin_error_response, permissions::{Require, perm}},
	store::{
		pricing::{UNIT_MULTIPLIER_BP, override_filter, regional_minor},
		product_settings::Key,
		storefront::{
			SyncError, priced_products, pull_regions, push_region, push_regional_prices_or_warn,
		},
	},
};

/// The price the region list shows as an example, in USD minor units.
const EXAMPLE_BASE_MINOR: i64 = 999;
/// Ten times the base price is a typo, not a market.
const MAX_MULTIPLIER_BP: i32 = 10 * UNIT_MULTIPLIER_BP;

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum PricingError {
	#[error("No such pricing region")]
	UnknownRegion,
	#[error("{0}")]
	Invalid(&'static str),
	#[error(transparent)]
	Listing(#[from] SettingsError),
	#[error("Database error: {0}")]
	Database(#[from] DbErr),
	#[error("Unable to sync from PayNow: {0}")]
	Sync(#[from] SyncError),
}

impl IntoResponse for PricingError {
	fn into_response(self) -> Response {
		let status = match self {
			Self::Listing(error) => return error.into_response(),
			Self::UnknownRegion => StatusCode::NOT_FOUND,
			Self::Invalid(_) => StatusCode::BAD_REQUEST,
			Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			Self::Sync(_) => StatusCode::BAD_GATEWAY,
		};
		admin_error_response(status, self)
	}
}

#[derive(Debug, Serialize, JsonSchema)]
struct RegionInfo {
	/// PayNow's id for the region.
	id: String,
	name: String,
	/// ISO 3166-1 alpha-2 codes, as PayNow groups them. Read-only.
	countries: Vec<String>,
	/// 10000 is the base price.
	multiplier_bp: i32,
	/// Off means buyers there pay the base price.
	enabled: bool,
	/// What a $9.99 product costs there without an override, in USD cents.
	example_price_minor: i64,
	updated_at: DateTime<FixedOffset>,
}

impl From<pricing_region::Model> for RegionInfo {
	fn from(row: pricing_region::Model) -> Self {
		Self {
			example_price_minor: regional_minor(
				EXAMPLE_BASE_MINOR,
				row.multiplier_bp,
				None,
			),
			id: row.paynow_region_id,
			name: row.name,
			countries: row.country_codes,
			multiplier_bp: row.multiplier_bp,
			enabled: row.enabled,
			updated_at: row.updated_at,
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RegionUpdate {
	#[serde(default)]
	multiplier_bp: Option<i32>,
	#[serde(default)]
	enabled: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ProductRegionInfo {
	region: String,
	name: String,
	enabled: bool,
	/// The hand-picked price in USD cents, when one is set.
	override_minor: Option<i64>,
	/// What a buyer there is charged, in USD cents. Null for an unpriced
	/// product.
	price_minor: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OverrideBody {
	/// In USD cents.
	price_minor: i64,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/pricing/regions",
			get_with(self::list_regions, self::list_regions_doc),
		)
		.api_route(
			"/admin/pricing/regions/sync",
			post_with(self::sync_regions, self::sync_regions_doc),
		)
		.api_route(
			"/admin/pricing/regions/{region}",
			patch_with(self::update_region, self::update_region_doc),
		)
		.api_route(
			"/admin/pricing/{kind}/{id}/regions",
			get_with(self::list_overrides, self::list_overrides_doc),
		)
		.api_route(
			"/admin/pricing/{kind}/{id}/regions/{region}",
			put_with(self::set_override, self::set_override_doc)
				.delete_with(self::remove_override, self::remove_override_doc),
		)
}

fn list_regions_doc(op: TransformOperation) -> TransformOperation {
	op.id("listPricingRegions")
		.summary("List pricing regions")
		.description(
			"Every PayNow pricing region, with what a $9.99 product costs there. \
			 Requires `MANAGE_STORE`.",
		)
		.tag("pricing")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list_regions(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
) -> Result<Json<Vec<RegionInfo>>, PricingError> {
	Ok(Json(regions(&state).await?))
}

fn sync_regions_doc(op: TransformOperation) -> TransformOperation {
	op.id("syncPricingRegions")
		.summary("Pull pricing regions from PayNow")
		.description(
			"Refreshes the regions from PayNow; a new one arrives disabled. \
			 Requires `MANAGE_STORE`.",
		)
		.tag("pricing")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn sync_regions(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
) -> Result<Json<Vec<RegionInfo>>, PricingError> {
	pull_regions(&state.database, &state.paynow.client).await?;
	state.pricing_regions.invalidate().await;
	Ok(Json(regions(&state).await?))
}

fn update_region_doc(op: TransformOperation) -> TransformOperation {
	op.id("updatePricingRegion")
		.summary("Change a pricing region")
		.description(
			"Sets a region's multiplier (10000 is the base price) and whether it is \
			 used, then pushes its prices to PayNow in the background. Requires \
			 `MANAGE_STORE`.",
		)
		.tag("pricing")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn update_region(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path(region): Path<String>,
	Json(body): Json<RegionUpdate>,
) -> Result<Json<RegionInfo>, PricingError> {
	if body
		.multiplier_bp
		.is_some_and(|bp| !(1..=MAX_MULTIPLIER_BP).contains(&bp))
	{
		return Err(PricingError::Invalid(
			"multiplier_bp must be between 1 and 100000",
		));
	}

	let row = PricingRegion::find_by_id(&region)
		.one(&state.database)
		.await?
		.ok_or(PricingError::UnknownRegion)?;
	let mut active: pricing_region::ActiveModel = row.into();
	if let Some(bp) = body.multiplier_bp {
		active.multiplier_bp = Set(bp);
	}
	if let Some(enabled) = body.enabled {
		active.enabled = Set(enabled);
	}
	active.updated_at = Set(Utc::now().fixed_offset());
	let row = active.update(&state.database).await?;

	state.pricing_regions.invalidate().await;
	spawn_region_push(&state, row.paynow_region_id.clone());

	Ok(Json(row.into()))
}

fn list_overrides_doc(op: TransformOperation) -> TransformOperation {
	op.id("listRegionalPrices")
		.summary("List a product's regional prices")
		.description(
			"Every pricing region with this product's override and price there. A \
			 variant id reads its group's. Requires `MANAGE_STORE`.",
		)
		.tag("pricing")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list_overrides(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path((kind, id)): Path<(Kind, i32)>,
) -> Result<Json<Vec<ProductRegionInfo>>, PricingError> {
	let key = key_of(&state, kind, id).await?;
	Ok(Json(product_regions(&state, key).await?))
}

fn set_override_doc(op: TransformOperation) -> TransformOperation {
	op.id("setRegionalPrice")
		.summary("Set a product's price in a region")
		.description(
			"Fixes this product's price in one region, in USD cents, instead of the \
			 multiplier. A variant id sets its group's. Requires `MANAGE_STORE`.",
		)
		.tag("pricing")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn set_override(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path((kind, id, region)): Path<(Kind, i32, String)>,
	Json(body): Json<OverrideBody>,
) -> Result<Json<Vec<ProductRegionInfo>>, PricingError> {
	let key = key_of(&state, kind, id).await?;
	if body.price_minor < 0 {
		return Err(PricingError::Invalid("price_minor must not be negative"));
	}
	if PricingRegion::find_by_id(&region)
		.one(&state.database)
		.await?
		.is_none()
	{
		return Err(PricingError::UnknownRegion);
	}

	let existing = ProductRegionPrice::find()
		.filter(override_filter(key))
		.filter(product_region_price::Column::PaynowRegionId.eq(&region))
		.one(&state.database)
		.await?;
	let (cosmetic_id, cosmetic_group_id, bundle_id) = key.columns();
	product_region_price::ActiveModel {
		id: existing.map_or(ActiveValue::NotSet, |row| ActiveValue::Unchanged(row.id)),
		cosmetic_id: Set(cosmetic_id),
		cosmetic_group_id: Set(cosmetic_group_id),
		bundle_id: Set(bundle_id),
		paynow_region_id: Set(region),
		price_minor: Set(body.price_minor),
	}
	.save(&state.database)
	.await?;

	spawn_product_push(&state, key);
	Ok(Json(product_regions(&state, key).await?))
}

fn remove_override_doc(op: TransformOperation) -> TransformOperation {
	op.id("removeRegionalPrice")
		.summary("Remove a product's price in a region")
		.description(
			"Goes back to the region's multiplier for this product. Requires \
			 `MANAGE_STORE`.",
		)
		.tag("pricing")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn remove_override(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path((kind, id, region)): Path<(Kind, i32, String)>,
) -> Result<Json<Vec<ProductRegionInfo>>, PricingError> {
	let key = key_of(&state, kind, id).await?;
	let deleted = ProductRegionPrice::delete_many()
		.filter(override_filter(key))
		.filter(product_region_price::Column::PaynowRegionId.eq(&region))
		.exec(&state.database)
		.await?;

	if deleted.rows_affected > 0 {
		spawn_product_push(&state, key);
	}
	Ok(Json(product_regions(&state, key).await?))
}

async fn regions(state: &ApiState) -> Result<Vec<RegionInfo>, DbErr> {
	Ok(PricingRegion::find()
		.order_by_asc(pricing_region::Column::Name)
		.all(&state.database)
		.await?
		.into_iter()
		.map(RegionInfo::from)
		.collect())
}

async fn product_regions(
	state: &ApiState,
	key: Key,
) -> Result<Vec<ProductRegionInfo>, DbErr> {
	let overrides: HashMap<String, i64> = ProductRegionPrice::find()
		.filter(override_filter(key))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| (row.paynow_region_id, row.price_minor))
		.collect();
	let base_minor = priced_products(&state.database)
		.await?
		.remove(&key)
		.map(|(_, base_minor)| base_minor);

	Ok(PricingRegion::find()
		.order_by_asc(pricing_region::Column::Name)
		.all(&state.database)
		.await?
		.into_iter()
		.map(|region| {
			let override_minor = overrides.get(&region.paynow_region_id).copied();
			ProductRegionInfo {
				price_minor: base_minor.map(|base| {
					if region.enabled {
						regional_minor(base, region.multiplier_bp, override_minor)
					} else {
						base
					}
				}),
				region: region.paynow_region_id,
				name: region.name,
				enabled: region.enabled,
				override_minor,
			}
		})
		.collect())
}

/// One push at a time, so PayNow ends up with the last edit.
fn spawn_region_push(state: &ApiState, region: String) {
	let database = state.database.clone();
	let client = state.paynow.client.clone();
	let pushes = state.pricing_regions.pushes.clone();
	tokio::spawn(async move {
		let _turn = pushes.lock().await;
		match push_region(&database, &client, &region).await {
			Ok(0) => info!(%region, "Pushed pricing region"),
			Ok(failed) => warn!(
				%region,
				failed,
				"Pushed pricing region with failures; \
				 provision-paynow --sync-regions will repair them"
			),
			Err(error) => warn!(
				%region,
				"Unable to push pricing region; \
				 provision-paynow --sync-regions will repair it: {error}"
			),
		}
	});
}

fn spawn_product_push(state: &ApiState, key: Key) {
	let database = state.database.clone();
	let client = state.paynow.client.clone();
	let pushes = state.pricing_regions.pushes.clone();
	tokio::spawn(async move {
		let _turn = pushes.lock().await;
		push_regional_prices_or_warn(&database, &client, key).await;
	});
}
