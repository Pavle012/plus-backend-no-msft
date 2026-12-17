use rmcp::model::JsonObject;

use super::{
	Confirm,
	ToolSpec,
	store::{Fields, confirmed, tool}
};
use crate::api::mcp::untrusted::Source;

const EVENTS: Fields = &[
	("name", Source::Catalog),
	("description", Source::Catalog),
	("message", Source::Catalog)
];

const CLAIMS: Fields = &[
	("username", Source::Profile),
	("name", Source::Catalog),
	("message", Source::Catalog)
];

const GROUPS: Fields = &[
	("name", Source::Catalog),
	("description", Source::Catalog),
	("message", Source::Catalog),
	("recipient", Source::Staff),
	("notes", Source::Staff),
	("username", Source::Profile)
];

const RECIPIENTS: Fields = &[("recipient", Source::Staff)];

fn takes_back(arguments: &JsonObject) -> bool {
	arguments
		.get("body")
		.and_then(|body| body.get("action"))
		.and_then(|action| action.as_str())
		.is_some_and(|action| matches!(action, "delete" | "revoke"))
}

pub(super) const TOOLS: &[ToolSpec] = &[
	tool("listEvents", EVENTS),
	tool("createEvent", EVENTS),
	tool("updateEvent", EVENTS),
	confirmed("deleteEvent", "Delete this event?", &[]),
	tool("listEventClaims", CLAIMS),
	tool("listGiftCodes", GROUPS),
	tool("createGiftCode", GROUPS),
	tool("updateGiftCode", GROUPS),
	confirmed(
		"deleteGiftCode",
		"Delete this gift code? Players keep what they already got.",
		&[]
	),
	tool("listGiftCodeRedemptions", CLAIMS),
	tool("generateGiftCode", &[]),
	ToolSpec {
		op: "bulkGiftCodes",
		confirm: Some(Confirm {
			prompt: "Delete these gift codes, or take back what they gave out?",
			when: Some(takes_back)
		}),
		untrusted: &[],
		upload: None,
		chat: None
	},
	confirmed(
		"revokeGiftCode",
		"Revoke this gift code's redemptions? Players lose what it gave them, except \
		 anything they also got another way. External rewards stay.",
		&[]
	),
	tool("exportGiftCodes", &[]),
	tool("listGiftCodeGroups", GROUPS),
	tool("createGiftCodeGroup", GROUPS),
	tool("listGiftCodeRecipients", RECIPIENTS),
	tool("getGiftCodeGroup", GROUPS),
	tool("updateGiftCodeGroup", GROUPS),
	confirmed(
		"deleteGiftCodeGroup",
		"Delete this gift code group and every code in it? Players keep what they \
		 already got.",
		&[]
	),
	tool("addGiftCodeGroupCodes", &[])
];

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::takes_back;

	#[test]
	fn bulk_confirms_only_deletes_and_revokes() {
		let asks = |action: &str| {
			takes_back(
				json!({"body": {"ids": [1], "action": action}})
					.as_object()
					.expect("an object")
			)
		};
		assert!(asks("delete"));
		assert!(asks("revoke"));
		assert!(!asks("enable"));
		assert!(!asks("disable"));
		assert!(!takes_back(json!({}).as_object().expect("an object")));
	}
}
