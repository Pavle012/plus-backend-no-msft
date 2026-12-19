use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::support::{bridge::BotReply, copy};

pub(super) const COMPONENTS_V2: u64 = 1 << 15;
pub(super) const CARD: &str = "card";
pub(super) const STAFF_ACCENT: u32 = 0x2639DD;
pub(super) const AGENT_ACCENT: u32 = 0x8A63F2;
pub(super) const SYSTEM_ACCENT: u32 = 0x4E5058;
pub(super) const SUPPRESS_EMBEDS: u64 = 1 << 2;
const TEXT_LIMIT: usize = 4000;
const PLAIN_LIMIT: usize = 2000;
const COMPONENT_LIMIT: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Author {
	Staff,
	Agent,
	Auto,
	System
}

impl Author {
	fn as_str(self) -> &'static str {
		match self {
			Self::Staff => "staff",
			Self::Agent => "agent",
			Self::Auto => "auto",
			Self::System => "system"
		}
	}

	fn parse(value: &str) -> Self {
		match value {
			"staff" => Self::Staff,
			"agent" => Self::Agent,
			"auto" => Self::Auto,
			_ => Self::System
		}
	}

	fn accent(self) -> u32 {
		match self {
			Self::Staff => STAFF_ACCENT,
			Self::Agent => AGENT_ACCENT,
			Self::Auto | Self::System => SYSTEM_ACCENT
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CardFile {
	pub(super) id: Uuid,
	pub(super) name: String
}

#[derive(Debug, Clone, Default)]
pub(super) struct Card {
	pub(super) author: Option<Author>,
	pub(super) name: Option<String>,
	pub(super) label: Option<String>,
	pub(super) avatar: Option<String>,
	pub(super) note: Option<String>,
	pub(super) number: Option<i64>,
	pub(super) category: Option<String>,
	pub(super) previous: Option<i64>,
	pub(super) files: Vec<CardFile>,
	/// Sent as a normal message. Discord can't turn a card into one or back, so
	/// edits follow what the message was sent as.
	pub(super) plain: bool,
	/// Which piece of the text a plain message shows. Text over Discord's limit
	/// goes out as several messages, each stored with the whole text.
	pub(super) part: usize
}

impl Card {
	pub(super) fn staff(name: &str) -> Self {
		Self {
			author: Some(Author::Staff),
			name: Some(name.to_owned()),
			label: Some(copy::POLYFROST_TEAM.to_owned()),
			..Self::default()
		}
	}

	pub(super) fn agent(persona: &str, disclosure: Option<String>) -> Self {
		Self {
			author: Some(Author::Agent),
			name: Some(persona.to_owned()),
			label: Some(
				disclosure.unwrap_or_else(|| copy::AI_ASSISTANT.to_owned())
			),
			..Self::default()
		}
	}

	pub(super) fn auto() -> Self {
		Self {
			author: Some(Author::Auto),
			label: Some(copy::AUTOMATIC_REPLY.to_owned()),
			..Self::default()
		}
	}

	pub(super) fn system() -> Self {
		Self {
			author: Some(Author::System),
			..Self::default()
		}
	}

	pub(super) fn with_note(mut self, note: impl Into<String>) -> Self {
		self.note = Some(note.into());
		self
	}

	pub(super) fn parts(&self, body: &str) -> usize {
		pieces(&self.compose(body)).len()
	}

	fn compose(&self, body: &str) -> String {
		let header = match (self.author, &self.name, &self.label) {
			(Some(Author::Agent), _, Some(label)) =>
				(label != copy::AI_ASSISTANT).then(|| format!("-# {label}")),
			(_, Some(name), Some(label)) =>
				Some(format!("**{}** · {label}", escape_name(name))),
			_ => self.header()
		};
		[
			self.note.clone(),
			header,
			Some(body.trim_end().to_owned()),
			self.footer()
		]
		.into_iter()
		.flatten()
		.filter(|part| !part.is_empty())
		.collect::<Vec<_>>()
		.join("\n")
	}

	pub(super) fn to_value(&self) -> Value {
		let mut card = json!({
			"author": self.author.unwrap_or(Author::System).as_str(),
		});
		let fields = [
			("name", self.name.as_ref()),
			("label", self.label.as_ref()),
			("avatar", self.avatar.as_ref()),
			("note", self.note.as_ref()),
			("category", self.category.as_ref())
		];
		for (key, value) in fields {
			if let Some(value) = value {
				card[key] = json!(value);
			}
		}
		if self.plain {
			card["plain"] = json!(true);
		}
		if self.part > 0 {
			card["part"] = json!(self.part);
		}
		if let Some(number) = self.number {
			card["number"] = json!(number);
		}
		if let Some(previous) = self.previous {
			card["previous"] = json!(previous);
		}
		if !self.files.is_empty() {
			card["files"] = self
				.files
				.iter()
				.map(|file| json!({ "id": file.id, "name": file.name }))
				.collect();
		}
		card
	}

	pub(super) fn from_value(value: Option<&Value>) -> Self {
		let Some(value) = value else {
			return Self::system();
		};
		let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
		Self {
			author: Some(Author::parse(
				value.get("author").and_then(Value::as_str).unwrap_or_default()
			)),
			name: text("name"),
			label: text("label"),
			avatar: text("avatar"),
			note: text("note"),
			number: value.get("number").and_then(Value::as_i64),
			category: text("category"),
			previous: value.get("previous").and_then(Value::as_i64),
			plain: value.get("plain").and_then(Value::as_bool) == Some(true),
			part: value
				.get("part")
				.and_then(Value::as_u64)
				.and_then(|part| usize::try_from(part).ok())
				.unwrap_or(0),
			files: value
				.get("files")
				.and_then(Value::as_array)
				.map(|files| {
					files
						.iter()
						.filter_map(|file| {
							Some(CardFile {
								id: file.get("id")?.as_str()?.parse().ok()?,
								name: file.get("name")?.as_str()?.to_owned()
							})
						})
						.collect()
				})
				.unwrap_or_default()
		}
	}

	fn header(&self) -> Option<String> {
		let name = self.name.as_deref().map(escape_name);
		match (&name, &self.label) {
			(Some(name), Some(label)) => Some(format!("**{name}**\n-# {label}")),
			(Some(name), None) => Some(format!("**{name}**")),
			(None, Some(label)) => Some(format!("-# {label}")),
			(None, None) => None
		}
	}

	fn footer(&self) -> Option<String> {
		let number = self.number?;
		let mut footer = copy::card_ticket(number, self.category.as_deref());
		if let Some(previous) = self.previous {
			footer = copy::card_follow_up(&footer, previous);
		}
		Some(format!("-# {footer}"))
	}
}

fn escape_name(name: &str) -> String {
	let mut escaped = String::with_capacity(name.len());
	for character in name.chars() {
		if matches!(
			character,
			'\\' | '*' | '_' | '~' | '`' | '|' | '>' | '#' | '[' | ']' | '-'
		) {
			escaped.push('\\');
		}
		escaped.push(character);
	}
	escaped
}

fn text(content: &str) -> Value { json!({ "type": 10, "content": content }) }

fn count(component: &Value) -> usize {
	let children = component
		.get("components")
		.and_then(Value::as_array)
		.map_or(0, |children| children.iter().map(count).sum());
	let accessory = component.get("accessory").map_or(0, count);
	1 + children + accessory
}

fn fit(body: &str, room: usize) -> String {
	if body.chars().count() <= room {
		return body.to_owned();
	}
	let mut cut: String = body.chars().take(room.saturating_sub(1)).collect();
	cut.push('…');
	cut
}

pub(super) fn replace(card: &Card, body: &str, rows: &Value) -> BotReply {
	BotReply {
		content: Some(plain(card, body)),
		components: Some(rows.clone()),
		update: true,
		..BotReply::default()
	}
}

// shortcut: a code block or a link that crosses the limit breaks in two, keep
// them whole if staff paste long ones.
fn pieces(text: &str) -> Vec<&str> {
	let mut pieces = Vec::new();
	let mut rest = text;
	while let Some((end, _)) = rest.char_indices().nth(PLAIN_LIMIT) {
		let head = &rest[..end];
		let at = ['\n', ' ']
			.into_iter()
			.find_map(|gap| head.rfind(gap).filter(|at| *at >= end / 2));
		pieces.push(&rest[..at.unwrap_or(end)]);
		rest = &rest[at.map_or(end, |at| at + 1)..];
	}
	pieces.push(rest);
	pieces
}

pub(super) fn plain(card: &Card, body: &str) -> String {
	pieces(&card.compose(body))
		.get(card.part)
		.copied()
		.unwrap_or_default()
		.to_owned()
}

pub(super) fn render(card: &Card, body: &str, rows: &Value) -> Value {
	let author = card.author.unwrap_or(Author::System);
	let header = card.header();
	let note = card.note.as_deref().filter(|note| !note.is_empty());
	let footer = card.footer();
	let chrome: usize = [header.as_deref(), note, footer.as_deref()]
		.into_iter()
		.flatten()
		.map(|part| part.chars().count())
		.sum();
	let body = fit(body.trim_end(), TEXT_LIMIT.saturating_sub(chrome));
	let mut inner = Vec::new();
	match (header, &card.avatar) {
		(Some(header), Some(avatar)) => inner.push(json!({
			"type": 9,
			"components": [text(&header)],
			"accessory": { "type": 11, "media": { "url": avatar } },
		})),
		(Some(header), None) => inner.push(text(&header)),
		(None, _) => {}
	}
	if let Some(note) = note {
		inner.push(text(note));
	}
	if !body.is_empty() {
		inner.push(text(&body));
	}
	if !card.files.is_empty() {
		let items: Vec<Value> = card
			.files
			.iter()
			.map(|file| {
				json!({ "media": { "url": format!("attachment://{}", file.name) } })
			})
			.collect();
		inner.push(json!({ "type": 12, "items": items }));
	}
	let rows: Vec<Value> = rows.as_array().cloned().unwrap_or_default();
	let fixed = 1 + inner.iter().map(count).sum::<usize>()
		+ if footer.is_some() { 2 } else { 0 };
	let mut used = fixed;
	for row in rows {
		let size = count(&row);
		if used + size > COMPONENT_LIMIT {
			break;
		}
		used += size;
		inner.push(row);
	}
	if let Some(footer) = footer {
		inner.push(json!({ "type": 14, "divider": true, "spacing": 1 }));
		inner.push(text(&footer));
	}
	if inner.is_empty() {
		inner.push(text("\u{200b}"));
	}
	json!([{
		"type": 17,
		"accent_color": author.accent(),
		"components": inner,
	}])
}

#[cfg(test)]
mod tests {
	use super::{Card, PLAIN_LIMIT, plain};

	#[test]
	fn plain_messages_keep_the_text_and_who_wrote_it() {
		assert_eq!(plain(&Card::system(), "Hello"), "Hello");
		assert_eq!(plain(&Card::agent("Frost", None), "Hello"), "Hello");
		assert_eq!(
			plain(
				&Card::agent("Frost", Some("Frost, an AI".to_owned())),
				"Hello"
			),
			"-# Frost, an AI\nHello"
		);
		let card = Card {
			number: Some(7),
			..Card::staff("A_b")
		};
		assert_eq!(
			plain(&card, "Hello"),
			"**A\\_b** · Polyfrost team\nHello\n-# Ticket #7"
		);
	}

	#[test]
	fn plain_and_part_survive_storage() {
		let card = Card {
			plain: true,
			part: 2,
			..Card::system()
		};
		let stored = Card::from_value(Some(&card.to_value()));
		assert!(stored.plain);
		assert_eq!(stored.part, 2);
		assert!(!Card::from_value(Some(&Card::system().to_value())).plain);
	}

	#[test]
	fn long_text_splits_at_lines_then_words_and_loses_nothing() {
		let card = Card::staff("Sam");
		let split = |body: &str| -> Vec<String> {
			(0..card.parts(body))
				.map(|part| {
					plain(
						&Card {
							part,
							..card.clone()
						},
						body
					)
				})
				.collect()
		};
		assert_eq!(split("Hello").len(), 1);

		let lines = vec!["é".repeat(99); 39].join("\n");
		let pieces = split(&lines);
		assert_eq!(pieces.len(), 2);
		assert_eq!(
			pieces.join("\n"),
			format!("**Sam** · Polyfrost team\n{lines}")
		);

		let words = vec!["word"; 700].join(" ");
		let pieces = split(&words);
		assert_eq!(pieces.len(), 2);
		assert!(pieces[0].ends_with("word") && pieces[1].starts_with("word"));

		let pieces = split(&"a".repeat(4000));
		assert_eq!(pieces.len(), 3);
		assert!(
			pieces
				.iter()
				.all(|piece| piece.chars().count() <= PLAIN_LIMIT)
		);
	}
}
