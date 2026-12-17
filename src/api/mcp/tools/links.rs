use super::{
	ToolSpec,
	store::{Fields, confirmed, tool}
};
use crate::api::mcp::untrusted::Source;

const LINKS: Fields = &[("target_url", Source::Link)];

pub(super) const TOOLS: &[ToolSpec] = &[
	tool("createTrackedLink", LINKS),
	tool("listTrackedLinks", LINKS),
	confirmed(
		"deleteTrackedLink",
		"Delete this tracked link? Its short link stops working.",
		&[]
	)
];
