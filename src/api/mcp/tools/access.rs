use super::{Confirm, ToolSpec};
use crate::api::mcp::untrusted::Source;

pub(super) const TOOLS: &[ToolSpec] = &[
	ToolSpec {
		op: "listRoles",
		confirm: None,
		untrusted: &[("name", Source::Staff)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "createRole",
		confirm: None,
		untrusted: &[("name", Source::Staff)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "updateRole",
		confirm: None,
		untrusted: &[("name", Source::Staff)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "deleteRole",
		confirm: Some(Confirm {
			prompt: "Delete this role? Everyone who holds it loses its permissions.",
			when: None
		}),
		untrusted: &[],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "listRoleMembers",
		confirm: None,
		untrusted: &[("username", Source::Profile)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "listPlayerRoles",
		confirm: None,
		untrusted: &[("name", Source::Staff)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "assignRole",
		confirm: Some(Confirm {
			prompt: "Give this role to this player? They get all of its permissions.",
			when: None
		}),
		untrusted: &[],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "unassignRole",
		confirm: Some(Confirm {
			prompt: "Remove this role from this player? They lose its permissions.",
			when: None
		}),
		untrusted: &[],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "listApiTokens",
		confirm: None,
		untrusted: &[("label", Source::Staff)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "createApiToken",
		confirm: None,
		untrusted: &[("label", Source::Staff)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "revokeApiToken",
		confirm: Some(Confirm {
			prompt: "Revoke this API token? The service using it stops working at once.",
			when: None
		}),
		untrusted: &[],
		upload: None,
		chat: None
	}
];

#[cfg(test)]
mod tests {
	use super::TOOLS;
	use crate::api::mcp::{registry::tool_name, tools::find};

	const ROUTES: &str = concat!(
		include_str!("../../v1/roles.rs"),
		include_str!("../../v1/tokens.rs")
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
				"list_roles",
				"create_role",
				"update_role",
				"delete_role",
				"list_role_members",
				"list_player_roles",
				"assign_role",
				"unassign_role",
				"list_api_tokens",
				"create_api_token",
				"revoke_api_token"
			]
		);
	}

	#[test]
	fn only_the_destructive_tools_confirm() {
		let confirming: Vec<&str> = TOOLS
			.iter()
			.filter(|spec| spec.confirm.is_some())
			.map(|spec| spec.op)
			.collect();
		assert_eq!(
			confirming,
			["deleteRole", "assignRole", "unassignRole", "revokeApiToken"]
		);
		assert!(TOOLS.iter().all(|spec| spec
			.confirm
			.as_ref()
			.is_none_or(|confirm| confirm.when.is_none())));
	}
}
