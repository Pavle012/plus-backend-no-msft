use std::{collections::HashMap, slice};

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
	response::IntoResponse,
};
use chrono::{DateTime, FixedOffset};
use entities::{
	cosmetic,
	prelude::{Cosmetic, CosmeticGroup},
	sea_orm_active_enums::{CosmeticType, LinkProvider},
};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use serde::Serialize;

use super::preview_urls;
use crate::api::{
	ApiState,
	buyer::BuyerRegion,
	v0::tags::{CosmeticTags, tags_for_cosmetics},
};
use crate::{
	store::{
		pricing::{
			RegionalPrices,
			display::{SaleInfo, cosmetic_sales},
		},
		product_settings::{self, Key, SettingsInfo},
	},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum ViewError {
	#[error("No enabled cosmetic with that id exists")]
	NotFound,
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for ViewError {
	fn into_response(self) -> axum::response::Response {
		crate::api::error_response(
			match self {
				Self::NotFound => StatusCode::NOT_FOUND,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ViewResponse {
	/// The storefront product id for this cosmetic. Null, along with
	/// `base_price` and `sale`, when it is not for sale.
	store_product_id: Option<String>,
	id: i32,
	name: String,
	description: Option<String>,
	collection: Option<i32>,
	r#type: CosmeticType,
	/// The list price in the buyer's pricing region, in USD.
	base_price: Option<f32>,
	/// The sale this cosmetic is currently in, if any. `base_price` stays the
	/// list price so the client can strike it through.
	#[serde(skip_serializing_if = "Option::is_none")]
	sale: Option<SaleInfo>,
	/// The pricing region `base_price` and `sale` are for. Absent at the
	/// standard price.
	#[serde(skip_serializing_if = "Option::is_none")]
	region: Option<String>,
	/// When and to whom this can be sold. Absent when nothing restricts it.
	#[serde(skip_serializing_if = "Option::is_none")]
	settings: Option<SettingsInfo>,
	asset_id: Option<i32>,
	cover_asset_id: Option<i32>,
	/// Looping animation for cosmetics that move.
	preview_url: Option<String>,
	/// Linking this account gives it for free. Absent when it is only sold.
	#[serde(skip_serializing_if = "Option::is_none")]
	unlock_link: Option<LinkProvider>,
	created_at: DateTime<FixedOffset>,
	tags: CosmeticTags,
	/// Every enabled variant of this cosmetic's group, ordered by
	/// `variant_order`, including the cosmetic asked for
	variants: Option<Vec<VariantView>>,
}

/// A sibling variant of the viewed cosmetic.
#[derive(Debug, Serialize, JsonSchema)]
pub struct VariantView {
	id: i32,
	variant_name: Option<String>,
	model_variant: Option<String>,
	variant_order: i32,
	asset_id: Option<i32>,
	cover_asset_id: Option<i32>,
	/// Looping animation for cosmetics that move.
	preview_url: Option<String>,
}

impl VariantView {
	pub(super) fn from_cosmetic(
		cosmetic: cosmetic::Model,
		previews: &HashMap<i32, String>,
	) -> Self {
		Self {
			preview_url: preview_url(&cosmetic, previews),
			id: cosmetic.id,
			variant_name: cosmetic.variant_name,
			model_variant: cosmetic.model_variant,
			variant_order: cosmetic.variant_order,
			asset_id: cosmetic.asset_id,
			cover_asset_id: cosmetic.cover_asset_id,
		}
	}
}

pub(super) fn preview_url(
	cosmetic: &cosmetic::Model,
	previews: &HashMap<i32, String>,
) -> Option<String> {
	previews.get(&cosmetic.preview_asset_id?).cloned()
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("viewCosmetic")
		.summary("View a cosmetic")
		.description(
			"Returns the Stripe price id of an enabled cosmetic (including \
			 emotes). For a grouped cosmetic, `variants` lists every enabled \
			 variant of its group, this one included (price and price id omitted \
			 from each, as they are shared).",
		)
		.tag("cosmetics")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/view/{id}", get_with(self::endpoint, self::endpoint_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
	buyer: BuyerRegion,
	Path(id): Path<i32>,
) -> Result<Json<ViewResponse>, ViewError> {
	if let Some(cosmetic) = Cosmetic::find_by_id(id)
		.filter(cosmetic::Column::Enabled.eq(true))
		.filter(super::in_enabled_group())
		.one(&state.database)
		.await?
	{
		state.instrumentation.record_cosmetic_view(cosmetic.id);

		let tags = tags_for_cosmetics(&state.database, &[cosmetic.id])
			.await?
			.remove(&cosmetic.id)
			.unwrap_or_default();

		let key = Key::of_cosmetic(&cosmetic);
		let mut settings = product_settings::infos(&state.database, &[key]).await?;
		let prices = RegionalPrices::load(&state.database, buyer.region, &[key]).await?;
		let sale = cosmetic_sales(
			&state.database,
			slice::from_ref(&cosmetic),
			&settings,
			&prices,
		)
		.await?
		.remove(&cosmetic.id);
		let settings = settings.remove(&key);

		// Grouped cosmetics carry variants; load the whole group, this one
		// included, so the list is the same whichever variant was asked for.
		let (group, group_name) = if let Some(group_id) = cosmetic.group_id {
			let group = Cosmetic::find()
				.filter(cosmetic::Column::GroupId.eq(group_id))
				.filter(cosmetic::Column::Enabled.eq(true))
				.order_by_asc(cosmetic::Column::VariantOrder)
				.order_by_asc(cosmetic::Column::Id)
				.all(&state.database)
				.await?;

			let group_name = CosmeticGroup::find_by_id(group_id)
				.one(&state.database)
				.await?
				.map(|group| group.name);

			(Some(group), group_name)
		} else {
			(None, None)
		};

		let previews = preview_urls(&state, group.iter().flatten().chain([&cosmetic])).await?;
		let variants = group.map(|group| {
			group
				.into_iter()
				.map(|c| VariantView::from_cosmetic(c, &previews))
				.collect()
		});
		let preview_url = preview_url(&cosmetic, &previews);

		// Still viewable by owners and old links, just not buyable.
		let for_sale = cosmetic.store_product_id.is_some()
			&& settings.as_ref().is_none_or(|settings| settings.for_sale);
		let (store_product_id, base_price, sale, region) = if for_sale {
			(
				cosmetic.store_product_id,
				prices.list_price(key, cosmetic.base_price),
				sale,
				prices.region_name(),
			)
		} else {
			(None, None, None, None)
		};

		Ok(Json(ViewResponse {
			store_product_id,
			id: cosmetic.id,
			name: group_name
				.or(cosmetic.name)
				.unwrap_or_else(|| format!("Cosmetic {}", cosmetic.id)),
			description: cosmetic.description,
			collection: cosmetic.collection,
			r#type: cosmetic.r#type,
			base_price,
			sale,
			region,
			settings,
			asset_id: cosmetic.asset_id,
			cover_asset_id: cosmetic.cover_asset_id,
			preview_url,
			unlock_link: cosmetic.unlock_link,
			created_at: cosmetic.created_at,
			tags,
			variants,
		}))
	} else {
		Err(ViewError::NotFound)
	}
}
