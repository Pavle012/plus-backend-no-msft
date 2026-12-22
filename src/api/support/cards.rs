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
const MAX_LINES: usize = 6;
const FENCE: &str = "```";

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
	/// Sent like a person types in chat: one plain message per line.
	pub(super) lines: bool,
	/// Which piece of the text a plain message shows. Text over Discord's limit
	/// or sent by line goes out as several messages, each stored with the whole
	/// text.
	pub(super) part: usize,
	/// How to send the files the message asks for, under its text. It's fixed
	/// copy with nothing private in it, so it isn't sealed.
	pub(super) files_ask: Option<String>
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

	pub(super) fn parts(&self, body: &str) -> usize { self.split(body).len() }

	fn split(&self, body: &str) -> Vec<String> {
		let lines = if self.lines {
			by_line(body)
		} else {
			vec![body.to_owned()]
		};
		let mut split = Vec::new();
		for (index, line) in lines.iter().enumerate() {
			let mut around = self.clone();
			if index > 0 {
				around.note = None;
				around.name = None;
				around.label = None;
			}
			if index + 1 < lines.len() {
				around.files_ask = None;
			}
			let text = around.compose(line);
			let ask = around.files_ask.map_or(0, |ask| ask.chars().count() + 2);
			split.extend(pieces(&text, ask).into_iter().map(str::to_owned));
		}
		split
	}

	fn compose(&self, body: &str) -> String {
		let header = match (self.author, &self.name, &self.label) {
			(Some(Author::Agent), _, Some(label)) =>
				(label != copy::AI_ASSISTANT).then(|| format!("-# {label}")),
			(_, Some(name), Some(label)) =>
				Some(format!("**{}** · {label}", escape_name(name))),
			_ => self.header()
		};
		let body = match &self.files_ask {
			Some(ask) => format!("{}\n\n{ask}", body.trim_end()),
			None => body.trim_end().to_owned()
		};
		let join = |parts: [Option<&str>; 4]| {
			parts
				.into_iter()
				.flatten()
				.filter(|part| !part.is_empty())
				.collect::<Vec<_>>()
				.join("\n")
		};
		let (note, header) = (self.note.as_deref(), header.as_deref());
		let footer = self.footer();
		let text = join([note, header, Some(&body), footer.as_deref()]);
		if text.chars().count() <= PLAIN_LIMIT {
			return text;
		}
		// Text in several messages names its ticket in the first one.
		join([note, header, footer.as_deref(), Some(&body)])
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
			("category", self.category.as_ref()),
			("files_ask", self.files_ask.as_ref())
		];
		for (key, value) in fields {
			if let Some(value) = value {
				card[key] = json!(value);
			}
		}
		if self.plain {
			card["plain"] = json!(true);
		}
		if self.lines {
			card["lines"] = json!(true);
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
			lines: value.get("lines").and_then(Value::as_bool) == Some(true),
			part: value
				.get("part")
				.and_then(Value::as_u64)
				.and_then(|part| usize::try_from(part).ok())
				.unwrap_or(0),
			files_ask: text("files_ask"),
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

/// Blank lines are dropped and a code block stays whole. Text that needs more
/// than [`MAX_LINES`] messages stays in one.
fn by_line(body: &str) -> Vec<String> {
	let mut lines = Vec::new();
	let mut block: Option<(String, usize)> = None;
	for line in body.lines() {
		let (run, info) = fence(line);
		match &mut block {
			Some((code, open)) => {
				code.push('\n');
				code.push_str(line);
				if run >= *open && info.trim().is_empty() {
					lines.extend(block.take().map(|(code, _)| code));
				}
			}
			None if run > 0 => block = Some((line.to_owned(), run)),
			None if line.trim().is_empty() => {}
			None => lines.push(line.trim_end().to_owned())
		}
	}
	lines.extend(block.map(|(code, _)| code));
	if (1..=MAX_LINES).contains(&lines.len()) {
		lines
	} else {
		vec![body.to_owned()]
	}
}

/// The length of the backtick run that opens or closes a code block on `line`,
/// or 0, and the text after it. A fence's info string can't hold a backtick.
fn fence(line: &str) -> (usize, &str) {
	let trimmed = line.trim_start();
	let rest = trimmed.trim_start_matches('`');
	let run = trimmed.len() - rest.len();
	if run >= FENCE.len() && !rest.contains('`') {
		(run, rest)
	} else {
		(0, rest)
	}
}

// shortcut: a code block or a link that crosses the limit breaks in two, keep
// them whole if staff paste long ones.
/// The last `ask` characters are the file instructions. They stay in one piece
/// with the end of the text.
fn pieces(text: &str, ask: usize) -> Vec<&str> {
	let mut pieces = Vec::new();
	let mut rest = text;
	loop {
		let left = rest.chars().count();
		if left <= PLAIN_LIMIT {
			break;
		}
		let room = if ask < PLAIN_LIMIT && left - ask <= PLAIN_LIMIT {
			PLAIN_LIMIT - ask
		} else {
			PLAIN_LIMIT
		};
		let end = rest
			.char_indices()
			.nth(room)
			.map_or(rest.len(), |(end, _)| end);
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

/// A message kept only for its files can be past the end of the text.
pub(super) fn plain(card: &Card, body: &str) -> String {
	card.split(body)
		.into_iter()
		.nth(card.part)
		.unwrap_or_else(|| "\u{200b}".to_owned())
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
	use super::{Card, PLAIN_LIMIT, by_line, plain};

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
	fn text_splits_by_line_and_keeps_code_blocks_whole() {
		assert_eq!(
			by_line("hey\n\ntry this:\n```\na\n\nb\n```\nthen restart"),
			["hey", "try this:", "```\na\n\nb\n```", "then restart"]
		);
		assert_eq!(by_line("one line"), ["one line"]);
		assert_eq!(by_line(""), [""]);
		assert_eq!(by_line("run `a```b` now\nok"), ["run `a```b` now", "ok"]);
		assert_eq!(by_line("see:\n````\n```\nx\n````\nok"), [
			"see:",
			"````\n```\nx\n````",
			"ok"
		]);
		let long = "a\nb\nc\nd\ne\nf\ng";
		assert_eq!(by_line(long), [long]);
		assert_eq!(by_line("a\nb\nc\nd\ne\nf").len(), 6);
	}

	#[test]
	fn only_the_first_line_says_who_wrote_it() {
		let card = Card {
			lines: true,
			..Card::staff("Sam")
		};
		let split = card.split("one\ntwo\nthree");
		assert_eq!(split, ["**Sam** · Polyfrost team\none", "two", "three"]);
		let long = format!("one\n{}", "a".repeat(PLAIN_LIMIT + 1));
		assert_eq!(card.parts(&long), 3);
	}

	#[test]
	fn file_instructions_share_a_message_with_the_end_of_the_text() {
		let ask = format!("Send your log:\n{}", "step\n".repeat(60).trim_end());
		for (lines, body) in [
			(true, format!("one\n{}", "word ".repeat(390))),
			(true, format!("one\n{}", "é".repeat(1950))),
			(false, "word ".repeat(790)),
			(false, "é".repeat(1999))
		] {
			let card = Card {
				lines,
				files_ask: Some(ask.clone()),
				..Card::system()
			};
			let split = card.split(&body);
			assert!(
				split
					.iter()
					.all(|piece| piece.chars().count() <= PLAIN_LIMIT)
			);
			let text = split
				.last()
				.and_then(|last| last.strip_suffix(&format!("\n\n{ask}")));
			assert!(text.is_some_and(|text| !text.is_empty()));
		}
	}

	#[test]
	fn long_text_names_its_ticket_in_the_first_message() {
		let card = Card {
			number: Some(7),
			..Card::staff("Sam")
		};
		assert!(card.split("hi")[0].ends_with("hi\n-# Ticket #7"));
		let split = card.split(&"x ".repeat(1500));
		assert_eq!(split.len(), 2);
		assert!(split[0].starts_with("**Sam** · Polyfrost team\n-# Ticket #7\nx"));
		assert!(!split[1].contains("Ticket"));
	}

	#[test]
	fn plain_and_part_survive_storage() {
		let card = Card {
			plain: true,
			lines: true,
			part: 2,
			..Card::system()
		};
		let stored = Card::from_value(Some(&card.to_value()));
		assert!(stored.plain && stored.lines);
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
