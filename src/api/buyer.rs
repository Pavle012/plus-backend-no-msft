//! Where the person making a request is, as far as pricing cares.

use std::convert::Infallible;

use aide::{generate::GenContext, openapi::Operation, operation::OperationInput};
use axum::{
	extract::FromRequestParts,
	http::{StatusCode, request::Parts},
	response::Response,
};

use crate::{
	api::{ApiState, error_response},
	store::pricing::Region,
};

/// Cloudflare's placeholders: `XX` for an unresolvable address, `T1` for Tor.
const UNRESOLVED_COUNTRIES: [&str; 2] = ["XX", "T1"];

/// The ISO 3166-1 alpha-2 country Cloudflare places the caller in.
#[derive(Debug)]
pub(crate) struct ClientCountry(pub(crate) Option<String>);

fn normalize_country(value: &str) -> Option<String> {
	let country = value.trim().to_ascii_uppercase();

	(country.len() == 2
		&& country.bytes().all(|b| b.is_ascii_uppercase())
		&& !UNRESOLVED_COUNTRIES.contains(&country.as_str()))
	.then_some(country)
}

impl OperationInput for ClientCountry {
	fn operation_input(_ctx: &mut GenContext, _operation: &mut Operation) {}
}

impl<S: Sync> FromRequestParts<S> for ClientCountry {
	type Rejection = Infallible;

	async fn from_request_parts(
		parts: &mut Parts,
		_state: &S,
	) -> Result<Self, Self::Rejection> {
		Ok(Self(
			parts
				.headers
				.get("cf-ipcountry")
				.and_then(|value| value.to_str().ok())
				.and_then(normalize_country),
		))
	}
}

/// The caller's country and the enabled pricing region it falls in.
#[derive(Debug)]
pub(crate) struct BuyerRegion {
	pub(crate) country: Option<String>,
	pub(crate) region: Option<Region>,
}

impl OperationInput for BuyerRegion {
	fn operation_input(_ctx: &mut GenContext, _operation: &mut Operation) {}
}

impl FromRequestParts<ApiState> for BuyerRegion {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState,
	) -> Result<Self, Self::Rejection> {
		let Ok(ClientCountry(country)) =
			ClientCountry::from_request_parts(parts, state).await;
		let region = match &country {
			Some(country) => state
				.pricing_regions
				.get(&state.database)
				.await
				.map_err(|error| {
					error_response(StatusCode::INTERNAL_SERVER_ERROR, error)
				})?
				.for_country(country)
				.cloned(),
			None => None,
		};

		Ok(Self { country, region })
	}
}

#[cfg(test)]
mod tests {
	use super::normalize_country;

	#[test]
	fn keeps_country_codes_and_drops_everything_else() {
		assert_eq!(normalize_country("pl").as_deref(), Some("PL"));
		assert_eq!(normalize_country("DE").as_deref(), Some("DE"));

		for unresolved in ["XX", "T1", "", "GBR", "1", "P1", "  "] {
			assert_eq!(
				normalize_country(unresolved),
				None,
				"{unresolved:?} is not a country we can store",
			);
		}
	}
}
