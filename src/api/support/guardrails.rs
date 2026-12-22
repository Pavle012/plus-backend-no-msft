use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;
use uuid::Uuid;

use crate::api::support::{copy, settings::SupportAgentSettings};

const PHRASE_CHARS: usize = 80;
pub(super) const SELF_HARM: &str = "self_harm";
pub(super) const HUMAN_ONLY: &str = "human_only";

static LINK: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(
		r"(?i)(?:\b[a-z][a-z0-9+.-]*://|\bwww\.)\S*|\b(?:[a-z0-9-]+\.)+[a-z]{2,24}/\S*|\b(?:[a-z0-9-]+\.)+(?:com|net|org|io|gg|me|dev|xyz|co|app|link|ly|ru|de|uk|us|tk|cc|to|site|online|info|biz|gl|be|sh|tv|so|fr|eu|nl|es|ca|au|br|jp|ch|se|ua|su|ws|live|store|shop|top|club|pro|fun|lol)\b(?:/\S*)?"
	)
	.ok()
});
static MENTION: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(r"(?i)@everyone|@here|<@[!&]?\d+>|discord(?:app)?\.(?:gg|com/invite)").ok()
});
static CAUSE: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"(?i)^\s*(?:[-*]\s*)?likely cause\s*:\s*(.*)$").ok());
static FIX: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"(?i)^\s*(?:[-*]\s*)?fix to try\s*:\s*(.*)$").ok());
static MARKDOWN_LINK: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"\[([^\]\n]*)\]\(\s*<?([^)\s>]+)>?\s*\)").ok());
const TRAILING: &[char] = &[
	'.', ',', ';', ':', '!', '?', ')', ']', '}', '\'', '"', '>', '*', '_'
];
const BUILD_PATH: &str = "/support/builds/";
const SENTENCE_ENDS: &[char] = &['.', '!', '?', ';', '\n'];
const SECRET_REQUESTS: &[&str] = &[
	"send",
	"share",
	"give",
	"tell",
	"provide",
	"post",
	"paste",
	"dm",
	"reply with",
	"what is your",
	"what's your",
	"whats your",
	"what are your",
	"how old",
	"need your",
	"let me know your",
	"let us know your"
];
const NOT_ASKING: &[&str] = &[
	"don't", "dont", "never", "will", "we'll", "i'll", "they'll", "it'll"
];
const MONEY_LEADS: &[&str] = &[
	"will", "i'll", "we'll", "you'll", "they'll", "he'll", "she'll", "shall", "can",
	"could", "would", "gonna", "you", "i've", "we've", "has", "have", "had", "been"
];
const MONEY_GRANTS: &[&str] = &[
	"refund",
	"refunded",
	"give",
	"given",
	"send",
	"sent",
	"get",
	"receive",
	"compensate",
	"compensated",
	"credit",
	"credited",
	"issue",
	"issued",
	"grant",
	"granted",
	"pay",
	"paid",
	"add",
	"added",
	"gift"
];
const MONEY_GIFTS: &[&str] = &[
	"here's",
	"here is",
	"here are",
	"on us",
	"for free",
	"free of charge",
	"on the house"
];
const NEGATIONS: &[&str] = &[
	"not", "no", "never", "can't", "cannot", "cant", "don't", "dont", "won't", "wont",
	"unable", "isn't", "aren't", "doesn't", "didn't", "wouldn't", "couldn't",
	"shouldn't", "haven't", "hasn't"
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Problem {
	Mention,
	Secret,
	Money,
	Unchecked
}

impl Problem {
	pub(super) fn code(self) -> &'static str {
		match self {
			Self::Mention => "mention",
			Self::Secret => "secret",
			Self::Money => "money",
			Self::Unchecked => "unchecked"
		}
	}
}

pub(super) fn strip_links(text: &str) -> Option<String> {
	let link = LINK.as_ref()?;
	Some(link.replace_all(text, " ").into_owned())
}

fn listed(lower: &str, patterns: &[String]) -> bool {
	patterns
		.iter()
		.map(|pattern| pattern.trim().to_lowercase())
		.any(|pattern| !pattern.is_empty() && lower.contains(&pattern))
}

fn not_asking(before: &[String]) -> bool {
	matches!(before, [.., last] if NOT_ASKING.contains(&last.as_str()))
		|| matches!(before, [.., first, second] if first == "do" && second == "not")
}

fn asks_for(words: &[String]) -> bool {
	SECRET_REQUESTS.iter().any(|request| {
		let wanted = phrase_words(request);
		words.windows(wanted.len()).enumerate().any(|(at, window)| {
			window == wanted.as_slice() && !words.get(..at).is_some_and(not_asking)
		})
	})
}

fn asks_for_secret(lower: &str, patterns: &[String]) -> bool {
	lower
		.replace('\u{2019}', "'")
		.split(SENTENCE_ENDS)
		.any(|sentence| listed(sentence, patterns) && asks_for(&phrase_words(sentence)))
}

fn has_words(words: &[String], phrase: &str) -> bool {
	let wanted = phrase_words(phrase);
	!wanted.is_empty() && words.windows(wanted.len()).any(|window| window == wanted)
}

fn grants(words: &[String]) -> bool {
	words.iter().enumerate().any(|(at, word)| {
		MONEY_GRANTS.contains(&word.as_str())
			&& (1..=2).any(|back| {
				at.checked_sub(back)
					.and_then(|before| words.get(before))
					.is_some_and(|lead| MONEY_LEADS.contains(&lead.as_str()))
			})
	})
}

fn promises_money(lower: &str, patterns: &[String]) -> bool {
	lower
		.replace('\u{2019}', "'")
		.split(|c: char| SENTENCE_ENDS.contains(&c) || c == ',')
		.flat_map(|clause| clause.split(" but "))
		.any(|clause| {
			if !listed(clause, patterns) {
				return false;
			}
			let words = phrase_words(clause);
			!words.iter().any(|word| NEGATIONS.contains(&word.as_str()))
				&& (grants(&words)
					|| MONEY_GIFTS.iter().any(|gift| has_words(&words, gift)))
		})
}

pub(super) fn check_agent_text(
	text: &str,
	agent: &SupportAgentSettings
) -> Result<(), Problem> {
	let mention = MENTION.as_ref().ok_or(Problem::Unchecked)?;
	if mention.is_match(text) {
		return Err(Problem::Mention);
	}
	let lower = text.to_lowercase();
	if asks_for_secret(&lower, &agent.secret_patterns) {
		return Err(Problem::Secret);
	}
	if promises_money(&lower, &agent.money_patterns) {
		return Err(Problem::Money);
	}
	Ok(())
}

fn check_strict(text: &str, agent: &SupportAgentSettings) -> Result<(), Problem> {
	check_agent_text(text, agent)?;
	if listed(&text.to_lowercase(), &agent.money_patterns) {
		return Err(Problem::Money);
	}
	Ok(())
}

pub(super) fn links(text: &str) -> Option<Vec<String>> {
	let markdown = MARKDOWN_LINK.as_ref()?;
	let bare = LINK.as_ref()?;
	let mut found: Vec<String> = markdown
		.captures_iter(text)
		.filter_map(|caps| caps.get(2))
		.map(|target| target.as_str().to_owned())
		.collect();
	let rest = markdown.replace_all(text, " $1 ");
	found.extend(
		bare.find_iter(&rest)
			.map(|link| link.as_str().trim_end_matches(TRAILING).to_owned())
	);
	let mut unique = Vec::with_capacity(found.len());
	for link in found {
		if !link.is_empty() && !unique.contains(&link) {
			unique.push(link);
		}
	}
	Some(unique)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
	pub(super) host: String,
	pub(super) path: String
}

pub(super) fn target(raw: &str) -> Option<Target> {
	let candidate = if raw.contains("://") {
		raw.to_owned()
	} else {
		format!("https://{raw}")
	};
	let url = Url::parse(&candidate).ok()?;
	let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
	if host.is_empty() {
		return None;
	}
	Some(Target {
		host,
		path: url.path().to_owned()
	})
}

fn host_matches(host: &str, entry: &str) -> bool {
	host == entry
		|| host
			.strip_suffix(entry)
			.is_some_and(|prefix| prefix.ends_with('.'))
}

pub(super) fn allowed(target: &Target, allowlist: &[String]) -> bool {
	let path = target.path.to_ascii_lowercase();
	allowlist.iter().any(|entry| {
		let entry = entry.trim().to_ascii_lowercase();
		match entry.split_once('/') {
			Some((host, prefix)) => {
				let prefix = format!("/{prefix}");
				target.host == host
					&& (path.starts_with(&prefix) || format!("{path}/") == prefix)
			}
			None => host_matches(&target.host, &entry)
		}
	})
}

pub(super) fn shared(host: &str, shared_hosts: &[String]) -> bool {
	shared_hosts
		.iter()
		.any(|entry| host_matches(host, &entry.trim().to_ascii_lowercase()))
}

pub(super) fn build_page(target: &Target, public_url: &str) -> Option<Option<Uuid>> {
	let own = self::target(public_url)?;
	if target.host != own.host {
		return None;
	}
	let rest = target.path.strip_prefix(BUILD_PATH)?;
	Some(Uuid::parse_str(rest.trim_end_matches('/')).ok())
}

pub(super) fn link_text(text: &str, link: &str) -> Option<String> {
	MARKDOWN_LINK
		.as_ref()?
		.captures_iter(text)
		.find(|caps| caps.get(2).is_some_and(|target| target.as_str() == link))
		.and_then(|caps| caps.get(1))
		.map(|label| label.as_str().trim().to_owned())
		.filter(|label| !label.is_empty())
}

pub(super) fn names_other_site(label: &str, host: &str) -> bool {
	let Some(bare) = LINK.as_ref() else {
		return false;
	};
	bare.find_iter(label).any(|found| {
		target(found.as_str().trim_end_matches(TRAILING)).is_some_and(|named| {
			!host_matches(host, &named.host) && !host_matches(&named.host, host)
		})
	})
}

pub(super) fn without_link(text: &str, link: &str) -> String {
	let escaped = regex::escape(link);
	let markdown = Regex::new(&format!(r"\[([^\]\n]*)\]\(\s*<?{escaped}>?\s*\)")).ok();
	let text = match markdown {
		Some(markdown) => markdown.replace_all(text, "$1").into_owned(),
		None => text.to_owned()
	};
	text.replace(link, "")
}

fn phrase_words(text: &str) -> Vec<String> {
	text.to_lowercase()
		.split(|c: char| !c.is_alphanumeric() && c != '\'')
		.filter(|word| !word.is_empty())
		.map(str::to_owned)
		.collect()
}

pub(super) fn has_phrase(text: &str, phrases: &[String]) -> bool {
	let words = phrase_words(text);
	phrases.iter().any(|phrase| {
		let wanted = phrase_words(phrase);
		!wanted.is_empty() && words.windows(wanted.len()).any(|window| window == wanted)
	})
}

pub(super) fn human_only_category(
	category: Option<&str>,
	agent: &SupportAgentSettings
) -> bool {
	category.is_some_and(|category| {
		agent
			.human_only_categories
			.iter()
			.any(|listed| listed == category)
	})
}

pub(super) fn person_reason(
	text: &str,
	agent: &SupportAgentSettings
) -> Option<&'static str> {
	if has_phrase(text, &agent.self_harm_keywords) {
		Some(SELF_HARM)
	} else if has_phrase(text, &agent.human_only_keywords) {
		Some(HUMAN_ONLY)
	} else if has_phrase(text, &agent.human_keywords) {
		Some("human")
	} else {
		None
	}
}

pub(super) fn data_loss(text: &str, agent: &SupportAgentSettings) -> bool {
	has_phrase(text, &agent.data_loss_keywords)
}

pub(super) fn needs_staff(text: &str, agent: &SupportAgentSettings) -> bool {
	person_reason(text, agent).is_some() || data_loss(text, agent)
}

fn capped(text: &str) -> String {
	let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
	let mut phrase = if collapsed.chars().count() > PHRASE_CHARS {
		let cut: String = collapsed.chars().take(PHRASE_CHARS).collect();
		match cut.rfind(' ') {
			Some(space) if space > 0 => cut[..space].to_owned(),
			_ => cut
		}
	} else {
		collapsed
	};
	let kept = phrase
		.trim_end_matches(|c: char| c.is_whitespace() || ".,;:!?-".contains(c))
		.len();
	phrase.truncate(kept);
	phrase
}

fn noted(notes: &str) -> Option<(String, String)> {
	let cause_label = CAUSE.as_ref()?;
	let fix_label = FIX.as_ref()?;
	let mut cause: Option<String> = None;
	for line in notes.lines() {
		if let Some(found) = cause_label.captures(line).and_then(|caps| caps.get(1)) {
			let text = found.as_str().trim();
			cause = (!text.is_empty()).then(|| text.to_owned());
		} else if let Some(found) = fix_label.captures(line).and_then(|caps| caps.get(1))
			&& let Some(cause) = &cause
		{
			let text = found.as_str().trim();
			if !text.is_empty() {
				return Some((cause.clone(), text.to_owned()));
			}
		}
	}
	None
}

pub(super) fn likely_cause_line(
	notes: &str,
	agent: &SupportAgentSettings
) -> Result<Option<String>, Problem> {
	let Some((cause, fix)) = noted(notes) else {
		return Ok(None);
	};
	let cause = capped(&strip_links(&cause).ok_or(Problem::Unchecked)?);
	let fix = capped(&strip_links(&fix).ok_or(Problem::Unchecked)?);
	if cause.is_empty() || fix.is_empty() {
		return Ok(None);
	}
	check_strict(&cause, agent)?;
	check_strict(&fix, agent)?;
	Ok(Some(copy::likely_cause(&cause, &fix)))
}

#[cfg(test)]
mod tests {
	use super::{
		Problem,
		allowed,
		build_page,
		capped,
		has_phrase,
		likely_cause_line,
		link_text,
		links,
		names_other_site,
		noted,
		shared,
		target,
		without_link
	};
	use crate::api::support::settings::SupportAgentSettings;

	#[test]
	fn links_are_found_in_markdown_and_bare_text() {
		let found = links(
			"See [the guide](https://polyfrost.org/docs). Or www.example.com/x, and \
			 evil.ru."
		);
		assert_eq!(
			found,
			Some(vec![
				"https://polyfrost.org/docs".to_owned(),
				"www.example.com/x".to_owned(),
				"evil.ru".to_owned()
			])
		);
	}

	#[test]
	fn link_text_that_names_another_site_is_caught() {
		let text = "Get it from [modrinth.com/mod/polyplus](https://evil.ru/x) or [here](https://modrinth.com/a).";
		assert_eq!(
			link_text(text, "https://evil.ru/x").as_deref(),
			Some("modrinth.com/mod/polyplus")
		);
		assert_eq!(
			link_text(text, "https://modrinth.com/a").as_deref(),
			Some("here")
		);
		assert_eq!(link_text("bare https://x.com", "https://x.com"), None);
		assert!(names_other_site("modrinth.com/mod/polyplus", "evil.ru"));
		assert!(!names_other_site("modrinth.com", "cdn.modrinth.com"));
		assert!(!names_other_site("the download page", "evil.ru"));
	}

	#[test]
	fn the_allowlist_matches_hosts_and_path_prefixes() {
		let agent = SupportAgentSettings::default();
		let list = &agent.link_allowlist;
		let check = |raw: &str| target(raw).is_some_and(|found| allowed(&found, list));
		assert!(check("https://polyfrost.org/x"));
		assert!(check("docs.polyfrost.org"));
		assert!(!check("evilpolyfrost.org"));
		assert!(check("https://github.com/Polyfrost/OneConfig"));
		assert!(check("https://github.com/polyfrost/"));
		assert!(!check("https://github.com/someone/else"));
		assert!(!check("https://github.com/Polyfrost-fake/x"));
		assert_eq!(
			target("https://b\u{fc}cher.de/a").map(|found| found.host),
			Some("xn--bcher-kva.de".to_owned())
		);
		assert!(shared("gist.github.com", &agent.shared_hosts));
		assert!(!shared("polyfrost.org", &agent.shared_hosts));
	}

	#[test]
	fn build_pages_are_spotted_on_our_own_host() {
		let public = "https://api.polyfrost.org";
		let page =
			target("https://api.polyfrost.org/support/builds/0192f0aa-0000-7000-8000-000000000001");
		assert!(page.is_some_and(|page| {
			build_page(&page, public).is_some_and(|id| id.is_some())
		}));
		let other = target("https://polyfrost.org/support/builds/x");
		assert!(other.is_some_and(|other| build_page(&other, public).is_none()));
	}

	#[test]
	fn denied_links_keep_their_text() {
		assert_eq!(
			without_link(
				"Try [this](https://x.io/a) or https://x.io/a now",
				"https://x.io/a"
			),
			"Try this or  now"
		);
	}

	#[test]
	fn phrases_match_whole_words() {
		let phrases = vec!["human".to_owned(), "real person".to_owned()];
		assert!(has_phrase("Can I talk to a HUMAN?", &phrases));
		assert!(has_phrase("is this a real person", &phrases));
		assert!(!has_phrase("humanity is great", &phrases));
		assert!(!has_phrase("a real nice person", &phrases));
	}

	const NOTES: &str = "## crash-on-join\nclass: wait, turn: player\n- Likely cause: an \
	                     outdated Sodium build, see https://modrinth.com/mod/sodium\n- \
	                     Fix to try: updating Sodium from modrinth.com/mod/sodium.";

	#[test]
	fn the_first_issue_with_both_phrases_wins() {
		assert_eq!(noted("Fix to try: x\nLikely cause: y"), None);
		assert_eq!(
			noted("likely cause: a\nlikely cause: b\nfix to try: c"),
			Some(("b".to_owned(), "c".to_owned()))
		);
	}

	#[test]
	fn links_are_stripped_and_the_line_is_built() {
		let agent = SupportAgentSettings::default();
		assert_eq!(
			likely_cause_line(NOTES, &agent),
			Ok(Some(
				"If it's still happening, it's probably an outdated Sodium build, see. \
				 Try updating Sodium from, or reply here."
					.to_owned()
			))
		);
		assert_eq!(likely_cause_line("class: wait", &agent), Ok(None));
	}

	#[test]
	fn agent_text_that_fails_a_check_is_left_out() {
		let agent = SupportAgentSettings::default();
		assert_eq!(
			likely_cause_line("Likely cause: x\nFix to try: ping @everyone", &agent),
			Err(Problem::Mention)
		);
		assert_eq!(
			likely_cause_line("Likely cause: x\nFix to try: send your password", &agent),
			Err(Problem::Secret)
		);
		assert_eq!(
			likely_cause_line("Likely cause: x\nFix to try: asking for a refund", &agent),
			Err(Problem::Money)
		);
	}

	#[test]
	fn phrases_are_capped_at_eighty_characters() {
		let long = "word ".repeat(40);
		let phrase = capped(&long);
		assert!(phrase.chars().count() <= 80);
		assert!(phrase.ends_with("word"));
		assert_eq!(capped("  a  b.  "), "a b");
	}
}
