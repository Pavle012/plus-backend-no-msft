use super::ToolSpec;
use crate::api::mcp::untrusted::Source;

pub(super) const TOOLS: &[ToolSpec] = &[
	ToolSpec {
		op: "getServerSettings",
		confirm: None,
		untrusted: &[],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "updateServerSettings",
		confirm: None,
		untrusted: &[],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "listAuditEvents",
		confirm: None,
		untrusted: &[
			("actor_username", Source::Profile),
			("api_token_label", Source::Staff),
			("client_name", Source::Client),
			("client_version", Source::Client),
			("input", Source::Staff)
		],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "listMyAuditEvents",
		confirm: None,
		untrusted: &[
			("client_name", Source::Client),
			("client_version", Source::Client),
			("input", Source::Staff)
		],
		upload: None,
		chat: None
	}
];

#[cfg(test)]
mod tests {
	use super::TOOLS;
	use crate::api::mcp::{registry::tool_name, tools::find};

	const ROUTES: &str = concat!(
		include_str!("../../v1/settings.rs"),
		include_str!("../../v1/audit.rs")
	);

	#[test]
	fn every_operation_is_declared_by_its_route() {
		for spec in TOOLS {
			assert!(
				ROUTES.contains(&format!("\"{}\"", spec.op)),
				"{} has no route",
				spec.op
			);
			assert!(find(spec.op).is_some());
		}
	}

	#[test]
	fn names_match_the_spec() {
		let names: Vec<String> = TOOLS.iter().map(|spec| tool_name(spec.op)).collect();
		assert_eq!(
			names,
			[
				"get_server_settings",
				"update_server_settings",
				"list_audit_events",
				"list_my_audit_events"
			]
		);
		assert!(TOOLS.iter().all(|spec| spec.confirm.is_none()));
	}
}
