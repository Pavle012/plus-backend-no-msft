use std::{cmp::Reverse, collections::HashMap, slice};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use entities::{
	asset, cosmetic_group,
	player_equipped_cosmetic,
	player_outfit,
	player_outfit_cosmetic,
	player_owned_cosmetic,
	prelude::*,
	sea_orm_active_enums::{BodySlot, CosmeticType, TransactionProvider},
};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, prelude::DateTimeWithTimeZone};
use serde::Serialize;
use uuid::Uuid;

use super::{AdminPlayerError, ViewPlayers, find_player};
use crate::{
	api::{ApiState, v0::cosmetics::CachedAssetInfo},
	utils::pagination::{NumberedPage, PageQuery, page_of},
};

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerInventory")
		.summary("List a player's cosmetics")
		.description(
			"The cosmetics the player owns, a page of items at a time (`page`, `nb`), \
			 with how and when they got each and its cover and preview: the owned \
			 variants of one variant group come as a single `group` entry, anything \
			 else as a `cosmetic`. Newest acquisition first. Also what is equipped \
			 per slot and their outfits. Requires `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PlayerInventory {
	#[serde(flatten)]
	items: NumberedPage<OwnedItem>,
	equipped: HashMap<BodySlot, i32>,
	outfits: Vec<Outfit>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum OwnedItem {
	Group {
		group_id: i32,
		name: String,
		r#type: CosmeticType,
		variants: Vec<OwnedVariant>,
	},
	Cosmetic(OwnedVariant),
}

impl OwnedItem {
	fn variants(&mut self) -> &mut [OwnedVariant] {
		match self {
			Self::Group { variants, .. } => variants,
			Self::Cosmetic(variant) => slice::from_mut(variant),
		}
	}
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
struct OwnedVariant {
	cosmetic_id: i32,
	name: Option<String>,
	variant_name: Option<String>,
	r#type: CosmeticType,
	acquired_via: TransactionProvider,
	acquired_at: DateTimeWithTimeZone,
	/// Set for rentals.
	expires_at: Option<DateTimeWithTimeZone>,
	transaction_id: Option<i32>,
	transaction_line_id: Option<i64>,
	cover_url: Option<String>,
	/// Looping animated webp, for cosmetics that move.
	preview_url: Option<String>,
	#[serde(skip)]
	group_id: Option<i32>,
	#[serde(skip)]
	variant_order: i32,
	#[serde(skip)]
	cover_asset_id: Option<i32>,
	#[serde(skip)]
	preview_asset_id: Option<i32>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Outfit {
	id: i32,
	name: String,
	favorite: bool,
	/// The outfit they are wearing.
	active: bool,
	blank: bool,
	cosmetics: HashMap<BodySlot, i32>,
	updated_at: DateTimeWithTimeZone,
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Path(uuid): Path<Uuid>,
	Query(page): Query<PageQuery>,
) -> Result<Json<PlayerInventory>, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;

	let variants: Vec<OwnedVariant> = PlayerOwnedCosmetic::find()
		.filter(player_owned_cosmetic::Column::PlayerId.eq(player.id))
		.find_also_related(Cosmetic)
		.all(db)
		.await?
		.into_iter()
		.filter_map(|(owned, cosmetic)| {
			let cosmetic = cosmetic?;
			Some(OwnedVariant {
				cosmetic_id: owned.cosmetic_id,
				name: cosmetic.name,
				variant_name: cosmetic.variant_name,
				r#type: cosmetic.r#type,
				acquired_via: owned.acquired_via,
				acquired_at: owned.acquired_at,
				expires_at: owned.expires_at,
				transaction_id: owned.transaction_id,
				transaction_line_id: owned.transaction_line_id,
				cover_url: None,
				preview_url: None,
				group_id: cosmetic.group_id,
				variant_order: cosmetic.variant_order,
				cover_asset_id: cosmetic.cover_asset_id,
				preview_asset_id: cosmetic.preview_asset_id,
			})
		})
		.collect();
	let groups = CosmeticGroup::find()
		.filter(cosmetic_group::Column::Id.is_in(variants.iter().filter_map(|v| v.group_id)))
		.all(db)
		.await?
		.into_iter()
		.map(|group| (group.id, group))
		.collect();

	// ponytail: groups in memory, as items span rows; one player's inventory stays small.
	let mut items = page_of(group_variants(variants, groups), page);
	let asset_ids: Vec<i32> = items
		.items
		.iter_mut()
		.flat_map(OwnedItem::variants)
		.flat_map(|variant| [variant.cover_asset_id, variant.preview_asset_id])
		.flatten()
		.collect();
	let assets: HashMap<i32, asset::Model> = Asset::find()
		.filter(asset::Column::Id.is_in(asset_ids))
		.all(db)
		.await?
		.into_iter()
		.map(|asset| (asset.id, asset))
		.collect();
	let url = |id: Option<i32>| {
		CachedAssetInfo::asset_url(id.and_then(|id| assets.get(&id)), &state.s3_public_url)
	};
	for variant in items.items.iter_mut().flat_map(OwnedItem::variants) {
		variant.cover_url = url(variant.cover_asset_id);
		variant.preview_url = url(variant.preview_asset_id);
	}

	let equipped = PlayerEquippedCosmetic::find()
		.filter(player_equipped_cosmetic::Column::PlayerId.eq(player.id))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.slot, row.cosmetic_id))
		.collect();

	let outfits = PlayerOutfit::find()
		.filter(player_outfit::Column::PlayerId.eq(player.id))
		.order_by_desc(player_outfit::Column::Favorite)
		.order_by_asc(player_outfit::Column::Id)
		.all(db)
		.await?;
	let mut outfit_cosmetics: HashMap<i32, HashMap<BodySlot, i32>> = HashMap::new();
	for row in PlayerOutfitCosmetic::find()
		.filter(player_outfit_cosmetic::Column::OutfitId.is_in(outfits.iter().map(|o| o.id)))
		.all(db)
		.await?
	{
		outfit_cosmetics
			.entry(row.outfit_id)
			.or_default()
			.insert(row.slot, row.cosmetic_id);
	}

	Ok(Json(PlayerInventory {
		items,
		equipped,
		outfits: outfits
			.into_iter()
			.map(|outfit| Outfit {
				active: player.active_outfit_id == Some(outfit.id),
				cosmetics: outfit_cosmetics.remove(&outfit.id).unwrap_or_default(),
				id: outfit.id,
				name: outfit.name,
				favorite: outfit.favorite,
				blank: outfit.blank,
				updated_at: outfit.updated_at,
			})
			.collect(),
	}))
}

/// One item per variant group, newest acquisition first, variants in
/// catalogue order.
fn group_variants(
	variants: Vec<OwnedVariant>,
	mut groups: HashMap<i32, cosmetic_group::Model>,
) -> Vec<OwnedItem> {
	let mut grouped: HashMap<i32, Vec<OwnedVariant>> = HashMap::new();
	let mut items = Vec::new();
	for variant in variants {
		match variant.group_id.filter(|id| groups.contains_key(id)) {
			Some(id) => grouped.entry(id).or_default().push(variant),
			None => items.push((variant.acquired_at, OwnedItem::Cosmetic(variant))),
		}
	}
	for (group_id, mut variants) in grouped {
		let Some(group) = groups.remove(&group_id) else {
			continue;
		};
		variants.sort_by_key(|v| (v.variant_order, v.cosmetic_id));
		let Some(newest) = variants.iter().map(|v| v.acquired_at).max() else {
			continue;
		};
		items.push((newest, OwnedItem::Group {
			group_id,
			name: group.name,
			r#type: group.r#type,
			variants,
		}));
	}
	items.sort_by_key(|(acquired_at, _)| Reverse(*acquired_at));
	items.into_iter().map(|(_, item)| item).collect()
}

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use chrono::{DateTime, Duration, Utc};
	use entities::{
		cosmetic_group,
		sea_orm_active_enums::{CosmeticType, TransactionProvider},
	};

	use super::{OwnedItem, OwnedVariant, group_variants};

	fn variant(id: i32, group_id: Option<i32>, order: i32, days_ago: i64) -> OwnedVariant {
		OwnedVariant {
			cosmetic_id: id,
			name: None,
			variant_name: None,
			r#type: CosmeticType::Hat,
			acquired_via: TransactionProvider::Paynow,
			acquired_at: (Utc::now() - Duration::days(days_ago)).fixed_offset(),
			expires_at: None,
			transaction_id: None,
			transaction_line_id: None,
			cover_url: None,
			preview_url: None,
			group_id,
			variant_order: order,
			cover_asset_id: None,
			preview_asset_id: None,
		}
	}

	fn ids(item: &OwnedItem) -> (Option<i32>, Vec<i32>) {
		match item {
			OwnedItem::Group { group_id, variants, .. } => {
				(Some(*group_id), variants.iter().map(|v| v.cosmetic_id).collect())
			}
			OwnedItem::Cosmetic(v) => (None, vec![v.cosmetic_id]),
		}
	}

	#[test]
	fn variants_fold_into_their_group_newest_item_first() {
		let now: DateTime<Utc> = Utc::now();
		let group = cosmetic_group::Model {
			id: 7,
			r#type: CosmeticType::Hat,
			name: "Crown".to_owned(),
			enabled: true,
			created_at: now.fixed_offset(),
			updated_at: now.fixed_offset(),
		};
		let items = group_variants(
			vec![
				variant(1, Some(7), 2, 5),
				variant(2, None, 0, 3),
				variant(3, Some(7), 1, 1),
				// A group we could not load stays a plain cosmetic.
				variant(4, Some(99), 0, 10),
			],
			HashMap::from([(7, group)]),
		);
		assert_eq!(
			items.iter().map(ids).collect::<Vec<_>>(),
			[(Some(7), vec![3, 1]), (None, vec![2]), (None, vec![4])]
		);
	}
}
