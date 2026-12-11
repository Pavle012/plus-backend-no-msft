use super::{Confirm, ToolSpec};
use crate::api::mcp::untrusted::Source;

pub(super) type Fields = &'static [(&'static str, Source)];

pub(super) const fn tool(op: &'static str, untrusted: Fields) -> ToolSpec {
	ToolSpec {
		op,
		confirm: None,
		untrusted,
		upload: None,
		chat: None
	}
}

pub(super) const fn confirmed(
	op: &'static str,
	prompt: &'static str,
	untrusted: Fields
) -> ToolSpec {
	ToolSpec {
		op,
		confirm: Some(Confirm { prompt, when: None }),
		untrusted,
		upload: None,
		chat: None
	}
}

const CATALOG: Fields = &[
	("name", Source::Catalog),
	("description", Source::Catalog),
	("variant_name", Source::Catalog)
];

const DISCOUNTS: Fields = &[("name", Source::Catalog), ("description", Source::Catalog)];

const REFERRALS: Fields = &[("name", Source::Staff)];

const ORDERS: Fields = &[
	("username", Source::Profile),
	("billing_name", Source::Billing),
	("billing_email", Source::Billing),
	("product_name", Source::Catalog)
];

const SUBSCRIPTIONS: Fields = &[
	("username", Source::Profile),
	("bundle_name", Source::Catalog),
	("cancel_reason", Source::Billing)
];

pub(super) const TOOLS: &[ToolSpec] = &[
	tool("adminCatalog", CATALOG),
	tool("readListing", &[]),
	tool("replaceListing", &[]),
	confirmed(
		"unlistProduct",
		"Unlist this product from the store? Its PayNow product is deleted.",
		&[]
	),
	tool("listPricingRegions", &[]),
	tool("syncPricingRegions", &[]),
	tool("updatePricingRegion", &[]),
	tool("listRegionalPrices", &[]),
	tool("setRegionalPrice", &[]),
	tool("removeRegionalPrice", &[]),
	tool("listDiscounts", DISCOUNTS),
	tool("createDiscount", DISCOUNTS),
	tool("updateDiscount", DISCOUNTS),
	confirmed("deleteDiscount", "Delete this discount?", &[]),
	tool("listReferrals", REFERRALS),
	tool("createReferral", REFERRALS),
	tool("updateReferral", REFERRALS),
	confirmed(
		"deleteReferral",
		"Delete this creator code? Its tracked links stop crediting it.",
		&[]
	),
	tool("adminOrders", ORDERS),
	tool("adminSubscriptions", SUBSCRIPTIONS),
	confirmed(
		"adminCancelSubscription",
		"Cancel this subscription?",
		SUBSCRIPTIONS
	)
];

#[cfg(test)]
mod tests {
	use aide::{axum::ApiRouter, openapi::OpenApi};
	use axum::http::Method;
	use serde_json::{Value, json};

	use super::{
		super::{ToolSpec, events, links},
		TOOLS
	};
	use crate::api::{
		mcp::registry::{Gate, Location, Registry, tool_name},
		permissions::perm,
		v0,
		v1
	};

	async fn registry() -> Registry {
		let mut legacy = OpenApi::default();
		let _ = v0::setup_router().await.finish_api(&mut legacy);
		let mut current = OpenApi::default();
		let _ = ApiRouter::new()
			.nest("/v1", v1::setup_router().await)
			.finish_api(&mut current);
		Registry::from_docs(&[&legacy, &current])
	}

	const STORE: Gate = Gate::All(perm::MANAGE_STORE);
	const DISCOUNTS: Gate = Gate::All(perm::MANAGE_DISCOUNTS);
	const REFERRALS: Gate = Gate::All(perm::MANAGE_REFERRALS);
	const ORDERS: Gate = Gate::All(perm::VIEW_ORDERS);
	const EVENTS: Gate = Gate::All(perm::MANAGE_EVENTS);
	const LINKS: Gate = Gate::All(perm::MANAGE_LINKS);
	const READERS: Gate = Gate::Any(perm::CATALOG_READERS);
	const CANCELERS: Gate = Gate::Any(perm::MANAGE_STORE | perm::MANAGE_PLAYERS);

	const EXPECTED: &[(Gate, &[&str])] = &[
		(READERS, &["adminCatalog GET /v1/admin/catalog"]),
		(STORE, &[
			"readListing GET /v1/admin/{kind}/{id}/listing",
			"replaceListing PUT /v1/admin/{kind}/{id}/listing body",
			"unlistProduct POST /v1/admin/{kind}/{id}/unlist",
			"listPricingRegions GET /v1/admin/pricing/regions",
			"syncPricingRegions POST /v1/admin/pricing/regions/sync",
			"updatePricingRegion PATCH /v1/admin/pricing/regions/{region} body",
			"listRegionalPrices GET /v1/admin/pricing/{kind}/{id}/regions",
			"setRegionalPrice PUT /v1/admin/pricing/{kind}/{id}/regions/{region} body",
			"removeRegionalPrice DELETE /v1/admin/pricing/{kind}/{id}/regions/{region}"
		]),
		(DISCOUNTS, &[
			"listDiscounts GET /v1/admin/discounts",
			"createDiscount POST /v1/admin/discounts body",
			"updateDiscount POST /v1/admin/discounts/{id} body",
			"deleteDiscount DELETE /v1/admin/discounts/{id}"
		]),
		(REFERRALS, &[
			"listReferrals GET /v1/admin/referrals",
			"createReferral POST /v1/admin/referrals body",
			"updateReferral POST /v1/admin/referrals/{code} body",
			"deleteReferral DELETE /v1/admin/referrals/{code}"
		]),
		(ORDERS, &[
			"adminOrders GET /v1/admin/orders",
			"adminSubscriptions GET /v1/admin/subscriptions"
		]),
		(CANCELERS, &[
			"adminCancelSubscription POST /v1/admin/subscriptions/{id}/cancel body"
		]),
		(EVENTS, &[
			"listEvents GET /v1/admin/events",
			"createEvent POST /v1/admin/events body",
			"updateEvent POST /v1/admin/events/{id} body",
			"deleteEvent DELETE /v1/admin/events/{id}",
			"listEventClaims GET /v1/admin/events/{id}/claims",
			"listGiftCodes GET /v1/admin/gift-codes",
			"createGiftCode POST /v1/admin/gift-codes body",
			"updateGiftCode POST /v1/admin/gift-codes/{id} body",
			"deleteGiftCode DELETE /v1/admin/gift-codes/{id}",
			"listGiftCodeRedemptions GET /v1/admin/gift-codes/{id}/redemptions",
			"generateGiftCode GET /v1/admin/gift-codes/generate",
			"bulkGiftCodes POST /v1/admin/gift-codes/bulk body",
			"revokeGiftCode POST /v1/admin/gift-codes/{id}/revoke body",
			"exportGiftCodes GET /v1/admin/gift-codes/export",
			"listGiftCodeGroups GET /v1/admin/gift-code-groups",
			"createGiftCodeGroup POST /v1/admin/gift-code-groups body",
			"listGiftCodeRecipients GET /v1/admin/gift-code-groups/recipients",
			"getGiftCodeGroup GET /v1/admin/gift-code-groups/{id}",
			"updateGiftCodeGroup POST /v1/admin/gift-code-groups/{id} body",
			"deleteGiftCodeGroup DELETE /v1/admin/gift-code-groups/{id}",
			"addGiftCodeGroupCodes POST /v1/admin/gift-code-groups/{id}/codes body"
		]),
		(LINKS, &[
			"createTrackedLink POST /links body",
			"listTrackedLinks GET /links",
			"deleteTrackedLink DELETE /links/{slug}"
		])
	];

	fn ours() -> impl Iterator<Item = &'static ToolSpec> {
		TOOLS.iter().chain(events::TOOLS).chain(links::TOOLS)
	}

	fn listed(schema: &Value, key: &str, name: &str) -> bool {
		schema[key]
			.as_array()
			.is_some_and(|names| names.contains(&json!(name)))
	}

	#[tokio::test]
	async fn every_tool_matches_its_route() {
		let registry = registry().await;
		let routes: Vec<(Gate, &str)> = EXPECTED
			.iter()
			.flat_map(|&(gate, routes)| routes.iter().map(move |&route| (gate, route)))
			.collect();
		assert_eq!(ours().count(), routes.len());

		for (gate, route) in routes {
			let words: Vec<&str> = route.split(' ').collect();
			let [op, method, path, rest @ ..] = words.as_slice() else {
				panic!("{route} is not an operation, a method and a path");
			};
			let (op, path) = (*op, *path);
			let method = Method::from_bytes(method.as_bytes()).expect("a method");
			let body = rest == ["body"];
			let spec = ours()
				.find(|spec| spec.op == op)
				.unwrap_or_else(|| panic!("{op} has no tool"));
			let entry = registry
				.get(&tool_name(op))
				.unwrap_or_else(|| panic!("{op} is missing from OpenAPI"));
			let schema = serde_json::to_value(entry.tool.input_schema.as_ref())
				.expect("schemas serialize");

			assert_eq!(entry.method, method, "{op}");
			assert_eq!(entry.path, path, "{op}");
			assert_eq!(entry.gate, gate, "{op}");
			assert!(!entry.player_only, "{op}");
			assert_eq!(entry.body, body, "{op}");
			assert_eq!(listed(&schema, "required", "body"), body, "{op}");
			assert_eq!(
				entry
					.tool
					.annotations
					.as_ref()
					.and_then(|hints| hints.read_only_hint),
				Some(method == Method::GET),
				"{op}"
			);

			for name in path
				.split('{')
				.skip(1)
				.filter_map(|rest| rest.split_once('}'))
				.map(|(name, _)| name)
			{
				assert!(
					entry.params.iter().any(|param| param.name == name
						&& param.location == Location::Path
						&& param.required),
					"{op} lacks the path param {name}"
				);
				assert!(listed(&schema, "required", name), "{op} {name}");
			}

			let confirm = spec.confirm.as_ref();
			assert_eq!(entry.confirm, confirm.map(|confirm| confirm.prompt), "{op}");
			assert_eq!(
				schema["properties"].get("confirm").is_some(),
				confirm.is_some(),
				"{op}"
			);
			assert_eq!(
				listed(&schema, "required", "confirm"),
				confirm.is_some_and(|confirm| confirm.when.is_none()),
				"{op}"
			);
			if confirm.is_some() {
				assert_eq!(
					entry
						.tool
						.annotations
						.as_ref()
						.and_then(|hints| hints.destructive_hint),
					Some(true),
					"{op}"
				);
			}
		}
	}

	#[test]
	fn the_panel_confirms_are_kept() {
		let confirming: Vec<&str> = ours()
			.filter(|spec| spec.confirm.is_some())
			.map(|spec| spec.op)
			.collect();
		assert_eq!(confirming, [
			"unlistProduct",
			"deleteDiscount",
			"deleteReferral",
			"adminCancelSubscription",
			"deleteEvent",
			"deleteGiftCode",
			"bulkGiftCodes",
			"revokeGiftCode",
			"deleteGiftCodeGroup",
			"deleteTrackedLink"
		]);
	}
}
