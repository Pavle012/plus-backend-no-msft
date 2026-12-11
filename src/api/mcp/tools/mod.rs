mod access;
mod analytics;
mod catalog;
mod chat;
mod events;
mod identity;
mod links;
mod players;
mod settings;
mod store;

use rmcp::model::JsonObject;

use super::untrusted::Source;

#[derive(Debug)]
pub(super) struct ToolSpec {
	pub op: &'static str,
	pub confirm: Option<Confirm>,
	pub untrusted: &'static [(&'static str, Source)],
	pub upload: Option<Upload>,
	pub chat: Option<ChatAs>
}

#[derive(Debug)]
pub(super) struct Confirm {
	pub prompt: &'static str,
	pub when: Option<fn(&JsonObject) -> bool>
}

#[derive(Debug)]
pub(super) struct Upload {
	pub files: &'static [&'static str],
	pub cap: usize
}

#[derive(Debug)]
pub(super) struct ChatAs {
	pub delegator: bool,
	pub target: bool
}

#[derive(Debug)]
pub(super) struct Output {
	pub op: &'static str,
	pub text: Source,
	pub limit: Option<usize>
}

const EXPORT_LIMIT: usize = 32 * 1024 * 1024;

const OUTPUTS: &[Output] = &[Output {
	op: "exportGiftCodes",
	text: Source::Catalog,
	limit: Some(EXPORT_LIMIT)
}];

pub(super) const AREAS: &[&[ToolSpec]] = &[
	identity::TOOLS,
	players::TOOLS,
	catalog::TOOLS,
	store::TOOLS,
	events::TOOLS,
	links::TOOLS,
	analytics::TOOLS,
	chat::TOOLS,
	access::TOOLS,
	settings::TOOLS
];

pub(super) fn all() -> impl Iterator<Item = &'static ToolSpec> {
	AREAS.iter().flat_map(|area| area.iter())
}

pub(super) fn find(op: &str) -> Option<&'static ToolSpec> {
	all().find(|spec| spec.op == op)
}

pub(super) fn largest_cap() -> usize {
	all()
		.filter_map(|spec| spec.upload.as_ref())
		.map(|upload| upload.cap)
		.max()
		.unwrap_or(0)
}

pub(super) fn output(op: &str) -> Option<&'static Output> {
	OUTPUTS.iter().find(|output| output.op == op)
}
