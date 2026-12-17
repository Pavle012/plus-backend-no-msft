use std::sync::LazyLock;

use regex::Regex;

use crate::api::settings::TextFilter;

static LINK: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(
		r"(?i)(https?://|www\.|discord\.gg/|[a-z0-9-]+\.(com|net|org|gg|io|xyz|me|co|ru|tk|ly|link|app|dev|tv|be|info|site|online|shop|top|club)(/|\b))",
	)
	.expect("the link pattern compiles")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rejection {
	BlockedWord,
	Link,
}

fn fold(character: char) -> Option<char> {
	let character = character.to_lowercase().next().unwrap_or(character);
	Some(match character {
		'0' => 'o',
		'1' => 'i',
		'3' => 'e',
		'4' | '@' => 'a',
		'5' | '$' => 's',
		'7' => 't',
		'8' => 'b',
		other if other.is_alphanumeric() => other,
		_ => return None,
	})
}

fn words(text: &str) -> Vec<String> {
	text.split(|character: char| {
		character.is_whitespace() || character == '_' || character == '-'
	})
	.map(|word| word.chars().filter_map(fold).collect::<String>())
	.filter(|word| !word.is_empty())
	.collect()
}

pub(crate) fn check(filter: &TextFilter, text: &str) -> Result<(), Rejection> {
	if filter.block_links && LINK.is_match(text) {
		return Err(Rejection::Link);
	}

	let joined = format!(" {} ", words(text).join(" "));
	let blocked = filter.blocked_words.iter().any(|entry| {
		let entry = words(entry).join(" ");
		!entry.is_empty() && joined.contains(&format!(" {entry} "))
	});
	if blocked {
		return Err(Rejection::BlockedWord);
	}
	Ok(())
}
