use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportChannel,
		SupportRequestKind,
		SupportResolution,
		SupportTicketStatus
	},
	support_contacts,
	support_macros,
	support_messages,
	support_requests,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	Set,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};
use uuid::Uuid;

use crate::{
	api::support::{
		SupportError,
		SupportResult,
		contacts,
		copy,
		discord,
		events,
		messages,
		requests::{self, Requester},
		rules,
		tickets
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) const STALE_DAYS: i64 = 90;
pub(in crate::api) const PLAYER_TAG: &str = "{{player}}";
const MAX_TAGS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum Os {
	Windows,
	Macos,
	Linux
}

impl Os {
	pub(in crate::api) const ALL: [Self; 3] = [Self::Windows, Self::Macos, Self::Linux];

	fn from_key(key: &str) -> Option<Self> {
		match key {
			"windows" => Some(Self::Windows),
			"macos" => Some(Self::Macos),
			"linux" => Some(Self::Linux),
			_ => None
		}
	}

	pub(in crate::api) fn label(self) -> &'static str {
		match self {
			Self::Windows => copy::OS_WINDOWS,
			Self::Macos => copy::OS_MACOS,
			Self::Linux => copy::OS_LINUX
		}
	}

	pub(in crate::api) fn detect(value: &str) -> Option<Self> {
		let value = value.to_ascii_lowercase();
		if ["mac", "darwin", "osx", "os x"]
			.iter()
			.any(|name| value.contains(name))
		{
			Some(Self::Macos)
		} else if value.contains("win") {
			Some(Self::Windows)
		} else if value.contains("linux") {
			Some(Self::Linux)
		} else {
			None
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum Launcher {
	OneClient,
	Vanilla
}

impl Launcher {
	fn from_key(key: &str) -> Option<Self> {
		match key {
			"oneclient" => Some(Self::OneClient),
			"vanilla" => Some(Self::Vanilla),
			_ => None
		}
	}

	pub(in crate::api) fn label(self) -> &'static str {
		match self {
			Self::OneClient => copy::LAUNCHER_ONECLIENT,
			Self::Vanilla => copy::LAUNCHER_VANILLA
		}
	}
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::api) struct Setup {
	pub(in crate::api) os: Option<Os>,
	pub(in crate::api) oneclient: bool
}

pub(in crate::api) struct Placeholders<'a> {
	pub(in crate::api) player: &'a str,
	pub(in crate::api) ticket: Option<i64>,
	pub(in crate::api) setup: Setup
}

enum Piece<'a> {
	Text(&'a str),
	Tag(&'a str)
}

fn pieces(body: &str) -> Vec<Piece<'_>> {
	let mut out = Vec::new();
	let mut rest = body;
	while let Some(start) = rest.find("{{") {
		let after = &rest[start + 2..];
		let Some(end) = after.find("}}") else {
			break;
		};
		if start > 0 {
			out.push(Piece::Text(&rest[..start]));
		}
		out.push(Piece::Tag(after[..end].trim()));
		rest = &after[end + 2..];
	}
	if !rest.is_empty() {
		out.push(Piece::Text(rest));
	}
	out
}

enum Node<'a> {
	Text(&'a str),
	Player,
	Ticket,
	Unknown(&'a str),
	Block(Block<'a>)
}

#[derive(Default)]
struct Block<'a> {
	intro: Vec<Node<'a>>,
	sections: Vec<Section<'a>>
}

struct Section<'a> {
	os: Option<Os>,
	launcher: Option<Launcher>,
	nodes: Vec<Node<'a>>
}

fn variant(tag: &str) -> Option<(Option<Os>, Option<Launcher>)> {
	let mut os = None;
	let mut launcher = None;
	let mut words = 0;
	for word in tag.split_whitespace() {
		words += 1;
		if let Some(found) = Os::from_key(word) {
			if os.replace(found).is_some() {
				return None;
			}
		} else {
			let found = Launcher::from_key(word)?;
			if launcher.replace(found).is_some() {
				return None;
			}
		}
	}
	(words > 0).then_some((os, launcher))
}

fn parse(body: &str) -> Result<Vec<Node<'_>>, String> {
	let mut top = Vec::new();
	let mut block: Option<Block<'_>> = None;
	for piece in pieces(body) {
		let node = match piece {
			Piece::Text(text) => Node::Text(text),
			Piece::Tag("os") => {
				if block.is_some() {
					return Err(
						"An {{os}} block can't hold another {{os}} block".to_owned()
					);
				}
				block = Some(Block::default());
				continue;
			}
			Piece::Tag("/os") => {
				let Some(done) = block.take() else {
					return Err("{{/os}} has no {{os}} to close".to_owned());
				};
				if done.sections.is_empty() {
					return Err("An {{os}} block needs at least one variant, such as \
					            {{windows}}"
						.to_owned());
				}
				top.push(Node::Block(done));
				continue;
			}
			Piece::Tag("player") => Node::Player,
			Piece::Tag("ticket") => Node::Ticket,
			Piece::Tag(tag) => match variant(tag) {
				Some((os, launcher)) => {
					let Some(open) = block.as_mut() else {
						return Err(format!(
							"{{{{{tag}}}}} only works inside an {{{{os}}}} block"
						));
					};
					open.sections.push(Section {
						os,
						launcher,
						nodes: Vec::new()
					});
					continue;
				}
				None => Node::Unknown(tag)
			}
		};
		match block.as_mut() {
			Some(open) => match open.sections.last_mut() {
				Some(section) => section.nodes.push(node),
				None => open.intro.push(node)
			},
			None => top.push(node)
		}
	}
	if block.is_some() {
		return Err("An {{os}} block is missing its {{/os}}".to_owned());
	}
	Ok(top)
}

fn unknown_in<'a>(nodes: &'a [Node<'a>]) -> Option<&'a str> {
	nodes.iter().find_map(|node| match node {
		Node::Unknown(tag) => Some(*tag),
		Node::Block(block) => unknown_in(&block.intro).or_else(|| {
			block
				.sections
				.iter()
				.find_map(|section| unknown_in(&section.nodes))
		}),
		_ => None
	})
}

pub(in crate::api) fn check_template(body: &str) -> Result<(), String> {
	let nodes = parse(body)?;
	match unknown_in(&nodes) {
		Some(tag) => Err(format!("Unknown placeholder {{{{{tag}}}}}")),
		None => Ok(())
	}
}

pub(in crate::api) fn render(body: &str, values: &Placeholders<'_>) -> String {
	match parse(body) {
		Ok(nodes) => render_nodes(&nodes, values),
		Err(_) => body.to_owned()
	}
}

fn render_nodes(nodes: &[Node<'_>], values: &Placeholders<'_>) -> String {
	let mut out = String::new();
	for node in nodes {
		match node {
			Node::Text(text) => out.push_str(text),
			Node::Player => out.push_str(values.player),
			Node::Ticket =>
				if let Some(number) = values.ticket {
					out.push_str(&format!("#{number}"));
				},
			Node::Unknown(tag) => out.push_str(&format!("{{{{{tag}}}}}")),
			Node::Block(block) => out.push_str(&render_block(block, values))
		}
	}
	out
}

fn trim_lines(text: &str) -> &str { text.trim_matches(|c| c == '\n' || c == '\r') }

fn render_block(block: &Block<'_>, values: &Placeholders<'_>) -> String {
	let setup = values.setup;
	let systems: Vec<Os> = match setup.os {
		Some(os) => vec![os],
		None => Os::ALL.to_vec()
	};
	let launchers = if setup.oneclient {
		vec![Launcher::OneClient]
	} else {
		vec![Launcher::OneClient, Launcher::Vanilla]
	};
	let mut parts = Vec::new();
	let mut labelled = false;
	let intro = render_nodes(&block.intro, values);
	let intro = trim_lines(&intro);
	if !intro.is_empty() {
		parts.push(intro.to_owned());
	}
	for section in &block.sections {
		if section.os.is_some_and(|os| !systems.contains(&os))
			|| section
				.launcher
				.is_some_and(|launcher| !launchers.contains(&launcher))
		{
			continue;
		}
		let text = render_nodes(&section.nodes, values);
		let text = trim_lines(&text);
		let os = section.os.filter(|_| setup.os.is_none()).map(Os::label);
		let launcher = section
			.launcher
			.filter(|_| !setup.oneclient)
			.map(Launcher::label);
		let label = match (os, launcher) {
			(Some(os), Some(launcher)) => Some(format!("{os} ({launcher})")),
			(Some(label), None) | (None, Some(label)) => Some(label.to_owned()),
			(None, None) => None
		};
		match label {
			Some(label) => {
				labelled = true;
				parts.push(format!("**{label}**\n{text}"));
			}
			None => parts.push(text.to_owned())
		}
	}
	parts.join(if labelled { "\n\n" } else { "\n" })
}

fn text_at(value: Option<&Value>, key: &str) -> Option<String> {
	let field = value?.get(key)?;
	match field {
		Value::String(text) => Some(text.clone()),
		Value::Object(object) => ["name", "family", "id"]
			.iter()
			.find_map(|key| object.get(*key).and_then(Value::as_str))
			.map(str::to_owned),
		_ => None
	}
}

pub(in crate::api) fn setup_of(
	source: SupportChannel,
	client_info: Option<&Value>,
	log_summary: Option<&Value>
) -> Setup {
	let os = text_at(log_summary, "os")
		.as_deref()
		.and_then(Os::detect)
		.or_else(|| text_at(client_info, "os").as_deref().and_then(Os::detect));
	let names_oneclient = |value: Option<String>| {
		value.is_some_and(|name| name.to_ascii_lowercase().contains("oneclient"))
	};
	let oneclient = match text_at(client_info, "launcher") {
		Some(launcher) => names_oneclient(Some(launcher)),
		None =>
			source == SupportChannel::Launcher
				|| text_at(client_info, "source").as_deref() == Some("launcher")
				|| names_oneclient(text_at(log_summary, "launcher")),
	};
	Setup { os, oneclient }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(in crate::api) struct MacroActions {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(in crate::api) status: Option<SupportTicketStatus>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(in crate::api) resolution: Option<SupportResolution>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(in crate::api) resolution_detail: Option<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) tags: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(in crate::api) requests: Vec<SupportRequestKind>
}

impl MacroActions {
	pub(in crate::api) fn read(value: &Value) -> Self {
		from_value(value.clone()).unwrap_or_default()
	}

	pub(in crate::api) fn check(&self) -> Result<(), String> {
		check_resolution(self.resolution, self.resolution_detail.as_deref())?;
		match (self.status, self.resolution.is_some()) {
			(
				None | Some(SupportTicketStatus::Pending | SupportTicketStatus::OnHold),
				false
			)
			| (None | Some(SupportTicketStatus::Resolved), true) => {}
			(Some(SupportTicketStatus::Resolved), false) => {
				return Err("A macro that resolves needs a resolution".to_owned());
			}
			(Some(SupportTicketStatus::Pending | SupportTicketStatus::OnHold), true) => {
				return Err("A resolution needs status resolved".to_owned());
			}
			(Some(_), _) => {
				return Err(
					"A macro can set status pending, on_hold or resolved".to_owned()
				);
			}
		}
		check_tags(&self.tags)
	}

	pub(in crate::api) fn changes(&self) -> Changes {
		Changes {
			status: self.status,
			resolution: self.resolution,
			resolution_detail: self.resolution_detail.clone(),
			tags: self.tags.clone(),
			requests: self.requests.clone(),
			..Changes::default()
		}
	}
}

pub(in crate::api) fn check_resolution(
	resolution: Option<SupportResolution>,
	detail: Option<&str>
) -> Result<(), String> {
	match resolution {
		Some(SupportResolution::BugFiled | SupportResolution::NoReply) => Err(
			"bug_filed and no_reply can't be set by a macro or rule; resolve from the \
			 ticket"
				.to_owned()
		),
		Some(SupportResolution::Duplicate | SupportResolution::KnownIssue) => Err(
			"duplicate and known_issue can't be set by a macro or rule; merge the \
			 ticket or close it through an incident"
				.to_owned()
		),
		Some(SupportResolution::ThirdPartyMod)
			if detail.is_none_or(|detail| detail.trim().is_empty()) =>
			Err("resolution_detail names the mod for third_party_mod".to_owned()),
		_ => Ok(())
	}
}

pub(in crate::api) fn check_tags(tags: &[String]) -> Result<(), String> {
	if tags.len() > MAX_TAGS
		|| tags
			.iter()
			.any(|tag| tag.trim().is_empty() || tag.chars().count() > 32)
	{
		return Err(format!(
			"At most {MAX_TAGS} tags of 1 to 32 characters each"
		));
	}
	Ok(())
}

#[derive(Debug, Clone, Default)]
pub(in crate::api) struct Changes {
	pub(in crate::api) priority: Option<i16>,
	pub(in crate::api) tags: Vec<String>,
	pub(in crate::api) project_ids: Vec<Uuid>,
	pub(in crate::api) requests: Vec<SupportRequestKind>,
	pub(in crate::api) status: Option<SupportTicketStatus>,
	pub(in crate::api) resolution: Option<SupportResolution>,
	pub(in crate::api) resolution_detail: Option<String>,
	pub(in crate::api) replace_resolution: bool
}

pub(in crate::api) struct Applied {
	pub(in crate::api) ticket: support_tickets::Model,
	pub(in crate::api) lines: Vec<support_messages::Model>,
	pub(in crate::api) requests: Vec<support_requests::Model>,
	pub(in crate::api) wake: Option<&'static str>
}

async fn routing(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	changes: &Changes,
	actor: Option<i32>,
	reason: &str
) -> Result<support_tickets::Model, DbErr> {
	let mut tags = ticket.tags.clone();
	for tag in changes.tags.iter().map(|tag| tag.trim()) {
		if !tag.is_empty()
			&& tags.len() < MAX_TAGS
			&& !tags.iter().any(|known| known == tag)
		{
			tags.push(tag.to_owned());
		}
	}
	let mut project_ids = ticket.project_ids.clone();
	for id in &changes.project_ids {
		if !project_ids.contains(id) {
			project_ids.push(*id);
		}
	}
	let priority = changes.priority.unwrap_or(ticket.priority);
	if tags == ticket.tags
		&& project_ids == ticket.project_ids
		&& priority == ticket.priority
	{
		return Ok(ticket);
	}
	if tags != ticket.tags {
		events::write(
			db,
			ticket.id,
			actor,
			"tag",
			json!({ "from": ticket.tags, "to": tags, "reason": reason })
		)
		.await?;
	}
	if project_ids != ticket.project_ids {
		events::write(
			db,
			ticket.id,
			actor,
			"project",
			json!({ "from": ticket.project_ids, "to": project_ids, "reason": reason })
		)
		.await?;
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.tags = Set(tags);
	active.project_ids = Set(project_ids);
	active.priority = Set(priority);
	active.updated_at = Set(Utc::now().fixed_offset());
	active.update(db).await
}

async fn move_to(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	to: SupportTicketStatus,
	actor: Option<i32>,
	reason: &str
) -> Result<support_tickets::Model, DbErr> {
	let from = ticket.status;
	if from == to {
		return Ok(ticket);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(to);
	active.updated_at = Set(Utc::now().fixed_offset());
	let moved = active.update(db).await?;
	events::write(
		db,
		moved.id,
		actor,
		"status",
		json!({ "from": from, "to": to, "reason": reason })
	)
	.await?;
	Ok(moved)
}

pub(in crate::api) async fn apply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model,
	ticket: support_tickets::Model,
	changes: &Changes,
	actor: Option<i32>,
	reason: &str
) -> SupportResult<Applied> {
	let mut lines = Vec::new();
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(Applied {
			ticket,
			lines,
			requests: Vec::new(),
			wake: None
		});
	}
	let mut ticket = routing(db, ticket, changes, actor, reason).await?;
	let requests = requests::add(
		db,
		&ticket,
		&changes.requests,
		Requester::from_actor(actor),
		reason
	)
	.await?;
	match (changes.resolution, changes.status) {
		(Some(resolution), _) if ticket.status != SupportTicketStatus::Resolved => {
			let detail = changes.resolution_detail.clone();
			let resolved = if actor.is_some() {
				Ok(
					tickets::resolve(db, ticket, resolution, detail, actor, reason)
						.await?
				)
			} else {
				tickets::auto_resolve(
					db, ticket, resolution, detail, actor, reason, false
				)
				.await?
			};
			ticket = match resolved {
				Ok(resolved) => resolved,
				Err(kept) =>
					return Ok(Applied {
						ticket: kept.ticket,
						lines,
						requests,
						wake: kept.wake
					}),
			};
			lines.push(
				messages::system_line(db, cipher, ticket.id, copy::MARKED_SOLVED).await?
			);
			discord::solved_line(db, cipher, contact, &ticket, copy::MARKED_SOLVED, true)
				.await?;
		}
		(Some(resolution), _)
			if changes.replace_resolution
				&& (ticket.resolution != Some(resolution)
					|| ticket.resolution_detail != changes.resolution_detail) =>
		{
			events::write(
				db,
				ticket.id,
				actor,
				"resolution",
				json!({ "from": ticket.resolution, "to": resolution, "reason": reason })
			)
			.await?;
			let mut active: support_tickets::ActiveModel = ticket.into();
			active.resolution = Set(Some(resolution));
			active.resolution_detail = Set(changes.resolution_detail.clone());
			active.updated_at = Set(Utc::now().fixed_offset());
			ticket = active.update(db).await?;
		}
		(
			None,
			Some(status @ (SupportTicketStatus::Pending | SupportTicketStatus::OnHold))
		) if ticket.status != SupportTicketStatus::Resolved => {
			ticket = move_to(db, ticket, status, actor, reason).await?;
		}
		_ => {}
	}
	Ok(Applied {
		ticket,
		lines,
		requests,
		wake: None
	})
}

pub(in crate::api) async fn count_use(
	db: &impl ConnectionTrait,
	macro_id: Uuid
) -> Result<(), DbErr> {
	SupportMacros::update_many()
		.col_expr(
			support_macros::Column::Uses,
			Expr::col(support_macros::Column::Uses).add(1)
		)
		.filter(support_macros::Column::Id.eq(macro_id))
		.exec(db)
		.await?;
	Ok(())
}

pub(in crate::api) async fn on_staff_send(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	macro_id: Option<Uuid>,
	actor: i32,
	with_actions: bool
) -> SupportResult<Applied> {
	let Some(found) = (match macro_id {
		Some(id) => SupportMacros::find_by_id(id).one(db).await?,
		None => None
	}) else {
		return Ok(Applied {
			ticket,
			lines: Vec::new(),
			requests: Vec::new(),
			wake: None
		});
	};
	count_use(db, found.id).await?;
	if !with_actions {
		return Ok(Applied {
			ticket,
			lines: Vec::new(),
			requests: Vec::new(),
			wake: None
		});
	}
	let suggested = rules::accept(db, ticket.id, found.id).await?;
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let mut changes = MacroActions::read(&found.actions).changes();
	if let Some((resolution, detail)) = suggested {
		changes.resolution = Some(resolution);
		changes.resolution_detail = detail;
	}
	apply(db, cipher, &contact, ticket, &changes, Some(actor), "macro").await
}

pub(in crate::api) fn fill_player(text: &str, name: &str) -> String {
	text.replace(PLAYER_TAG, name)
}

pub(in crate::api) fn placeholders<'a>(
	contact: &'a support_contacts::Model,
	ticket: &support_tickets::Model,
	log_summary: Option<&Value>,
	client_info: Option<&Value>
) -> Placeholders<'a> {
	Placeholders {
		player: &contact.display_name,
		ticket: Some(ticket.number),
		setup: setup_of(ticket.source, client_info, log_summary)
	}
}

#[cfg(test)]
mod tests {
	use entities::sea_orm_active_enums::{
		SupportChannel,
		SupportResolution,
		SupportTicketStatus
	};
	use serde_json::{from_value, json};

	use super::{
		MacroActions,
		Os,
		Placeholders,
		Setup,
		check_template,
		render,
		setup_of
	};

	const PATHS: &str = "Find your log:\n{{os}}\n{{windows oneclient}}\nW-OC\n{{windows \
	                     vanilla}}\nW-V\n{{macos}}\nM\n{{linux}}\nL\n{{/os}}\nThen \
	                     attach it.";

	fn values(os: Option<Os>, oneclient: bool) -> Placeholders<'static> {
		Placeholders {
			player: "Steve",
			ticket: Some(4821),
			setup: Setup { os, oneclient }
		}
	}

	#[test]
	fn known_os_and_oneclient_pick_one_variant() {
		assert_eq!(
			render(PATHS, &values(Some(Os::Windows), true)),
			"Find your log:\nW-OC\nThen attach it."
		);
		assert_eq!(
			render(PATHS, &values(Some(Os::Linux), true)),
			"Find your log:\nL\nThen attach it."
		);
	}

	#[test]
	fn unknown_launcher_shows_both_launcher_variants() {
		assert_eq!(
			render(PATHS, &values(Some(Os::Windows), false)),
			"Find your log:\n**OneClient**\nW-OC\n\n**Minecraft Launcher**\nW-V\nThen \
			 attach it."
		);
	}

	#[test]
	fn unknown_os_shows_every_system_with_labels() {
		let text = render(PATHS, &values(None, true));
		assert_eq!(
			text,
			"Find your log:\n**Windows**\nW-OC\n\n**macOS**\nM\n\n**Linux**\nL\nThen \
			 attach it."
		);
		let both = render(PATHS, &values(None, false));
		assert!(both.contains("**Windows (OneClient)**\nW-OC"));
		assert!(both.contains("**Windows (Minecraft Launcher)**\nW-V"));
	}

	#[test]
	fn player_and_ticket_fill_in() {
		assert_eq!(
			render("Hi {{player}}, about {{ ticket }}.", &values(None, false)),
			"Hi Steve, about #4821."
		);
	}

	#[test]
	fn bad_templates_are_refused() {
		assert!(check_template(PATHS).is_ok());
		assert!(check_template("{{os}}\n{{windows}}\nW").is_err());
		assert!(check_template("{{/os}}").is_err());
		assert!(check_template("{{windows}} outside").is_err());
		assert!(check_template("{{os}}{{os}}{{/os}}{{/os}}").is_err());
		assert!(check_template("{{os}}only intro{{/os}}").is_err());
		assert!(check_template("Hello {{name}}").is_err());
		assert!(check_template("{{os}}{{windows windows}}x{{/os}}").is_err());
	}

	#[test]
	fn setup_reads_the_log_summary_before_client_info() {
		let info = json!({ "os": "Windows 11", "launcher": "other", "source": "game" });
		let summary = json!({ "os": "macOS 15.1" });
		let setup = setup_of(SupportChannel::Discord, Some(&info), Some(&summary));
		assert_eq!(setup.os, Some(Os::Macos));
		assert!(!setup.oneclient);
		let setup = setup_of(
			SupportChannel::Ingame,
			Some(&json!({ "os": "Darwin", "launcher": "oneclient" })),
			None
		);
		assert_eq!(setup.os, Some(Os::Macos));
		assert!(setup.oneclient);
		assert!(setup_of(SupportChannel::Launcher, None, None).oneclient);
		assert_eq!(
			setup_of(SupportChannel::Discord, None, None),
			Setup::default()
		);
	}

	#[test]
	fn macro_actions_need_a_consistent_status() {
		let resolves = MacroActions {
			status: Some(SupportTicketStatus::Resolved),
			resolution: Some(SupportResolution::Answered),
			..MacroActions::default()
		};
		assert!(resolves.check().is_ok());
		let missing = MacroActions {
			status: Some(SupportTicketStatus::Resolved),
			..MacroActions::default()
		};
		assert!(missing.check().is_err());
		let mod_name = MacroActions {
			resolution: Some(SupportResolution::ThirdPartyMod),
			..MacroActions::default()
		};
		assert!(mod_name.check().is_err());
		let parsed: MacroActions = from_value(json!({
			"status": "resolved", "resolution": "answered", "tags": ["refund"], "requests": ["latest_log"]
		}))
		.unwrap_or_default();
		assert_eq!(parsed.tags, vec!["refund".to_owned()]);
		assert!(parsed.check().is_ok());
	}
}
