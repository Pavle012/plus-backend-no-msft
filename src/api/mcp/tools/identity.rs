use super::ToolSpec;
use crate::api::mcp::untrusted::Source;

pub(super) const TOOLS: &[ToolSpec] = &[
	ToolSpec {
		op: "getMe",
		confirm: None,
		untrusted: &[("username", Source::Profile), ("name", Source::Staff)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "lookupPlayerByUsername",
		confirm: None,
		untrusted: &[("username", Source::Profile)],
		upload: None,
		chat: None
	},
	ToolSpec {
		op: "resolvePlayers",
		confirm: None,
		untrusted: &[("username", Source::Profile)],
		upload: None,
		chat: None
	}
];
