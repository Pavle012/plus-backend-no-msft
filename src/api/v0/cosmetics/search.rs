use std::collections::{HashMap, HashSet};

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
	cosmetic, cosmetic_group,
	prelude::{Cosmetic, CosmeticGroup, Tags},
	sea_orm_active_enums::{CosmeticType, LinkProvider, TagType},
	tags, tags_cosmetic,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
	FromQueryResult, JoinType, Order, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
	RelationTrait, Select, Value,
	sea_query::{
		self, Alias, Asterisk, Expr, Func, SimpleExpr,
		extension::postgres::{PgExpr, PgFunc},
	},
};
use serde::{Deserialize, Serialize};

use crate::{
	api::{
		ApiState,
		buyer::BuyerRegion,
		v0::{
			cosmetics::{
				preview_urls,
				view::{VariantView, preview_url},
			},
			tags::{CosmeticTags, TagInfo, tags_for_cosmetics},
		},
	},
	store::{
		pricing::{
			RegionalPrices,
			display::{SaleInfo, cosmetic_sales},
		},
		product_settings::{self, Key, SettingsInfo},
	},
	utils::{pagination::MAX_PAGE_SIZE, serde::deserialize_comma_list},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum SearchError {
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for SearchError {
	fn into_response(self) -> axum::response::Response {
		crate::api::error_response(
			match self {
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

/// The order in which results are returned.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
	/// Oldest first (by creation time).
	Oldest,
	/// Newest first (by creation time).
	#[default]
	Newest,
	/// Cheapest first (by base price).
	Ascending,
	/// Most expensive first (by base price).
	Descending,
	/// the popularity is massive
	Popularity,
}

/// Minimum trigram `word_similarity` a name must reach against the search text
/// to be considered a fuzzy match. Higher = stricter. 0.3 tolerates typos and
/// partial words without drowning results in noise.
const SIMILARITY_THRESHOLD: f64 = 0.3;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SearchQuery {
	/// The number of results per page, capped at 100.
	#[serde(default = "crate::utils::pagination::default_page_size")]
	nb: u64,
	/// The 1-indexed page to return.
	#[serde(default = "crate::utils::pagination::default_page")]
	page: u64,
	/// The order results are returned in.
	#[serde(default)]
	sort: Sort,
	/// A substring to match against the name.
	text: Option<String>,
	/// Restrict results to one or more cosmetic types (including `emote`),
	/// comma-separated (e.g. `cape,emote`). Omit to return every type.
	#[serde(default, deserialize_with = "deserialize_comma_list")]
	types: Option<Vec<CosmeticType>>,
	/// Restrict results to cosmetics carrying at least one of these tag names,
	/// comma-separated (e.g. `red,limited`). Omit to ignore tags.
	#[serde(default, deserialize_with = "deserialize_comma_list")]
	tags: Option<Vec<String>>,
	/// the collection id to search for
	collection: Option<i32>,
}

/// A single store entry, doesn't contain price id.
///
/// A grouped cosmetic collapses into one entry: the fields describe its
/// representative variant (the lowest `variant_order`, ties broken by id),
/// except `name`, which is the group's name. Price, description and tags are
/// shared across a group, so the representative's stand for the whole entry.
/// Every variant, the representative included, is listed in `variants`.
#[derive(Debug, Serialize, JsonSchema)]
struct CosmeticSearchInfo {
	/// The id of the representative variant, not of the group. Pass this to
	/// `/cosmetics/view/{id}`.
	id: i32,
	/// The group's name for a grouped cosmetic, the cosmetic's own name
	/// otherwise.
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
	/// The representative variant's tags.
	tags: CosmeticTags,
	/// Every variant in this cosmetic's group, ordered by `variant_order`, so
	/// this is the whole swatch list rather than something to append to `id`.
	/// The entry at `id` is the first element. Null, not empty, for an ungrouped
	/// cosmetic, which has no variants to pick between.
	variants: Option<Vec<VariantView>>,
}

impl CosmeticSearchInfo {
	fn from_cosmetic(
		cosmetic: cosmetic::Model,
		name: String,
		tags: CosmeticTags,
		variants: Option<Vec<VariantView>>,
		sale: Option<SaleInfo>,
		settings: Option<SettingsInfo>,
		previews: &HashMap<i32, String>,
	) -> Self {
		CosmeticSearchInfo {
			preview_url: preview_url(&cosmetic, previews),
			unlock_link: cosmetic.unlock_link,
			id: cosmetic.id,
			name,
			description: cosmetic.description,
			collection: cosmetic.collection,
			r#type: cosmetic.r#type,
			base_price: cosmetic.base_price,
			sale,
			settings,
			asset_id: cosmetic.asset_id,
			cover_asset_id: cosmetic.cover_asset_id,
			created_at: cosmetic.created_at,
			tags,
			variants,
		}
	}
}

/// Pagination metadata describing the returned page within the full result set.
#[derive(Debug, Default, Serialize, JsonSchema)]
struct Pagination {
	/// The 1-indexed page these results are from.
	page: u64,
	/// The number of results on this page.
	count: u64,
	/// The total number of results matching the query across all pages.
	total_items: u64,
	/// The total number of pages available for the query.
	total_pages: u64,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct SearchResponse {
	results: Vec<CosmeticSearchInfo>,
	pagination: Pagination,
	/// The pricing region the prices are for. Absent at the standard price.
	#[serde(skip_serializing_if = "Option::is_none")]
	region: Option<String>,
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("searchCosmetics")
		.summary("Search cosmetics and emotes")
		.description(
			"Lists enabled cosmetics and emotes, paginated by `nb` per page and \
			 1-indexed `page`, optionally filtered by a `text` substring of the name \
			 and a `type`. Variants of the same cosmetic collapse into one result \
			 listing every variant in `variants`, so `nb` and the pagination counts \
			 are in whole cosmetics, not variants. A group matches if any of its \
			 variants does.",
		)
		.tag("cosmetics")
}

type BucketKey = (Option<i32>, Option<i32>);

#[derive(Debug, FromQueryResult)]
struct BucketRow {
	group_id: Option<i32>,
	solo_id: Option<i32>,
}

impl BucketRow {
	fn key(&self) -> BucketKey {
		(self.group_id, self.solo_id)
	}
}

fn bucket_key_of(cosmetic: &cosmetic::Model) -> BucketKey {
	match cosmetic.group_id {
		Some(group_id) => (Some(group_id), None),
		None => (None, Some(cosmetic.id)),
	}
}

fn solo_id_expr() -> SimpleExpr {
	Expr::case(
		Expr::col((cosmetic::Entity, cosmetic::Column::GroupId)).is_null(),
		Expr::col((cosmetic::Entity, cosmetic::Column::Id)),
	)
	.into()
}

fn filtered(query: &SearchQuery) -> Select<Cosmetic> {
	let mut find = Cosmetic::find()
		.filter(cosmetic::Column::Enabled.eq(true))
		.filter(super::in_enabled_group())
		.filter(super::is_listed());

	if let Some(text) = &query.text {
		// Match against both the variant's own name and its group's name. The
		// left join makes `cosmetic_group.name` available (NULL for ungrouped
		// cosmetics); the same join is reused for relevance ranking.
		let pattern = format!("%{}%", text);
		find = find
			.join(JoinType::LeftJoin, cosmetic::Relation::CosmeticGroup.def())
			.filter(
				Condition::any()
					// Case-insensitive substring: exact "cape" inside "Red Cape".
					.add(Expr::cust_with_values("cosmetic.name ILIKE $1", [pattern.clone()]))
					.add(Expr::cust_with_values("cosmetic_group.name ILIKE $1", [pattern]))
					// Trigram fuzzy: tolerates typos ("caep") and word order.
					.add(Expr::cust_with_values(
						"word_similarity($1, cosmetic.name) >= $2",
						[
							Value::from(text.clone()),
							Value::from(SIMILARITY_THRESHOLD),
						],
					))
					.add(Expr::cust_with_values(
						"word_similarity($1, cosmetic_group.name) >= $2",
						[
							Value::from(text.clone()),
							Value::from(SIMILARITY_THRESHOLD),
						],
					)),
			);
	}
	if let Some(kinds) = &query.types {
		find = find.filter(cosmetic::Column::Type.is_in(kinds.clone()));
	}
	if let Some(collection_id) = &query.collection {
		find = find.filter(cosmetic::Column::Collection.eq(collection_id.to_owned()))
	}

	if let Some(names) = &query.tags {
		find = find.filter(
			cosmetic::Column::Id.in_subquery(
				sea_query::Query::select()
					.column(tags_cosmetic::Column::CosmeticId)
					.from(tags_cosmetic::Entity)
					.inner_join(
						tags::Entity,
						Expr::col((tags_cosmetic::Entity, tags_cosmetic::Column::TagId))
							.equals((tags::Entity, tags::Column::Id)),
					)
					.and_where(tags::Column::Name.is_in(names.clone()))
					.to_owned(),
			),
		);
	}

	find
}

fn buckets(query: &SearchQuery) -> Select<Cosmetic> {
	filtered(query)
		.select_only()
		.column(cosmetic::Column::GroupId)
		.expr_as(solo_id_expr(), "solo_id")
		.group_by(Expr::col((cosmetic::Entity, cosmetic::Column::GroupId)))
		.group_by(solo_id_expr())
}

fn relevance(text: &str) -> SimpleExpr {
	Expr::cust_with_values(
		"GREATEST(\
			MAX(word_similarity($1, cosmetic.name)), \
			MAX(COALESCE(word_similarity($2, cosmetic_group.name), 0))\
		)",
		[Value::from(text), Value::from(text)],
	)
}

type Members = HashMap<BucketKey, Vec<cosmetic::Model>>;

/// Loads each bucket's listed variants, representative first, and the names of
/// the groups among them.
async fn load_members(
	db: &DatabaseConnection,
	page: &[BucketRow],
) -> Result<(Members, HashMap<i32, String>), DbErr> {
	let group_ids: Vec<i32> = page.iter().filter_map(|row| row.group_id).collect();
	let solo_ids: Vec<i32> = page.iter().filter_map(|row| row.solo_id).collect();

	let mut members = Members::new();
	if !page.is_empty() {
		let mut belongs = Condition::any();
		if !group_ids.is_empty() {
			belongs = belongs.add(cosmetic::Column::GroupId.into_expr().eq(PgFunc::any(group_ids.clone())));
		}
		if !solo_ids.is_empty() {
			belongs = belongs.add(cosmetic::Column::Id.into_expr().eq(PgFunc::any(solo_ids)));
		}

		let cosmetics = Cosmetic::find()
			.filter(cosmetic::Column::Enabled.eq(true))
			.filter(super::in_enabled_group())
			.filter(super::is_listed())
			.filter(belongs)
			.order_by_asc(cosmetic::Column::VariantOrder)
			.order_by_asc(cosmetic::Column::Id)
			.all(db)
			.await?;

		for cosmetic in cosmetics {
			members
				.entry(bucket_key_of(&cosmetic))
				.or_default()
				.push(cosmetic);
		}
	}

	let group_names: HashMap<i32, String> = if group_ids.is_empty() {
		HashMap::new()
	} else {
		CosmeticGroup::find()
			.filter(cosmetic_group::Column::Id.into_expr().eq(PgFunc::any(group_ids)))
			.all(db)
			.await?
			.into_iter()
			.map(|group| (group.id, group.name))
			.collect()
	};

	Ok((members, group_names))
}

fn entry_name(
	row: &BucketRow,
	representative: &cosmetic::Model,
	group_names: &HashMap<i32, String>,
) -> String {
	match row.group_id.and_then(|id| group_names.get(&id)) {
		Some(name) => name.clone(),
		None => representative
			.name
			.clone()
			.unwrap_or_else(|| format!("Cosmetic {}", representative.id)),
	}
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/search",
			get_with(self::endpoint, self::endpoint_doc),
		)
		.api_route(
			"/suggest",
			get_with(self::suggest_endpoint, self::suggest_doc),
		)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
	buyer: BuyerRegion,
	Query(query): Query<SearchQuery>,
) -> Result<Json<SearchResponse>, SearchError> {
	let nb = query.nb.min(MAX_PAGE_SIZE);
	let offset = nb.saturating_mul(query.page.saturating_sub(1));

	let (sort_key, order) = match query.sort {
		Sort::Oldest => (
			Expr::col((cosmetic::Entity, cosmetic::Column::CreatedAt)).min(),
			Order::Asc,
		),
		Sort::Newest => (
			Expr::col((cosmetic::Entity, cosmetic::Column::CreatedAt)).max(),
			Order::Desc,
		),
		Sort::Ascending => (
			Expr::col((cosmetic::Entity, cosmetic::Column::BasePrice)).min(),
			Order::Asc,
		),
		Sort::Descending => (
			Expr::col((cosmetic::Entity, cosmetic::Column::BasePrice)).max(),
			Order::Desc,
		),
		Sort::Popularity => (
			Expr::col((cosmetic::Entity, cosmetic::Column::PurchaseCount)).sum(),
			Order::Desc,
		),
	};

	let mut buckets = buckets(&query);

	let total_items = {
		let count = sea_query::Query::select()
			.expr(Expr::col(Asterisk).count())
			.from_subquery(buckets.clone().into_query(), Alias::new("buckets"))
			.to_owned();
		let backend = state.database.get_database_backend();

		state
			.database
			.query_one(backend.build(&count))
			.await?
			.map(|row| row.try_get_by_index::<i64>(0))
			.transpose()?
			.unwrap_or(0)
			.max(0) as u64
	};

	// With a search text, best matches lead; the requested `sort` only breaks
	// ties between equally-relevant results. Without text, `sort` drives fully.
	if let Some(text) = &query.text {
		buckets = buckets.order_by(relevance(text), Order::Desc);
	}

	let page: Vec<BucketRow> = buckets
		.order_by(sort_key, order)
		.order_by(
			Expr::col((cosmetic::Entity, cosmetic::Column::Id)).min(),
			Order::Asc,
		)
		.offset(offset)
		.limit(nb)
		.into_model()
		.all(&state.database)
		.await?;

	let (mut members, group_names) = load_members(&state.database, &page).await?;
	let previews = preview_urls(&state, members.values().flatten()).await?;

	let representative_ids: Vec<i32> = page
		.iter()
		.filter_map(|row| members.get(&row.key())?.first().map(|c| c.id))
		.collect();
	let mut tags = tags_for_cosmetics(&state.database, &representative_ids).await?;

	// Priced from the representative variant, which is the one carrying the
	// storefront product the whole group is sold under.
	let representatives: Vec<cosmetic::Model> = page
		.iter()
		.filter_map(|row| members.get(&row.key())?.first().cloned())
		.collect();
	let keys: Vec<Key> = representatives.iter().map(Key::of_cosmetic).collect();
	let mut settings = product_settings::infos(&state.database, &keys).await?;
	let prices = RegionalPrices::load(&state.database, buyer.region, &keys).await?;
	let mut sales =
		cosmetic_sales(&state.database, &representatives, &settings, &prices).await?;
	// A group may be sold under a sibling's product, which the representative
	// lacks, so ask the same condition the catalogue filter used.
	let sold: HashSet<i32> = Cosmetic::find()
		.select_only()
		.column(cosmetic::Column::Id)
		.filter(cosmetic::Column::Id.into_expr().eq(PgFunc::any(representative_ids)))
		.filter(super::is_sold())
		.into_tuple()
		.all(&state.database)
		.await?
		.into_iter()
		.collect();

	let mut results: Vec<CosmeticSearchInfo> = Vec::with_capacity(page.len());
	for row in &page {
		let Some(members) = members.remove(&row.key()) else {
			continue;
		};

		let variants = row.group_id.map(|_| {
			members
				.iter()
				.cloned()
				.map(|c| VariantView::from_cosmetic(c, &previews))
				.collect()
		});

		let mut members = members.into_iter();
		let Some(representative) = members.next() else {
			continue;
		};

		let name = entry_name(row, &representative, &group_names);
		let tags = tags.remove(&representative.id).unwrap_or_default();

		let sale = sales.remove(&representative.id);
		let settings = settings.remove(&Key::of_cosmetic(&representative));

		// Link unlocks are listed even when off sale, but without a price.
		let (base_price, sale) = if sold.contains(&representative.id) {
			let price = prices.list_price(
				Key::of_cosmetic(&representative),
				representative.base_price,
			);
			(price, sale)
		} else {
			(None, None)
		};
		results.push(CosmeticSearchInfo {
			base_price,
			..CosmeticSearchInfo::from_cosmetic(
				representative,
				name,
				tags,
				variants,
				sale,
				settings,
				&previews,
			)
		});
	}

	let pagination = Pagination {
		page: query.page,
		count: results.len() as u64,
		total_items,
		total_pages: if nb == 0 { 0 } else { total_items.div_ceil(nb) },
	};

	Ok(Json(SearchResponse {
		results,
		pagination,
		region: prices.region_name(),
	}))
}

const SUGGESTIONS: u64 = 5;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SuggestQuery {
	text: String,
}

/// A store entry, collapsed like a `/cosmetics/search` result.
#[derive(Debug, Serialize, JsonSchema)]
struct CosmeticSuggestion {
	/// The representative variant's id. Pass this to `/cosmetics/view/{id}`.
	id: i32,
	name: String,
	r#type: CosmeticType,
	/// Load through `/asset/{id}`.
	cover_asset_id: Option<i32>,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct SuggestResponse {
	tags: Vec<TagInfo>,
	cosmetics: Vec<CosmeticSuggestion>,
}

fn suggest_doc(op: TransformOperation) -> TransformOperation {
	op.id("suggestStore")
		.summary("Suggest tags and cosmetics while typing")
		.description(
			"Returns the tags and cosmetics best matching `text`, up to 5 of each, \
			 for a search bar's dropdown. Cosmetics match exactly as in \
			 `/cosmetics/search`, ranked by relevance then popularity.",
		)
		.tag("cosmetics")
}

#[tracing::instrument(level = "debug", skip(state))]
async fn suggest_endpoint(
	State(state): State<ApiState>,
	Query(query): Query<SuggestQuery>,
) -> Result<Json<SuggestResponse>, SearchError> {
	let text = query.text.trim();
	if text.is_empty() {
		return Ok(Json(SuggestResponse::default()));
	}

	let similarity = |column: tags::Column| -> SimpleExpr {
		Func::cust(Alias::new("word_similarity"))
			.arg(text)
			.arg(Expr::col((tags::Entity, column)))
			.into()
	};
	let pattern = format!("%{text}%");

	let tags = Tags::find()
		.filter(tags::Column::TagType.ne(TagType::Category))
		.filter(
			Condition::any()
				.add(Expr::col((tags::Entity, tags::Column::Name)).ilike(pattern.as_str()))
				.add(
					Expr::col((tags::Entity, tags::Column::DisplayName))
						.ilike(pattern.as_str()),
				)
				.add(Expr::expr(similarity(tags::Column::Name)).gte(SIMILARITY_THRESHOLD))
				.add(
					Expr::expr(similarity(tags::Column::DisplayName))
						.gte(SIMILARITY_THRESHOLD),
				),
		)
		.order_by(
			SimpleExpr::from(Func::greatest([
				similarity(tags::Column::Name),
				similarity(tags::Column::DisplayName),
			])),
			Order::Desc,
		)
		.order_by_asc(tags::Column::Name)
		.limit(SUGGESTIONS)
		.all(&state.database)
		.await?
		.into_iter()
		.map(TagInfo::from_tag)
		.collect();

	let search = SearchQuery {
		text: Some(text.to_owned()),
		..Default::default()
	};
	let page: Vec<BucketRow> = buckets(&search)
		.order_by(relevance(text), Order::Desc)
		.order_by(
			Expr::col((cosmetic::Entity, cosmetic::Column::PurchaseCount)).sum(),
			Order::Desc,
		)
		.order_by(
			Expr::col((cosmetic::Entity, cosmetic::Column::Id)).min(),
			Order::Asc,
		)
		.limit(SUGGESTIONS)
		.into_model()
		.all(&state.database)
		.await?;

	let (mut members, group_names) = load_members(&state.database, &page).await?;
	let cosmetics = page
		.iter()
		.filter_map(|row| {
			let representative = members.remove(&row.key())?.into_iter().next()?;
			Some(CosmeticSuggestion {
				name: entry_name(row, &representative, &group_names),
				id: representative.id,
				r#type: representative.r#type,
				cover_asset_id: representative.cover_asset_id,
			})
		})
		.collect();

	Ok(Json(SuggestResponse { tags, cosmetics }))
}
