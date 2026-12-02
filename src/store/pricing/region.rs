//! Regional list prices. Every region is priced in USD, so a regional price is
//! just a different list price and the rest of pricing is unchanged.

use std::{collections::HashMap, sync::Arc, time::Duration};

use entities::{pricing_region, prelude::*, product_region_price};
use moka::future::Cache;
use sea_orm::{
	ColumnTrait as _, Condition, DbErr, EntityTrait, QueryFilter as _, prelude::*,
};
use tokio::sync::Mutex;

use super::display::minor_to_major;
use crate::{store::product_settings::Key, utils::money::to_cents};

/// A multiplier of 1.
pub(crate) const UNIT_MULTIPLIER_BP: i32 = 10_000;
/// Picks up regions changed by `provision-paynow` or another instance.
const REGIONS_TTL: Duration = Duration::from_secs(30);

/// What a product lists at in a region, in USD minor units: the override when
/// there is one, otherwise the base price scaled, halves rounded up.
pub(crate) fn regional_minor(
	base_minor: i64,
	multiplier_bp: i32,
	override_minor: Option<i64>,
) -> i64 {
	override_minor.unwrap_or_else(|| {
		let unit = i64::from(UNIT_MULTIPLIER_BP);
		(base_minor * i64::from(multiplier_bp) + unit / 2) / unit
	})
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Region {
	pub id: String,
	pub name: String,
	pub multiplier_bp: i32,
}

/// Enabled regions by the countries they cover.
#[derive(Debug)]
pub(crate) struct Regions(HashMap<String, Region>);

impl Regions {
	fn new(mut rows: Vec<pricing_region::Model>) -> Self {
		// Should a country sit in two regions, the lower id wins every time.
		rows.sort_by(|a, b| a.paynow_region_id.cmp(&b.paynow_region_id));

		let mut countries = HashMap::new();
		for row in rows.into_iter().filter(|row| row.enabled) {
			let region = Region {
				id: row.paynow_region_id,
				name: row.name,
				multiplier_bp: row.multiplier_bp,
			};
			for country in row.country_codes {
				countries
					.entry(country.to_ascii_uppercase())
					.or_insert_with(|| region.clone());
			}
		}

		Self(countries)
	}

	pub(crate) fn for_country(&self, country: &str) -> Option<&Region> {
		self.0.get(&country.to_ascii_uppercase())
	}
}

#[derive(Debug, Clone)]
pub(crate) struct RegionCache {
	regions: Cache<(), Arc<Regions>>,
	/// Held while pushing regional prices, so edits reach PayNow in order.
	pub pushes: Arc<Mutex<()>>,
}

impl RegionCache {
	pub(crate) fn new() -> Self {
		Self {
			regions: Cache::builder().time_to_live(REGIONS_TTL).build(),
			pushes: Arc::default(),
		}
	}

	pub(crate) async fn get(
		&self,
		db: &DatabaseConnection,
	) -> Result<Arc<Regions>, DbErr> {
		self.regions
			.try_get_with((), async {
				let rows = PricingRegion::find().all(db).await?;
				Ok::<_, DbErr>(Arc::new(Regions::new(rows)))
			})
			.await
			.map_err(|error| DbErr::Custom(error.to_string()))
	}

	pub(crate) async fn invalidate(&self) {
		self.regions.invalidate(&()).await;
	}
}

/// The buyer's region, with its overrides for the products being priced.
#[derive(Debug)]
pub(crate) struct RegionalPrices {
	pub region: Option<Region>,
	overrides: HashMap<Key, i64>,
}

impl RegionalPrices {
	pub(crate) async fn load(
		db: &impl ConnectionTrait,
		region: Option<Region>,
		keys: &[Key],
	) -> Result<Self, DbErr> {
		let overrides = match &region {
			Some(region) if !keys.is_empty() => ProductRegionPrice::find()
				.filter(product_region_price::Column::PaynowRegionId.eq(&region.id))
				.filter(keys.iter().fold(Condition::any(), |any, key| {
					any.add(override_filter(*key))
				}))
				.all(db)
				.await?
				.into_iter()
				.filter_map(|row| Some((override_key(&row)?, row.price_minor)))
				.collect(),
			_ => HashMap::new(),
		};

		Ok(Self { region, overrides })
	}

	pub(crate) fn list_minor(&self, key: Key, base_minor: i64) -> i64 {
		match &self.region {
			Some(region) => regional_minor(
				base_minor,
				region.multiplier_bp,
				self.overrides.get(&key).copied(),
			),
			None => base_minor,
		}
	}

	/// A stored USD list price as this buyer is charged it.
	pub(crate) fn list_price(&self, key: Key, base_price: Option<f32>) -> Option<f32> {
		base_price.map(|price| minor_to_major(self.list_minor(key, to_cents(price))))
	}

	pub(crate) fn region_name(&self) -> Option<String> {
		self.region.as_ref().map(|region| region.name.clone())
	}
}

pub(crate) fn override_filter(key: Key) -> Condition {
	Condition::all().add(match key {
		Key::Cosmetic(id) => product_region_price::Column::CosmeticId.eq(id),
		Key::Group(id) => product_region_price::Column::CosmeticGroupId.eq(id),
		Key::Bundle(id) => product_region_price::Column::BundleId.eq(id),
	})
}

pub(crate) fn override_key(row: &product_region_price::Model) -> Option<Key> {
	row.cosmetic_id
		.map(Key::Cosmetic)
		.or(row.cosmetic_group_id.map(Key::Group))
		.or(row.bundle_id.map(Key::Bundle))
}

#[cfg(test)]
mod tests {
	use chrono::Utc;

	use super::*;

	fn region(id: &str, countries: &[&str], enabled: bool) -> pricing_region::Model {
		pricing_region::Model {
			paynow_region_id: id.to_owned(),
			name: format!("Region {id}"),
			country_codes: countries.iter().map(|c| (*c).to_owned()).collect(),
			multiplier_bp: 5_000,
			enabled,
			updated_at: Utc::now().into(),
		}
	}

	#[test]
	fn a_regional_price_rounds_halves_up_unless_overridden() {
		// 999 * 0.65 = 649.35, 999 * 0.35 = 349.65, 10 * 0.25 = 2.5
		assert_eq!(regional_minor(999, 6_500, None), 649);
		assert_eq!(regional_minor(999, 3_500, None), 350);
		assert_eq!(regional_minor(10, 2_500, None), 3);
		assert_eq!(regional_minor(999, UNIT_MULTIPLIER_BP, None), 999);
		assert_eq!(regional_minor(999, 5_000, Some(0)), 0);
	}

	#[test]
	fn countries_map_to_enabled_regions_lower_id_first() {
		let regions = Regions::new(vec![
			region("b", &["BR"], true),
			region("a", &["br", "AR"], true),
			region("c", &["IN"], false),
		]);

		assert_eq!(regions.for_country("BR").map(|r| r.id.as_str()), Some("a"));
		assert_eq!(regions.for_country("ar").map(|r| r.id.as_str()), Some("a"));
		assert_eq!(regions.for_country("IN"), None);
		assert_eq!(regions.for_country("US"), None);
	}
}
