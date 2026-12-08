use std::{cmp::Reverse, collections::HashMap};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
};
use chrono::{NaiveDate, Utc};
use entities::{
	analytics_cosmetic_daily, analytics_cosmetic_snapshot, analytics_item_daily,
	analytics_item_snapshot, cosmetic, cosmetic_group, prelude::*,
	sea_orm_active_enums::CosmeticType,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, EntityTrait, FromQueryResult, QueryFilter as _, QueryOrder as _,
	QuerySelect as _,
	sea_query::{Alias, Expr},
};
use serde::{Deserialize, Serialize};

use super::{
	AnalyticsError, AnalyticsPeriod, PrivateAnalyticsAuth, resolve_series_bounds,
};
use crate::{
	api::{
		ApiState,
		permissions::{self, Require, perm},
	},
	utils::pagination::MAX_PAGE_SIZE,
};

#[derive(Debug, Default, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum CatalogSort {
	#[default]
	Views,
	Acquisitions,
	Conversion,
	/// Falls back to `acquisitions` without `VIEW_REVENUE`.
	Revenue,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CatalogQuery {
	#[serde(flatten)]
	period: AnalyticsPeriod,
	#[serde(default)]
	sort: CatalogSort,
	/// Defaults to 50.
	limit: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CatalogResponse {
	start: NaiveDate,
	end: NaiveDate,
	items: Vec<CatalogItem>,
}

/// A variant group, or a cosmetic that has no variants.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CatalogItem {
	group_id: Option<i32>,
	cosmetic_id: Option<i32>,
	name: Option<String>,
	r#type: CosmeticType,
	views: i64,
	/// Distinct players who got the item each day, summed over the period.
	acquisitions: i64,
	acquisitions_granted: i64,
	acquisitions_event: i64,
	acquisitions_paid: Option<i64>,
	acquisitions_free: Option<i64>,
	revenue_minor: Option<i64>,
	refunded: Option<i64>,
	charged_back: Option<i64>,
	refunded_minor: Option<i64>,
	charged_back_minor: Option<i64>,
	conversion: Option<f64>,
	owners: Option<i32>,
	equipped: Option<i32>,
	shelf_rate: Option<f64>,
	/// Empty for a standalone cosmetic.
	variants: Vec<CatalogVariant>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CatalogVariant {
	cosmetic_id: i32,
	variant_name: Option<String>,
	views: i64,
	owners: Option<i32>,
	equipped: Option<i32>,
}

#[derive(Debug, Default, FromQueryResult)]
struct ItemRow {
	item_key: i32,
	acquisitions: Option<i64>,
	paid: Option<i64>,
	free: Option<i64>,
	granted: Option<i64>,
	event: Option<i64>,
	revenue: Option<i64>,
	refunded: Option<i64>,
	charged_back: Option<i64>,
	refunded_minor: Option<i64>,
	charged_back_minor: Option<i64>,
}

#[derive(Debug, FromQueryResult)]
struct ViewRow {
	cosmetic_id: i32,
	views: Option<i64>,
}

#[derive(Debug, FromQueryResult)]
struct CosmeticRow {
	id: i32,
	name: Option<String>,
	variant_name: Option<String>,
	group_id: Option<i32>,
	r#type: CosmeticType,
}

pub(super) fn catalog_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsCatalog")
		.summary("Get per-item performance")
		.description(
			"Performance per item over the period, an item being a variant group or a \
			 cosmetic without variants. A player who gets several variants of one group \
			 counts once.\n\nViews are counted on `/cosmetics/view/{id}` and summed over \
			 a group's variants. `acquisitions` counts distinct players per item per \
			 day, summed over the days, so it matches `cosmetics_acquired` in \
			 `/analytics/daily`. Conversion is acquisitions divided by views and can \
			 exceed 1 for items acquired in a bundle without being opened.\n\n\
			 `acquisitions_paid` covers purchases that charged money and \
			 `acquisitions_free` the ones that came to zero, priced from the order line \
			 that delivered the item. `revenue_minor` splits a line's total evenly over \
			 the distinct items it delivered. `refunded` and `charged_back` count \
			 returned order lines on the day they were returned, with their share of \
			 the returned amount. Without `VIEW_REVENUE` all of these are null.\n\n\
			 `owners`, `equipped` and the per-variant figures come from the latest \
			 weekly snapshot on or before `end`.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn catalog_endpoint(
	State(state): State<ApiState>,
	Require(_, granted): PrivateAnalyticsAuth,
	Query(query): Query<CatalogQuery>,
) -> Result<Json<CatalogResponse>, AnalyticsError> {
	let show_revenue = permissions::has(granted, perm::VIEW_REVENUE);
	let (start, end) =
		resolve_series_bounds(query.period.validate()?, Utc::now().date_naive())?;
	let limit = usize::try_from(query.limit.unwrap_or(50).clamp(1, MAX_PAGE_SIZE))
		.unwrap_or(50);

	let sum = |column: analytics_item_daily::Column| {
		Expr::col(column).sum().cast_as(Alias::new("bigint"))
	};
	let rows: HashMap<i32, ItemRow> = AnalyticsItemDaily::find()
		.filter(analytics_item_daily::Column::Day.between(start, end))
		.select_only()
		.column(analytics_item_daily::Column::ItemKey)
		.column_as(sum(analytics_item_daily::Column::Acquisitions), "acquisitions")
		.column_as(sum(analytics_item_daily::Column::AcquisitionsPaid), "paid")
		.column_as(sum(analytics_item_daily::Column::AcquisitionsFree), "free")
		.column_as(sum(analytics_item_daily::Column::AcquisitionsGranted), "granted")
		.column_as(sum(analytics_item_daily::Column::AcquisitionsEvent), "event")
		.column_as(sum(analytics_item_daily::Column::RevenueMinor), "revenue")
		.column_as(sum(analytics_item_daily::Column::Refunded), "refunded")
		.column_as(sum(analytics_item_daily::Column::ChargedBack), "charged_back")
		.column_as(sum(analytics_item_daily::Column::RefundedMinor), "refunded_minor")
		.column_as(
			sum(analytics_item_daily::Column::ChargedBackMinor),
			"charged_back_minor",
		)
		.group_by(analytics_item_daily::Column::ItemKey)
		.into_model::<ItemRow>()
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| (row.item_key, row))
		.collect();

	let views: HashMap<i32, i64> = AnalyticsCosmeticDaily::find()
		.filter(analytics_cosmetic_daily::Column::Day.between(start, end))
		.select_only()
		.column(analytics_cosmetic_daily::Column::CosmeticId)
		.column_as(
			Expr::col(analytics_cosmetic_daily::Column::Views)
				.sum()
				.cast_as(Alias::new("bigint")),
			"views",
		)
		.group_by(analytics_cosmetic_daily::Column::CosmeticId)
		.into_model::<ViewRow>()
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| (row.cosmetic_id, row.views.unwrap_or_default()))
		.collect();

	let cosmetics = Cosmetic::find()
		.select_only()
		.column(cosmetic::Column::Id)
		.column(cosmetic::Column::Name)
		.column(cosmetic::Column::VariantName)
		.column(cosmetic::Column::GroupId)
		.column(cosmetic::Column::Type)
		.order_by_asc(cosmetic::Column::VariantOrder)
		.into_model::<CosmeticRow>()
		.all(&state.database)
		.await?;
	let groups: HashMap<i32, cosmetic_group::Model> = CosmeticGroup::find()
		.all(&state.database)
		.await?
		.into_iter()
		.map(|group| (group.id, group))
		.collect();

	let week = AnalyticsItemSnapshot::find()
		.filter(analytics_item_snapshot::Column::WeekStart.lte(end))
		.order_by_desc(analytics_item_snapshot::Column::WeekStart)
		.one(&state.database)
		.await?
		.map(|row| row.week_start);
	let mut item_stock: HashMap<i32, (i32, i32)> = HashMap::new();
	let mut variant_stock: HashMap<i32, (i32, i32)> = HashMap::new();
	if let Some(week) = week {
		item_stock = AnalyticsItemSnapshot::find()
			.filter(analytics_item_snapshot::Column::WeekStart.eq(week))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|row| (row.item_key, (row.owners, row.equipped)))
			.collect();
		variant_stock = AnalyticsCosmeticSnapshot::find()
			.filter(analytics_cosmetic_snapshot::Column::WeekStart.eq(week))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|row| (row.cosmetic_id, (row.owners, row.equipped)))
			.collect();
	}

	let empty = ItemRow::default();
	let mut items: HashMap<i32, CatalogItem> = HashMap::new();
	for cosmetic in cosmetics {
		let key = cosmetic.group_id.unwrap_or(-cosmetic.id);
		let cosmetic_views = views.get(&cosmetic.id).copied().unwrap_or_default();
		let item = items.entry(key).or_insert_with(|| {
			let group = cosmetic.group_id.and_then(|id| groups.get(&id));
			let row = rows.get(&key).unwrap_or(&empty);
			let money = |value: Option<i64>| show_revenue.then(|| value.unwrap_or_default());
			let stock = item_stock.get(&key).copied();

			CatalogItem {
				group_id: cosmetic.group_id,
				cosmetic_id: cosmetic.group_id.is_none().then_some(cosmetic.id),
				name: group.map_or_else(|| cosmetic.name.clone(), |group| Some(group.name.clone())),
				r#type: group.map_or_else(|| cosmetic.r#type.clone(), |group| group.r#type.clone()),
				views: 0,
				acquisitions: row.acquisitions.unwrap_or_default(),
				acquisitions_granted: row.granted.unwrap_or_default(),
				acquisitions_event: row.event.unwrap_or_default(),
				acquisitions_paid: money(row.paid),
				acquisitions_free: money(row.free),
				revenue_minor: money(row.revenue),
				refunded: money(row.refunded),
				charged_back: money(row.charged_back),
				refunded_minor: money(row.refunded_minor),
				charged_back_minor: money(row.charged_back_minor),
				conversion: None,
				owners: stock.map(|(owners, _)| owners),
				equipped: stock.map(|(_, equipped)| equipped),
				shelf_rate: stock
					.filter(|&(owners, _)| owners > 0)
					.map(|(owners, equipped)| f64::from(equipped) / f64::from(owners)),
				variants: Vec::new(),
			}
		});

		item.views += cosmetic_views;
		if cosmetic.group_id.is_some() {
			let stock = variant_stock.get(&cosmetic.id).copied();
			item.variants.push(CatalogVariant {
				cosmetic_id: cosmetic.id,
				variant_name: cosmetic.variant_name,
				views: cosmetic_views,
				owners: stock.map(|(owners, _)| owners),
				equipped: stock.map(|(_, equipped)| equipped),
			});
		}
	}

	let mut items: Vec<CatalogItem> = items.into_values().collect();
	for item in &mut items {
		#[expect(
			clippy::cast_precision_loss,
			reason = "counts are far below the f64 mantissa"
		)]
		let conversion = (item.views > 0).then(|| item.acquisitions as f64 / item.views as f64);
		item.conversion = conversion;
	}

	match (query.sort, show_revenue) {
		(CatalogSort::Views, _) => items.sort_by_key(|item| Reverse(item.views)),
		(CatalogSort::Revenue, true) => {
			items.sort_by_key(|item| Reverse(item.revenue_minor.unwrap_or_default()));
		}
		(CatalogSort::Acquisitions | CatalogSort::Revenue, _) => {
			items.sort_by_key(|item| Reverse(item.acquisitions));
		}
		(CatalogSort::Conversion, _) => items.sort_by(|a, b| {
			b.conversion
				.unwrap_or_default()
				.total_cmp(&a.conversion.unwrap_or_default())
		}),
	}
	items.truncate(limit);

	Ok(Json(CatalogResponse { start, end, items }))
}
