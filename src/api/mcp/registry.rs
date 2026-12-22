use std::{
	collections::{HashMap, HashSet},
	sync::Arc
};

use aide::openapi::OpenApi;
use axum::http::Method;
use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use super::{
	act_as,
	confirm::CODE_FIELD,
	limits::{Area, ClientLimits},
	tools::{self, ToolSpec},
	upload
};
use crate::api::{
	api_tokens::OPENAPI_SECURITY_NAME,
	permissions::{has, perm}
};

const PREFIXES: &[&str] = &["/v1/admin/support/", "/v1/agent/support/", "/v1/admin/issues"];

const SUPPORT_PREFIX: &str = "/v1/admin/support/";

const ISSUES_PREFIX: &str = "/v1/admin/issues";

const IMPACT_OP: &str = "getImpact";

const POST_READS: &[&str] = &[
	"adminPreviewBonuses",
	IMPACT_OP,
	"resolvePlayers",
	"testSupportRule"
];

const EXCLUDED: &[&str] = &[
	"supportAgentEvents",
	"supportStaffEvents",
	"startGithubLink",
	"finishGithubLink"
];

const CONFIRM: &[(&str, &str)] = &[
	("delete_issue_view", "Delete the view?"),
	("update_issue_settings", "Change the scoring? Every issue is rescored."),
	(
		"unlink_my_github",
		"Unlink your GitHub account? You'll stop seeing private repos outside your own projects."
	),
	(
		"send_to_linked_tickets",
		"Send this to every open linked ticket?"
	),
	("clear_issue_workaround", "Remove the workaround?"),
	(
		"send_issue_workaround",
		"Send the workaround to every open linked ticket?"
	)
];

const READ_ONLY: &[&str] = &["preview_send_to_linked_tickets"];

pub(super) const CONFIRM_FIELD: &str = "confirm";

const CHAT_GATE: u64 = perm::USE_SPECIAL_CHAT | perm::ACT_AS_DELEGATE;

const COMPONENTS: &str = "#/components/schemas/";

pub(super) const BODY: &str = "body";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
	All(u64),
	Any(u64),
	Agent,
	Signed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
	Player,
	Token,
	Agent
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Location {
	Path,
	Query
}

#[derive(Debug, Clone)]
pub(super) struct Param {
	pub(super) name: String,
	pub(super) location: Location,
	pub(super) required: bool
}

#[derive(Debug, Clone)]
pub(super) struct Entry {
	pub(super) tool: Tool,
	pub(super) method: Method,
	pub(super) path: String,
	pub(super) params: Vec<Param>,
	pub(super) body: bool,
	pub(super) gate: Gate,
	pub(super) keys: bool,
	pub(super) player_only: bool,
	pub(super) confirm: Option<&'static str>,
	pub(super) spec: Option<&'static ToolSpec>
}

impl Entry {
	pub(super) fn visible(&self, kind: Kind, bits: u64) -> bool {
		match (kind, self.gate) {
			(Kind::Agent, Gate::Agent) => bits & perm::SUPPORT_AGENT != 0,
			(Kind::Agent, _) | (_, Gate::Agent) => false,
			(Kind::Token, _) if !self.keys || self.player_only => false,
			(_, Gate::Signed) => bits != 0,
			(_, Gate::All(required)) => has(bits, required),
			(_, Gate::Any(any)) => has(bits, perm::ADMINISTRATOR) || bits & any != 0
		}
	}

	pub(super) fn reachable(&self, kind: Kind) -> bool {
		match (kind, self.gate) {
			(Kind::Agent, Gate::Agent) => true,
			(Kind::Agent, _) | (_, Gate::Agent) => false,
			(Kind::Token, _) => self.keys && !self.player_only,
			_ => true
		}
	}

	pub(super) fn allowed_by(&self, limits: Option<&ClientLimits>) -> bool {
		limits.is_none_or(|limits| limits.allows(self.read_only(), self.area()))
	}

	pub(super) fn read_only(&self) -> bool {
		self.tool
			.annotations
			.as_ref()
			.and_then(|annotations| annotations.read_only_hint)
			.unwrap_or(false)
	}

	pub(super) fn area(&self) -> Option<Area> {
		match self.spec {
			Some(spec) => tools::area(spec.op),
			None if self.path.starts_with(SUPPORT_PREFIX) => Some(Area::Support),
			None if self.path.starts_with(ISSUES_PREFIX) => Some(Area::Issues),
			None => None
		}
	}

	pub(super) fn reads(&self) -> bool { self.method == Method::GET }

	pub(super) fn logs_reads(&self) -> bool { self.reads() && prefixed(&self.path) }

	#[cfg(test)]
	pub(super) fn chat(&self) -> bool { self.spec.is_some_and(|spec| spec.chat.is_some()) }

	pub(super) fn name(&self) -> &str { &self.tool.name }
}

#[derive(Debug, Default)]
pub(super) struct Registry {
	entries: Vec<Entry>,
	by_name: HashMap<String, usize>
}

impl Registry {
	pub(super) fn from_docs(docs: &[&OpenApi]) -> Self {
		let documents: Vec<Value> = docs
			.iter()
			.filter_map(|openapi| match serde_json::to_value(openapi) {
				Ok(document) => Some(document),
				Err(error) => {
					tracing::error!(%error, "couldn't read an OpenAPI document for MCP");
					None
				}
			})
			.collect();
		let (registry, found) = Self::collect(&documents, tools::find);
		for spec in tools::all() {
			if !found.contains(spec.op) {
				tracing::warn!(operation = spec.op, "an MCP tool has no route in OpenAPI");
			}
		}
		registry
	}

	fn collect(
		documents: &[Value],
		find: fn(&str) -> Option<&'static ToolSpec>
	) -> (Self, HashSet<&'static str>) {
		let mut registry = Self::default();
		let mut found = HashSet::new();
		let empty = Map::new();
		for document in documents {
			let components = document
				.pointer("/components/schemas")
				.and_then(Value::as_object)
				.unwrap_or(&empty);
			let Some(paths) = document.get("paths").and_then(Value::as_object) else {
				continue;
			};
			for (path, item) in paths {
				for (verb, method) in methods() {
					let Some(operation) = item.get(verb) else {
						continue;
					};
					let spec = operation
						.get("operationId")
						.and_then(Value::as_str)
						.and_then(find);
					if let Some(spec) = spec {
						found.insert(spec.op);
					} else if !prefixed(path) {
						continue;
					}
					if let Some(entry) = entry(path, method, operation, components, spec) {
						registry.push(entry);
					}
				}
			}
		}
		(registry, found)
	}

	fn push(&mut self, entry: Entry) {
		let name = entry.name().to_owned();
		if self.by_name.contains_key(&name) {
			tracing::warn!(tool = %name, "two routes share one MCP tool name");
			return;
		}
		self.by_name.insert(name, self.entries.len());
		self.entries.push(entry);
	}

	pub(super) fn get(&self, name: &str) -> Option<&Entry> {
		self.by_name
			.get(name)
			.and_then(|&index| self.entries.get(index))
	}

	pub(super) fn entries(&self) -> impl Iterator<Item = &Entry> { self.entries.iter() }

	pub(super) fn target_allowed(
		&self,
		entry: &Entry,
		arguments: Option<&JsonObject>,
		limits: Option<&ClientLimits>
	) -> bool {
		let Some(limits) = limits else {
			return true;
		};
		if entry.spec.is_none_or(|spec| spec.op != IMPACT_OP) {
			return true;
		}
		let Some(target) = arguments
			.and_then(|arguments| arguments.get(BODY))
			.and_then(|body| body.get("operation_id"))
			.and_then(Value::as_str)
		else {
			return true;
		};
		let area = self
			.get(target)
			.or_else(|| {
				self.entries
					.iter()
					.find(|candidate| candidate.spec.is_some_and(|spec| spec.op == target))
			})
			.map_or_else(|| tools::area(target), Entry::area);
		limits.allows(true, area)
	}
}

fn prefixed(path: &str) -> bool { PREFIXES.iter().any(|prefix| path.starts_with(prefix)) }

fn methods() -> [(&'static str, Method); 5] {
	[
		("get", Method::GET),
		("post", Method::POST),
		("put", Method::PUT),
		("patch", Method::PATCH),
		("delete", Method::DELETE)
	]
}

fn bits_of(value: Option<&Value>) -> Option<u64> {
	match value? {
		Value::String(text) => text.parse().ok(),
		Value::Number(number) => number.as_u64(),
		_ => None
	}
}

fn gate_of(operation: &Value) -> Option<Gate> {
	if operation.get("x-required-scope").is_some() {
		return Some(Gate::Agent);
	}
	if let Some(bits) = bits_of(operation.get("x-required-permission")) {
		return Some(Gate::All(bits));
	}
	bits_of(operation.get("x-required-any-permission")).map(Gate::Any)
}

fn takes_keys(operation: &Value) -> bool {
	operation
		.get("security")
		.and_then(Value::as_array)
		.is_some_and(|requirements| {
			requirements
				.iter()
				.any(|requirement| requirement.get(OPENAPI_SECURITY_NAME).is_some())
		})
}

fn entry(
	path: &str,
	method: Method,
	operation: &Value,
	components: &Map<String, Value>,
	spec: Option<&'static ToolSpec>
) -> Option<Entry> {
	let id = operation.get("operationId")?.as_str()?;
	if EXCLUDED.contains(&id) {
		return None;
	}
	let gate = match spec {
		Some(spec) if spec.chat.is_some() => Gate::Any(CHAT_GATE),
		Some(_) => gate_of(operation).unwrap_or(Gate::Signed),
		None => gate_of(operation)?
	};

	let mut properties = Map::new();
	let mut required = Vec::new();
	let mut params = Vec::new();
	for parameter in operation
		.get("parameters")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
	{
		let Some(name) = parameter.get("name").and_then(Value::as_str) else {
			continue;
		};
		let location = match parameter.get("in").and_then(Value::as_str) {
			Some("path") => Location::Path,
			Some("query") => Location::Query,
			_ => continue
		};
		let needed = location == Location::Path
			|| parameter
				.get("required")
				.and_then(Value::as_bool)
				.unwrap_or(false);
		let mut schema = parameter
			.get("schema")
			.cloned()
			.unwrap_or_else(|| json!({}));
		if let (Some(description), Some(fields)) =
			(parameter.get("description"), schema.as_object_mut())
		{
			fields.insert("description".to_owned(), description.clone());
		}
		properties.insert(name.to_owned(), schema);
		if needed {
			required.push(json!(name));
		}
		params.push(Param {
			name: name.to_owned(),
			location,
			required: needed
		});
	}
	for name in placeholders(path) {
		if params.iter().any(|param| param.name == name) {
			continue;
		}
		properties.insert(name.to_owned(), json!({"type": "string"}));
		required.push(json!(name));
		params.push(Param {
			name: name.to_owned(),
			location: Location::Path,
			required: true
		});
	}

	let body = operation
		.pointer("/requestBody/content/application~1json/schema")
		.cloned()
		.or_else(|| {
			let upload = spec?.upload.as_ref()?;
			let mut schema = operation
				.pointer("/requestBody/content/multipart~1form-data/schema")?
				.clone();
			if let Some(found) = schema
				.get("$ref")
				.and_then(Value::as_str)
				.and_then(|reference| reference.strip_prefix(COMPONENTS))
				.and_then(|name| components.get(name))
			{
				schema = found.clone();
			}
			upload::rewrite_schema(&mut schema, upload);
			Some(schema)
		});
	let has_body = body.is_some();
	if let Some(schema) = body {
		properties.insert(BODY.to_owned(), schema);
		if operation
			.pointer("/requestBody/required")
			.and_then(Value::as_bool)
			.unwrap_or(true)
		{
			required.push(json!(BODY));
		}
	}

	if let Some(schema) = spec
		.and_then(|spec| spec.chat.as_ref())
		.and_then(act_as::schema)
	{
		properties.insert(act_as::FIELD.to_owned(), schema);
	}

	let name = tool_name(id);
	let condition = spec.and_then(|spec| spec.confirm.as_ref());
	let confirm = CONFIRM
		.iter()
		.find(|(tool, _)| *tool == name)
		.map(|(_, prompt)| *prompt)
		.or_else(|| condition.map(|confirm| confirm.prompt));
	if let Some(prompt) = confirm {
		properties.insert(
			CONFIRM_FIELD.to_owned(),
			json!({
				"type": "boolean",
				"description": "Not needed. The user confirms this themselves."
			})
		);
		properties.insert(
			CODE_FIELD.to_owned(),
			json!({
				"type": "string",
				"description": format!("Leave this out at first. If the server can't ask the user itself, it answers confirm_required with a question like \"{prompt}\" and a confirm_code. Ask the user that question. Only if they agree, call again with the same input and that code.")
			})
		);
	}

	let mut properties = Value::Object(properties);
	let mut defs = Map::new();
	inline_refs(&mut properties, components, &mut defs);

	let mut schema = JsonObject::new();
	schema.insert("type".to_owned(), json!("object"));
	schema.insert("properties".to_owned(), properties);
	if !required.is_empty() {
		schema.insert("required".to_owned(), Value::Array(required));
	}
	if !defs.is_empty() {
		schema.insert("$defs".to_owned(), Value::Object(defs));
	}

	let summary = operation.get("summary").and_then(Value::as_str);
	let description = [
		summary,
		operation.get("description").and_then(Value::as_str)
	]
	.into_iter()
	.flatten()
	.collect::<Vec<_>>()
	.join("\n\n");
	let annotations = match method {
		Method::GET => ToolAnnotations::new().read_only(true),
		_ if POST_READS.contains(&id) => ToolAnnotations::new().read_only(true),
		_ if READ_ONLY.contains(&name.as_str()) => ToolAnnotations::new().read_only(true),
		_ if confirm.is_some() => ToolAnnotations::new().read_only(false).destructive(true),
		Method::DELETE => ToolAnnotations::new().read_only(false).destructive(true),
		_ => ToolAnnotations::new().read_only(false).destructive(false)
	};
	let mut tool = Tool::new(name, description, Arc::new(schema)).annotate(annotations);
	if let Some(summary) = summary {
		tool = tool.with_title(summary);
	}

	Some(Entry {
		tool,
		method,
		path: path.to_owned(),
		params,
		body: has_body,
		gate,
		keys: takes_keys(operation),
		player_only: gate == Gate::Signed
			|| spec.is_some_and(|spec| spec.chat.is_some())
			|| operation.get("x-player-only").is_some(),
		confirm,
		spec
	})
}

fn placeholders(path: &str) -> impl Iterator<Item = &str> {
	path.split('{')
		.skip(1)
		.filter_map(|rest| rest.split_once('}'))
		.map(|(name, _)| name)
		.filter(|name| !name.is_empty() && !name.starts_with('*'))
}

fn inline_refs(
	value: &mut Value,
	components: &Map<String, Value>,
	defs: &mut Map<String, Value>
) {
	match value {
		Value::Object(map) => {
			if let Some(Value::String(reference)) = map.get_mut("$ref")
				&& let Some(name) = reference.strip_prefix(COMPONENTS).map(str::to_owned)
			{
				*reference = format!("#/$defs/{name}");
				if !defs.contains_key(&name)
					&& let Some(schema) = components.get(&name)
				{
					defs.insert(name.clone(), Value::Null);
					let mut schema = schema.clone();
					inline_refs(&mut schema, components, defs);
					defs.insert(name, schema);
				}
			}
			for field in map.values_mut() {
				inline_refs(field, components, defs);
			}
		}
		Value::Array(items) =>
			for item in items {
				inline_refs(item, components, defs);
			},
		_ => {}
	}
}

pub(super) fn tool_name(operation_id: &str) -> String {
	let id = operation_id.replace("GitHub", "Github");
	let characters: Vec<char> = id.chars().collect();
	let mut name = String::with_capacity(id.len() + 8);
	for (index, &character) in characters.iter().enumerate() {
		if !character.is_ascii_uppercase() {
			name.push(character);
			continue;
		}
		let previous = index
			.checked_sub(1)
			.and_then(|before| characters.get(before));
		let next = characters.get(index + 1);
		let boundary = match previous {
			Some(before) if before.is_ascii_lowercase() || before.is_ascii_digit() =>
				true,
			Some(before) if before.is_ascii_uppercase() =>
				next.is_some_and(char::is_ascii_lowercase),
			_ => false
		};
		if boundary {
			name.push('_');
		}
		name.push(character.to_ascii_lowercase());
	}
	name
}

#[cfg(test)]
mod tests {
	use std::{collections::HashSet, sync::Arc};

	use axum::http::Method;
	use rmcp::model::{JsonObject, Tool};
	use serde_json::{Map, Value, json};

	use super::{
		super::tools::{self, ChatAs, Confirm, ToolSpec},
		CHAT_GATE,
		Entry,
		Gate,
		Kind,
		Location,
		Registry,
		entry,
		tool_name
	};
	use crate::api::permissions::perm;

	static PROFILE: ToolSpec = ToolSpec {
		op: "getPlayerProfile",
		confirm: None,
		untrusted: &[],
		upload: None,
		chat: None
	};

	static GRANT: ToolSpec = ToolSpec {
		op: "grantThing",
		confirm: None,
		untrusted: &[],
		upload: None,
		chat: None
	};

	static SEND: ToolSpec = ToolSpec {
		op: "sendChatMessage",
		confirm: None,
		untrusted: &[],
		upload: None,
		chat: Some(ChatAs {
			delegator: true,
			target: false
		})
	};

	static DELETE: ToolSpec = ToolSpec {
		op: "deleteThing",
		confirm: Some(Confirm {
			prompt: "Delete it?",
			when: None
		}),
		untrusted: &[],
		upload: None,
		chat: None
	};

	static UPDATE: ToolSpec = ToolSpec {
		op: "updateThing",
		confirm: Some(Confirm {
			prompt: "Turn it off?",
			when: Some(disabling)
		}),
		untrusted: &[],
		upload: None,
		chat: None
	};

	fn disabling(arguments: &JsonObject) -> bool {
		arguments.get("body").and_then(|body| body.get("enabled")) == Some(&json!(false))
	}

	fn find(op: &str) -> Option<&'static ToolSpec> {
		[&PROFILE, &GRANT, &SEND, &DELETE, &UPDATE, &MISSING]
			.into_iter()
			.find(|spec| spec.op == op)
	}

	static MISSING: ToolSpec = ToolSpec {
		op: "notInOpenApi",
		confirm: None,
		untrusted: &[],
		upload: None,
		chat: None
	};

	fn gated(gate: Gate, keys: bool, player_only: bool) -> Entry {
		Entry {
			tool: Tool::new("tool", "", Arc::new(JsonObject::new())),
			method: Method::GET,
			path: "/v1/admin/support/tickets".to_owned(),
			params: Vec::new(),
			body: false,
			gate,
			keys,
			player_only,
			confirm: None,
			spec: None
		}
	}

	fn schema_of(entry: &Entry) -> Value {
		serde_json::to_value(entry.tool.input_schema.as_ref()).expect("schemas serialize")
	}

	#[test]
	fn names_follow_the_operation_id() {
		assert_eq!(
			tool_name("listSupportStaffTickets"),
			"list_support_staff_tickets"
		);
		assert_eq!(tool_name("supportKbCoverage"), "support_kb_coverage");
		assert_eq!(
			tool_name("fileSupportGitHubIssue"),
			"file_support_github_issue"
		);
		assert_eq!(tool_name("getHTTPStatus"), "get_http_status");
		assert_eq!(tool_name("supportAgentReply"), "support_agent_reply");
		assert_eq!(tool_name("getIssueByRef"), "get_issue_by_ref");
		assert_eq!(tool_name("unlinkMyGithub"), "unlink_my_github");
		assert_eq!(tool_name("listIssueSettingsHistory"), "list_issue_settings_history");
	}

	#[test]
	fn agent_tokens_only_see_the_agent_set() {
		let agent = gated(Gate::Agent, true, false);
		let staff = gated(Gate::Any(perm::VIEW_SUPPORT), true, false);

		assert!(agent.visible(Kind::Agent, perm::SUPPORT_AGENT));
		assert!(!agent.visible(Kind::Agent, perm::VIEW_SUPPORT));
		assert!(!staff.visible(Kind::Agent, perm::SUPPORT_AGENT | perm::VIEW_SUPPORT));
		assert!(!agent.visible(Kind::Player, perm::ADMINISTRATOR));
		assert!(!agent.visible(Kind::Token, perm::SUPPORT_AGENT));
	}

	#[test]
	fn staff_see_what_their_bits_allow() {
		let read = gated(
			Gate::Any(perm::VIEW_SUPPORT | perm::SUPPORT_DEV),
			false,
			false
		);
		let write = gated(Gate::All(perm::MANAGE_SUPPORT), true, false);
		let player = gated(Gate::All(perm::MANAGE_SUPPORT), true, true);

		assert!(read.visible(Kind::Player, perm::SUPPORT_DEV));
		assert!(read.visible(Kind::Player, perm::ADMINISTRATOR));
		assert!(!read.visible(Kind::Player, perm::MANAGE_SUPPORT_RULES));
		assert!(!read.visible(Kind::Token, perm::VIEW_SUPPORT));
		assert!(write.visible(Kind::Token, perm::MANAGE_SUPPORT));
		assert!(!write.visible(Kind::Player, perm::VIEW_SUPPORT));
		assert!(!player.visible(Kind::Token, perm::MANAGE_SUPPORT));
		assert!(player.visible(Kind::Player, perm::MANAGE_SUPPORT));
	}

	#[test]
	fn operations_become_tools_with_inlined_schemas() {
		let components = Map::from_iter([
			(
				"Reply".to_owned(),
				json!({"type": "object", "properties": {"turn": {"$ref": "#/components/schemas/Turn"}}})
			),
			(
				"Turn".to_owned(),
				json!({"type": "string", "format": "uuid"})
			)
		]);
		let operation = json!({
			"operationId": "supportAgentReply",
			"summary": "Reply to the player",
			"x-required-scope": "support_agent",
			"security": [{"API Token": []}],
			"parameters": [
				{"in": "path", "name": "id", "required": true, "schema": {"type": "string"}},
				{"in": "query", "name": "q", "schema": {"type": "string"}},
				{"in": "header", "name": "x-agent-run", "schema": {"type": "string"}}
			],
			"requestBody": {
				"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Reply"}}},
				"required": true
			}
		});
		let built = entry(
			"/v1/agent/support/tickets/{id}/reply",
			Method::POST,
			&operation,
			&components,
			None
		)
		.expect("a gated operation becomes a tool");

		assert_eq!(built.name(), "support_agent_reply");
		assert_eq!(built.gate, Gate::Agent);
		assert!(built.keys);
		assert!(built.body);
		assert_eq!(built.params.len(), 2);
		let schema = serde_json::to_value(built.tool.input_schema.as_ref())
			.expect("schemas serialize");
		assert_eq!(schema["required"], json!(["id", "body"]));
		assert_eq!(schema["properties"]["body"]["$ref"], json!("#/$defs/Reply"));
		assert_eq!(
			schema["$defs"]["Reply"]["properties"]["turn"]["$ref"],
			json!("#/$defs/Turn")
		);
		assert_eq!(schema["$defs"]["Turn"]["format"], json!("uuid"));

		let ungated = json!({"operationId": "supportArticles"});
		assert!(
			entry(
				"/v1/agent/support/articles",
				Method::GET,
				&ungated,
				&components,
				None
			)
			.is_none()
		);
	}

	#[test]
	fn both_documents_feed_the_registry() {
		let v0 = json!({
			"paths": {
				"/players/{uuid}/profile": {"get": {
					"operationId": "getPlayerProfile",
					"responses": {"200": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Thing"}}}}}
				}},
				"/things/{id}": {
					"post": {
						"operationId": "grantThing",
						"x-required-permission": perm::MANAGE_PLAYERS.to_string(),
						"security": [{"API Token": []}],
						"requestBody": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Thing"}}}}
					},
					"delete": {
						"operationId": "listedNowhere",
						"x-required-permission": perm::MANAGE_PLAYERS.to_string()
					}
				}
			},
			"components": {"schemas": {"Thing": {"type": "object", "title": "v0"}}}
		});
		let v1 = json!({
			"paths": {
				"/v1/admin/support/tickets": {"get": {
					"operationId": "listSupportStaffTickets",
					"x-required-any-permission": perm::VIEW_SUPPORT.to_string()
				}},
				"/v1/chat/groups/{group}/messages": {"post": {
					"operationId": "sendChatMessage",
					"requestBody": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Thing"}}}}
				}}
			},
			"components": {"schemas": {"Thing": {"type": "object", "title": "v1"}}}
		});
		let (registry, found) = Registry::collect(&[v0, v1], find);

		assert_eq!(
			found,
			HashSet::from(["getPlayerProfile", "grantThing", "sendChatMessage"])
		);
		assert!(registry.get("listed_nowhere").is_none());
		assert!(registry.get("list_support_staff_tickets").is_some());

		let profile = registry.get("get_player_profile").expect("an allowlisted v0 read");
		assert_eq!(profile.gate, Gate::Signed);
		assert!(profile.player_only);
		assert_eq!(profile.path, "/players/{uuid}/profile");
		assert_eq!(profile.params.len(), 1);
		assert_eq!(profile.params[0].name, "uuid");
		assert_eq!(profile.params[0].location, Location::Path);
		assert!(profile.params[0].required);
		let schema = schema_of(profile);
		assert_eq!(schema["properties"]["uuid"], json!({"type": "string"}));
		assert_eq!(schema["required"], json!(["uuid"]));
		assert!(profile.visible(Kind::Player, perm::VIEW_PLAYERS));
		assert!(!profile.visible(Kind::Player, 0));
		assert!(!profile.visible(Kind::Token, perm::VIEW_PLAYERS));
		assert!(!profile.visible(Kind::Agent, perm::SUPPORT_AGENT));
		assert!(!profile.logs_reads());

		let grant = registry.get("grant_thing").expect("an allowlisted v0 write");
		assert_eq!(grant.gate, Gate::All(perm::MANAGE_PLAYERS));
		assert!(grant.keys);
		assert!(!grant.player_only);
		assert_eq!(schema_of(grant)["$defs"]["Thing"]["title"], json!("v0"));
		assert_eq!(schema_of(grant)["required"], json!(["id", "body"]));

		let send = registry.get("send_chat_message").expect("an allowlisted chat tool");
		assert_eq!(send.gate, Gate::Any(CHAT_GATE));
		assert!(send.chat());
		assert!(send.player_only);
		assert_eq!(schema_of(send)["$defs"]["Thing"]["title"], json!("v1"));
		assert!(send.visible(Kind::Player, perm::USE_SPECIAL_CHAT));
		assert!(send.visible(Kind::Player, perm::ACT_AS_DELEGATE));
		assert!(send.visible(Kind::Player, perm::ADMINISTRATOR));
		assert!(!send.visible(Kind::Player, perm::MANAGE_STORE));
		assert!(!send.visible(Kind::Token, perm::USE_SPECIAL_CHAT));
	}

	#[test]
	fn admin_confirm_tools_ask_for_it() {
		let operation = json!({
			"operationId": "deleteThing",
			"x-required-permission": perm::MANAGE_COSMETICS.to_string(),
			"parameters": [{"in": "path", "name": "id", "required": true, "schema": {"type": "string"}}]
		});
		let built = entry(
			"/things/{id}",
			Method::DELETE,
			&operation,
			&Map::new(),
			Some(&DELETE)
		)
		.expect("a tool");
		let schema = schema_of(&built);

		assert_eq!(built.confirm, Some("Delete it?"));
		assert_eq!(schema["required"], json!(["id"]));
		assert_eq!(
			schema["properties"]["confirm_code"]["type"],
			json!("string")
		);
		assert_eq!(built.params.len(), 1);

		let operation = json!({
			"operationId": "updateThing",
			"x-required-permission": perm::MANAGE_COSMETICS.to_string(),
			"requestBody": {"content": {"application/json": {"schema": {"type": "object"}}}}
		});
		let built = entry(
			"/things/{id}",
			Method::PATCH,
			&operation,
			&Map::new(),
			Some(&UPDATE)
		)
		.expect("a tool");
		let schema = schema_of(&built);

		assert_eq!(built.confirm, Some("Turn it off?"));
		assert_eq!(schema["required"], json!(["id", "body"]));
		assert_eq!(schema["properties"]["confirm"]["type"], json!("boolean"));
		assert_eq!(
			built
				.tool
				.annotations
				.as_ref()
				.and_then(|annotations| annotations.destructive_hint),
			Some(true)
		);
	}

	#[test]
	fn tool_operation_ids_are_unique() {
		let mut ops = HashSet::new();
		let mut names = HashSet::new();
		for spec in tools::all() {
			assert!(ops.insert(spec.op), "{} is listed twice", spec.op);
			assert!(
				names.insert(tool_name(spec.op)),
				"{} shares a tool name",
				spec.op
			);
		}
	}

	#[test]
	fn confirm_tools_ask_for_it_in_their_schema() {
		let operation = json!({
			"operationId": "deleteIssueView",
			"x-required-any-permission": perm::VIEW_ISSUES.to_string(),
			"parameters": [{"in": "path", "name": "slug", "required": true, "schema": {"type": "string"}}]
		});
		let built = entry(
			"/v1/admin/issues/views/{slug}",
			Method::DELETE,
			&operation,
			&Map::new(),
			None
		)
		.expect("a gated operation becomes a tool");
		let schema = serde_json::to_value(built.tool.input_schema.as_ref())
			.expect("schemas serialize");

		assert_eq!(built.confirm, Some("Delete the view?"));
		assert_eq!(schema["required"], json!(["slug"]));
		assert_eq!(
			schema["properties"]["confirm_code"]["type"],
			json!("string")
		);

		let read = json!({"operationId": "listIssues", "x-required-any-permission": "1"});
		let listed = entry("/v1/admin/issues", Method::GET, &read, &Map::new(), None)
			.expect("a tool");
		assert_eq!(listed.confirm, None);
		assert_eq!(listed.name(), "list_issues");
		let start = json!({"operationId": "startGithubLink", "x-required-any-permission": "1"});
		assert!(
			entry(
				"/v1/admin/issues/me/github/link",
				Method::POST,
				&start,
				&Map::new(),
				None
			)
			.is_none()
		);
	}
}
