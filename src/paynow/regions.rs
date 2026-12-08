use reqwest::Method;

use super::{
	PayNowClient, PayNowError,
	models::{PricingRegion, UpdatePricingRegion},
};

/// Regional prices are USD amounts, like every other price the backend sets.
const REGION_CURRENCY: &str = "usd";

impl PayNowClient {
	pub(crate) async fn pricing_regions(
		&self,
	) -> Result<Vec<PricingRegion>, PayNowError> {
		self.get("/products/pricing/regions").await
	}

	/// `tax_inclusive` is left out, so PayNow keeps whatever the region has.
	pub(crate) async fn update_store_region(
		&self,
		region_id: &str,
		enabled: bool,
	) -> Result<(), PayNowError> {
		self.send_empty(
			Method::PATCH,
			&format!("/products/pricing/regions/{region_id}"),
			&UpdatePricingRegion {
				currency: REGION_CURRENCY,
				enabled,
				price: None,
			},
		)
		.await
	}

	/// `price` is in USD minor units; `None` only switches the override off.
	pub(crate) async fn update_product_region(
		&self,
		product_id: &str,
		region_id: &str,
		price: Option<i64>,
	) -> Result<(), PayNowError> {
		self.send_empty(
			Method::PATCH,
			&format!("/products/{product_id}/pricing/regions/{region_id}"),
			&UpdatePricingRegion {
				currency: REGION_CURRENCY,
				enabled: price.is_some(),
				price,
			},
		)
		.await
	}
}
