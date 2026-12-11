use super::{Confirm, ToolSpec};
use crate::api::mcp::untrusted::Source;

const CLIENT_STRINGS: &[(&str, Source)] = &[
	("minecraft_version", Source::Client),
	("loader", Source::Client),
	("client_version", Source::Client),
	("mod_id", Source::Client),
	("from_version", Source::Client),
	("to_version", Source::Client),
	("bundle", Source::Client)
];

const EVENT_NAMES: &[(&str, Source)] = &[
	("name", Source::Catalog),
	("slug", Source::Catalog),
	("slot", Source::Catalog)
];

const GIFT_CODE_GROUPS: &[(&str, Source)] = &[
	("name", Source::Catalog),
	("prefix", Source::Catalog),
	("group_name", Source::Catalog),
	("group_prefix", Source::Catalog),
	("recipient", Source::Staff),
	("notes", Source::Staff),
	("username", Source::Profile),
	("client_version", Source::Client)
];

pub(super) const TOOLS: &[ToolSpec] = &[
	tool("getAnalyticsOverview", &[]),
	tool("getAnalyticsDaily", &[]),
	tool("getAnalyticsRetention", &[]),
	tool("getAnalyticsEngagementRetention", &[]),
	tool("getAnalyticsCountries", &[]),
	tool("getAnalyticsActivity", &[]),
	tool("getAnalyticsSessions", &[]),
	tool("getAnalyticsCatalog", &[
		("name", Source::Catalog),
		("variant_name", Source::Catalog)
	]),
	tool("getAnalyticsMonetization", &[]),
	tool("getAnalyticsMods", &[("mod_id", Source::Client)]),
	tool("getAnalyticsPerf", CLIENT_STRINGS),
	tool("getAnalyticsPerfDaily", CLIENT_STRINGS),
	tool("getAnalyticsPerfAfk", &[]),
	tool("getAnalyticsPerfProfiles", CLIENT_STRINGS),
	tool("getAnalyticsPerfProfile", &[]),
	tool("getAnalyticsLinkedAccounts", &[]),
	tool("getAnalyticsClients", &[("value", Source::Client)]),
	tool("getAnalyticsHealth", &[]),
	tool("getAnalyticsRealtime", &[]),
	tool("getAnalyticsOrders", &[
		("name", Source::Catalog),
		("code", Source::Catalog)
	]),
	tool("getAnalyticsEvents", EVENT_NAMES),
	tool("getAnalyticsEvent", EVENT_NAMES),
	tool("getAnalyticsGiftCodes", GIFT_CODE_GROUPS),
	tool("getAnalyticsGiftCodeGroup", GIFT_CODE_GROUPS),
	tool("getAnalyticsLinks", &[("target_url", Source::Link)]),
	tool("getAnalyticsMarkers", &[
		("title", Source::Staff),
		("body", Source::Staff),
		("author", Source::Profile),
		("name", Source::Catalog),
		("tags", Source::Staff)
	]),
	tool("createAnalyticsNote", &[]),
	tool("updateAnalyticsNote", &[]),
	confirmed(
		"deleteAnalyticsNote",
		"Delete this note? It disappears from every chart."
	),
	tool("createAnalyticsNoteTag", &[]),
	tool("updateAnalyticsNoteTag", &[]),
	confirmed(
		"deleteAnalyticsNoteTag",
		"Delete this tag? Its notes are kept, untagged."
	)
];

const fn tool(
	op: &'static str,
	untrusted: &'static [(&'static str, Source)]
) -> ToolSpec {
	ToolSpec {
		op,
		confirm: None,
		untrusted,
		upload: None,
		chat: None
	}
}

const fn confirmed(op: &'static str, prompt: &'static str) -> ToolSpec {
	ToolSpec {
		op,
		confirm: Some(Confirm { prompt, when: None }),
		untrusted: &[],
		upload: None,
		chat: None
	}
}

#[cfg(test)]
mod tests {
	use aide::{axum::ApiRouter, openapi::OpenApi};
	use serde_json::{Value, json};

	use super::TOOLS;
	use crate::api::{
		mcp::registry::{Gate, Registry, tool_name},
		permissions::perm,
		v1
	};

	const PERIODS: &[&str] = &[
		"getAnalyticsOverview",
		"getAnalyticsDaily",
		"getAnalyticsRetention",
		"getAnalyticsEngagementRetention",
		"getAnalyticsCountries",
		"getAnalyticsActivity",
		"getAnalyticsSessions",
		"getAnalyticsCatalog",
		"getAnalyticsMonetization",
		"getAnalyticsMods",
		"getAnalyticsPerfDaily",
		"getAnalyticsLinkedAccounts",
		"getAnalyticsClients",
		"getAnalyticsOrders",
		"getAnalyticsGiftCodes",
		"getAnalyticsLinks",
		"getAnalyticsMarkers"
	];

	const BY_ID: &[&str] = &[
		"getAnalyticsPerfProfile",
		"getAnalyticsEvent",
		"getAnalyticsGiftCodeGroup",
		"updateAnalyticsNote",
		"deleteAnalyticsNote",
		"updateAnalyticsNoteTag",
		"deleteAnalyticsNoteTag"
	];

	const WITH_BODY: &[&str] = &[
		"createAnalyticsNote",
		"updateAnalyticsNote",
		"createAnalyticsNoteTag",
		"updateAnalyticsNoteTag"
	];

	const REVENUE: &[&str] = &["getAnalyticsMonetization", "getAnalyticsOrders"];

	#[tokio::test]
	async fn every_analytics_tool_wraps_its_route() {
		let mut openapi = OpenApi::default();
		let _ = ApiRouter::new()
			.nest("/v1", v1::setup_router().await)
			.finish_api(&mut openapi);
		let registry = Registry::from_docs(&[&openapi]);

		assert_eq!(TOOLS.len(), 32);
		for spec in TOOLS {
			let name = tool_name(spec.op);
			let entry = registry
				.get(&name)
				.unwrap_or_else(|| panic!("{} has no route", spec.op));
			let schema = serde_json::to_value(entry.tool.input_schema.as_ref())
				.expect("schemas serialize");
			let required = schema["required"].as_array().cloned().unwrap_or_default();
			let needs = |field: &str| required.contains(&Value::from(field));

			let bits = if REVENUE.contains(&spec.op) {
				perm::VIEW_ANALYTICS | perm::VIEW_REVENUE
			} else {
				perm::VIEW_ANALYTICS
			};
			assert_eq!(entry.gate, Gate::All(bits), "{name}");
			assert!(entry.keys, "{name}");
			assert!(!entry.player_only, "{name}");
			assert_eq!(entry.reads(), name.starts_with("get_"), "{name}");

			assert_eq!(
				entry.confirm,
				spec.confirm.as_ref().map(|confirm| confirm.prompt),
				"{name}"
			);
			assert_eq!(needs("confirm"), spec.confirm.is_some(), "{name}");

			if PERIODS.contains(&spec.op) {
				for bound in ["start", "end"] {
					assert_eq!(
						schema["properties"][bound]["format"],
						json!("date"),
						"{name} lacks {bound}"
					);
					assert!(!needs(bound), "{name}");
				}
			}
			assert_eq!(needs("id"), BY_ID.contains(&spec.op), "{name}");
			assert_eq!(entry.body, WITH_BODY.contains(&spec.op), "{name}");
			assert_eq!(needs("body"), WITH_BODY.contains(&spec.op), "{name}");
		}

		let links = registry.get("get_analytics_links").expect("a links tool");
		let schema = serde_json::to_value(links.tool.input_schema.as_ref())
			.expect("schemas serialize");
		assert!(schema["properties"].get("slug").is_some());
	}
}
