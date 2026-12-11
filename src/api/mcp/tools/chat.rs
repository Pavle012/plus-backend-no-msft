use super::{ChatAs, Confirm, ToolSpec};
use crate::api::mcp::untrusted::Source;

const FIELDS: &[(&str, Source)] = &[
	("username", Source::Profile),
	("name", Source::Chat),
	("content", Source::Chat)
];

const SELF: ChatAs = ChatAs {
	delegator: false,
	target: false
};

const DELEGATOR: ChatAs = ChatAs {
	delegator: true,
	target: false
};

const TARGET: ChatAs = ChatAs {
	delegator: false,
	target: true
};

const ANYONE: ChatAs = ChatAs {
	delegator: true,
	target: true
};

pub(super) const TOOLS: &[ToolSpec] = &[
	ToolSpec {
		op: "listSpecialChatTargets",
		confirm: None,
		untrusted: FIELDS,
		upload: None,
		chat: None
	},
	chat("listDelegations", SELF),
	chat("listGroupsPaged", ANYONE),
	chat("openDirectMessage", SELF),
	chat("createGroup", SELF),
	chat("listGroupMessages", ANYONE),
	chat("sendGroupMessage", ANYONE),
	chat("editGroupMessage", DELEGATOR),
	confirmed("deleteGroupMessage", DELEGATOR, "Delete this message?"),
	chat("markGroupRead", ANYONE),
	chat("renameGroup", SELF),
	chat("addGroupMember", SELF),
	confirmed(
		"removeGroupMember",
		SELF,
		"Remove this player from the group? If it's you, you'll leave it."
	),
	confirmed("claimSpecialChatGroup", TARGET, "Convert to a normal chat?"),
	chat("listFriendsPaged", SELF),
	confirmed("removeFriend", SELF, "Unfriend this player?"),
	chat("listBlockedPlayersPaged", SELF),
	confirmed("blockPlayer", SELF, "Block this player?"),
	chat("unblockPlayer", SELF),
	chat("listIncomingFriendRequestsPaged", SELF),
	chat("listOutgoingFriendRequestsPaged", SELF),
	chat("countFriendRequests", SELF),
	chat("sendFriendRequest", SELF),
	chat("acceptFriendRequest", SELF),
	chat("declineFriendRequest", SELF),
	chat("cancelFriendRequest", SELF),
	chat("getRelationship", SELF)
];

const fn chat(op: &'static str, accounts: ChatAs) -> ToolSpec {
	ToolSpec {
		op,
		confirm: None,
		untrusted: FIELDS,
		upload: None,
		chat: Some(accounts)
	}
}

const fn confirmed(op: &'static str, accounts: ChatAs, prompt: &'static str) -> ToolSpec {
	ToolSpec {
		op,
		confirm: Some(Confirm { prompt, when: None }),
		untrusted: FIELDS,
		upload: None,
		chat: Some(accounts)
	}
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeSet;

	use aide::{axum::ApiRouter, openapi::OpenApi};
	use serde_json::Value;

	use super::{FIELDS, TOOLS};
	use crate::api::{
		mcp::{
			act_as::{DELEGATOR, FIELD, TARGET},
			registry::{BODY, CONFIRM_FIELD, Gate, Location, Registry, tool_name}
		},
		permissions::perm,
		v0,
		v1
	};

	struct Expected {
		op: &'static str,
		gate: Gate,
		player_only: bool,
		chat: bool,
		params: &'static [&'static str],
		body: bool,
		confirm: bool,
		accounts: &'static [&'static str]
	}

	const CHAT_GATE: Gate = Gate::Any(perm::USE_SPECIAL_CHAT | perm::ACT_AS_DELEGATE);
	const PAGE: &[&str] = &["cursor", "limit"];
	const SELF: &[&str] = &[];
	const BOTH: &[&str] = &[DELEGATOR, TARGET];

	const fn chat(
		op: &'static str,
		params: &'static [&'static str],
		body: bool,
		confirm: bool,
		accounts: &'static [&'static str]
	) -> Expected {
		Expected {
			op,
			gate: CHAT_GATE,
			player_only: true,
			chat: true,
			params,
			body,
			confirm,
			accounts
		}
	}

	const EXPECTED: &[Expected] = &[
		Expected {
			op: "listSpecialChatTargets",
			gate: Gate::All(perm::USE_SPECIAL_CHAT),
			player_only: false,
			chat: false,
			params: &[],
			body: false,
			confirm: false,
			accounts: SELF
		},
		chat("listDelegations", &[], false, false, SELF),
		chat(
			"listGroupsPaged",
			&["cursor", "limit", "awaiting_reply"],
			false,
			false,
			BOTH
		),
		chat("openDirectMessage", &["player"], false, false, SELF),
		chat("createGroup", &[], true, false, SELF),
		chat(
			"listGroupMessages",
			&["id", "before", "limit"],
			false,
			false,
			BOTH
		),
		chat("sendGroupMessage", &["id"], true, false, BOTH),
		chat("editGroupMessage", &["id", "message_id"], true, false, &[
			DELEGATOR
		]),
		chat("deleteGroupMessage", &["id", "message_id"], false, true, &[
			DELEGATOR
		]),
		chat("markGroupRead", &["id", "message_id"], false, false, BOTH),
		chat("renameGroup", &["id"], true, false, SELF),
		chat("addGroupMember", &["id", "player"], false, false, SELF),
		chat("removeGroupMember", &["id", "player"], false, true, SELF),
		chat("claimSpecialChatGroup", &["id"], false, true, &[TARGET]),
		chat("listFriendsPaged", PAGE, false, false, SELF),
		chat("removeFriend", &["player"], false, true, SELF),
		chat("listBlockedPlayersPaged", PAGE, false, false, SELF),
		chat("blockPlayer", &["player"], false, true, SELF),
		chat("unblockPlayer", &["player"], false, false, SELF),
		chat("listIncomingFriendRequestsPaged", PAGE, false, false, SELF),
		chat("listOutgoingFriendRequestsPaged", PAGE, false, false, SELF),
		chat("countFriendRequests", &[], false, false, SELF),
		chat("sendFriendRequest", &["id"], false, false, SELF),
		chat("acceptFriendRequest", &["id"], false, false, SELF),
		chat("declineFriendRequest", &["id"], false, false, SELF),
		chat("cancelFriendRequest", &["id"], false, false, SELF),
		chat("getRelationship", &["player"], false, false, SELF)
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
	async fn chat_tools_reach_their_routes() {
		let registry = registry().await;
		assert_eq!(TOOLS.len(), EXPECTED.len());

		for expected in EXPECTED {
			let op = expected.op;
			let spec = TOOLS
				.iter()
				.find(|spec| spec.op == op)
				.unwrap_or_else(|| panic!("{op} has no tool spec"));
			let entry = registry
				.get(&tool_name(op))
				.unwrap_or_else(|| panic!("{op} is not in OpenAPI"));

			assert_eq!(entry.gate, expected.gate, "{op}");
			assert_eq!(entry.player_only, expected.player_only, "{op}");
			assert_eq!(entry.chat(), expected.chat, "{op}");
			assert_eq!(entry.body, expected.body, "{op}");
			assert_eq!(entry.confirm.is_some(), expected.confirm, "{op}");
			assert_eq!(
				entry.confirm,
				spec.confirm.as_ref().map(|confirm| confirm.prompt),
				"{op}"
			);
			assert_eq!(
				spec.untrusted
					.iter()
					.map(|(key, _)| *key)
					.collect::<Vec<_>>(),
				FIELDS.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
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
			assert_eq!(required.contains(&CONFIRM_FIELD), expected.confirm, "{op}");

			let accounts: BTreeSet<&str> = schema["properties"][FIELD]["oneOf"]
				.as_array()
				.into_iter()
				.flatten()
				.filter_map(|option| option["required"][0].as_str())
				.collect();
			assert_eq!(
				accounts,
				expected.accounts.iter().copied().collect(),
				"{op}"
			);
			assert!(!required.contains(&FIELD), "{op}");
		}
	}
}
