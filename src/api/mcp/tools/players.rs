use super::{Confirm, ToolSpec};
use crate::api::mcp::untrusted::Source;

type Fields = &'static [(&'static str, Source)];

const USERNAMES: Fields = &[("username", Source::Profile)];

const SUBSCRIPTIONS: Fields = &[
	("bundle_name", Source::Catalog),
	("cancel_reason", Source::Billing)
];

pub(super) const TOOLS: &[ToolSpec] = &[
	tool("adminLookupPlayer", USERNAMES),
	tool("adminPlayerCosmetics", &[
		("username", Source::Profile),
		("name", Source::Catalog)
	]),
	tool("adminPlayerSummary", &[
		("username", Source::Profile),
		("name", Source::Staff),
		("client_version", Source::Client),
		("minecraft_version", Source::Client),
		("loader", Source::Client),
		("os", Source::Client),
		("os_version", Source::Client),
		("java_version", Source::Client)
	]),
	tool("adminPlayerInventory", &[
		("name", Source::Catalog),
		("variant_name", Source::Catalog)
	]),
	tool("adminPlayerOrders", &[
		("username", Source::Profile),
		("billing_name", Source::Billing),
		("billing_email", Source::Billing),
		("product_name", Source::Catalog),
		("discount_name", Source::Catalog),
		("applied_coupons", Source::Catalog)
	]),
	tool("adminPlayerSocial", USERNAMES),
	tool("adminPlayerGroups", &[("name", Source::Chat)]),
	tool("adminPlayerActivity", &[
		("client_version", Source::Client),
		("minecraft_version", Source::Client),
		("loader", Source::Client),
		("os", Source::Client),
		("cpu", Source::Client),
		("gpu", Source::Client),
		("event_name", Source::Catalog)
	]),
	tool("adminPlayerSubscriptions", SUBSCRIPTIONS),
	confirmed("adminRemovePlayerFromGroup", "Remove them from this group?"),
	confirmed("adminRemovePlayerFriend", "Remove this player as a friend?"),
	confirmed("adminRemovePlayerBlock", "Lift this block?"),
	confirmed("adminCancelFriendRequest", "Cancel this friend request?"),
	tool("adminSetPlayerInvites", &[]),
	tool("adminLinkPlayerAccount", &[]),
	confirmed("adminUnlinkPlayerAccount", "Unlink their account?"),
	tool("adminCreatePlayerSubscription", SUBSCRIPTIONS),
	tool("lookupPlayerByLinkedAccount", USERNAMES),
	tool("resolveGrantPlayer", USERNAMES),
	tool("createAdminGrant", &[]),
	tool("createAdminGrantBulk", &[]),
	confirmed("revokeAdminGrant", "Revoke this cosmetic?"),
	confirmed(
		"revokeAdminGrantBulk",
		"Remove these cosmetics from these players?"
	),
	tool("impersonatePlayer", &[]),
	tool("listImpersonations", &[
		("username", Source::Profile),
		("reason", Source::Staff),
		("full_reason", Source::Staff)
	]),
	tool("endImpersonation", &[])
];

const fn tool(op: &'static str, untrusted: Fields) -> ToolSpec {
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
	use std::collections::BTreeSet;

	use aide::{axum::ApiRouter, openapi::OpenApi};
	use serde_json::Value;

	use super::{super::identity, TOOLS};
	use crate::api::{
		mcp::registry::{BODY, CONFIRM_FIELD, Gate, Location, Registry, tool_name},
		permissions::perm,
		v0,
		v1
	};

	struct Expected {
		op: &'static str,
		gate: Gate,
		player_only: bool,
		params: &'static [&'static str],
		body: bool,
		confirm: bool
	}

	const VIEW: Gate = Gate::All(perm::VIEW_PLAYERS);
	const MANAGE: Gate = Gate::All(perm::MANAGE_PLAYERS);

	const fn expect(
		op: &'static str,
		gate: Gate,
		params: &'static [&'static str],
		body: bool,
		confirm: bool
	) -> Expected {
		Expected {
			op,
			gate,
			player_only: matches!(gate, Gate::Signed),
			params,
			body,
			confirm
		}
	}

	const EXPECTED: &[Expected] = &[
		expect("getMe", Gate::Signed, &[], false, false),
		expect(
			"lookupPlayerByUsername",
			Gate::Signed,
			&["username"],
			false,
			false
		),
		expect("resolvePlayers", Gate::Signed, &[], true, false),
		expect(
			"adminLookupPlayer",
			Gate::Any(perm::MANAGE_COSMETICS | perm::VIEW_PLAYERS),
			&["name"],
			false,
			false
		),
		expect(
			"adminPlayerCosmetics",
			Gate::All(perm::MANAGE_COSMETICS),
			&["uuid"],
			false,
			false
		),
		expect("adminPlayerSummary", VIEW, &["uuid"], false, false),
		expect(
			"adminPlayerInventory",
			VIEW,
			&["uuid", "page", "nb"],
			false,
			false
		),
		expect(
			"adminPlayerOrders",
			Gate::All(perm::VIEW_PLAYERS | perm::VIEW_ORDERS),
			&["uuid", "cursor", "limit"],
			false,
			false
		),
		expect("adminPlayerSocial", VIEW, &["uuid"], false, false),
		expect(
			"adminPlayerGroups",
			VIEW,
			&["uuid", "page", "nb"],
			false,
			false
		),
		expect(
			"adminPlayerActivity",
			VIEW,
			&["uuid", "start", "end"],
			false,
			false
		),
		expect("adminPlayerSubscriptions", VIEW, &["uuid"], false, false),
		expect(
			"adminRemovePlayerFromGroup",
			MANAGE,
			&["uuid", "group_id"],
			false,
			true
		),
		expect(
			"adminRemovePlayerFriend",
			MANAGE,
			&["uuid", "other"],
			false,
			true
		),
		expect(
			"adminRemovePlayerBlock",
			MANAGE,
			&["uuid", "other"],
			false,
			true
		),
		expect(
			"adminCancelFriendRequest",
			MANAGE,
			&["uuid", "id"],
			false,
			true
		),
		expect("adminSetPlayerInvites", MANAGE, &["uuid"], true, false),
		expect(
			"adminLinkPlayerAccount",
			MANAGE,
			&["uuid", "provider"],
			true,
			false
		),
		expect(
			"adminUnlinkPlayerAccount",
			MANAGE,
			&["uuid", "provider"],
			false,
			true
		),
		expect(
			"adminCreatePlayerSubscription",
			MANAGE,
			&["uuid"],
			true,
			false
		),
		expect(
			"lookupPlayerByLinkedAccount",
			VIEW,
			&["provider", "provider_user_id"],
			false,
			false
		),
		expect("resolveGrantPlayer", MANAGE, &["query"], false, false),
		expect("createAdminGrant", MANAGE, &[], true, false),
		expect("createAdminGrantBulk", MANAGE, &[], true, false),
		expect("revokeAdminGrant", MANAGE, &[], true, true),
		expect("revokeAdminGrantBulk", MANAGE, &[], true, true),
		Expected {
			op: "impersonatePlayer",
			gate: Gate::All(perm::ADMINISTRATOR),
			player_only: true,
			params: &["uuid"],
			body: true,
			confirm: false
		},
		expect(
			"listImpersonations",
			Gate::All(perm::ADMINISTRATOR),
			&["active"],
			false,
			false
		),
		Expected {
			op: "endImpersonation",
			gate: Gate::All(0),
			player_only: true,
			params: &["id"],
			body: false,
			confirm: false
		}
	];

	async fn registry() -> Registry {
		let mut v0_docs = OpenApi::default();
		let _ = v0::setup_router().await.finish_api(&mut v0_docs);
		let mut v1_docs = OpenApi::default();
		let _ = ApiRouter::new()
			.nest("/v1", v1::setup_router().await)
			.finish_api(&mut v1_docs);
		Registry::from_docs(&[&v0_docs, &v1_docs])
	}

	#[tokio::test]
	async fn identity_and_player_tools_reach_their_routes() {
		let registry = registry().await;
		let specs: Vec<_> = identity::TOOLS.iter().chain(TOOLS).collect();
		assert_eq!(specs.len(), EXPECTED.len());

		for expected in EXPECTED {
			let op = expected.op;
			let spec = specs
				.iter()
				.find(|spec| spec.op == op)
				.unwrap_or_else(|| panic!("{op} has no tool spec"));
			let entry = registry
				.get(&tool_name(op))
				.unwrap_or_else(|| panic!("{op} is not in OpenAPI"));

			assert_eq!(entry.gate, expected.gate, "{op}");
			assert_eq!(entry.player_only, expected.player_only, "{op}");
			assert_eq!(entry.body, expected.body, "{op}");
			assert_eq!(entry.confirm.is_some(), expected.confirm, "{op}");
			assert_eq!(
				entry.confirm,
				spec.confirm.as_ref().map(|confirm| confirm.prompt),
				"{op}"
			);
			let params: BTreeSet<&str> = entry
				.params
				.iter()
				.map(|param| param.name.as_str())
				.collect();
			assert_eq!(params, expected.params.iter().copied().collect(), "{op}");

			let schema = serde_json::to_value(entry.tool.input_schema.as_ref())
				.expect("schemas serialize");
			let required: Vec<&str> = schema["required"]
				.as_array()
				.map(|names| names.iter().filter_map(Value::as_str).collect())
				.unwrap_or_default();
			for param in &entry.params {
				assert!(
					schema["properties"].get(&param.name).is_some(),
					"{op} lacks {}",
					param.name
				);
				if param.location == Location::Path {
					assert!(required.contains(&param.name.as_str()), "{op}");
				}
			}
			assert_eq!(
				schema["properties"].get(BODY).is_some(),
				expected.body,
				"{op}"
			);
			assert!(!required.contains(&CONFIRM_FIELD), "{op}");
		}
	}
}
