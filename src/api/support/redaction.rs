use std::sync::LazyLock;

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation
};
use axum::Json;
use regex::{NoExpand, Regex};
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::task::spawn_blocking;

use crate::api::{
	ApiState,
	support::{SupportError, SupportResult}
};

struct Rule {
	id: &'static str,
	pattern: &'static str,
	replacement: &'static str
}

const RULES: &[Rule] = &[
	Rule {
		id: "access_token_arg",
		pattern: "--accessToken[ =][^ \\t\\r\\n]+",
		replacement: "--accessToken <redacted>"
	},
	Rule {
		id: "uuid_arg",
		pattern: "--uuid[ =][^ \\t\\r\\n]+",
		replacement: "--uuid <redacted>"
	},
	Rule {
		id: "polyplus_token",
		pattern: "POLYPLUS_TOKEN[ =:]+[^ \\t\\r\\n]+",
		replacement: "POLYPLUS_TOKEN=<redacted>"
	},
	Rule {
		id: "authorization_header",
		pattern: "[Aa][Uu][Tt][Hh][Oo][Rr][Ii][Zz][Aa][Tt][Ii][Oo][Nn]:[ \\t]*[^\\r\\n]+",
		replacement: "Authorization: <redacted>"
	},
	Rule {
		id: "session_id",
		pattern: "Session ID is [^)\\r\\n]+",
		replacement: "Session ID is <redacted>"
	},
	Rule {
		id: "jwt",
		pattern: "eyJ[A-Za-z0-9_-]+\\.[A-Za-z0-9_-]+\\.[A-Za-z0-9_-]+",
		replacement: "<token>"
	},
	Rule {
		id: "email",
		pattern: "[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\\.[A-Za-z]{2,}",
		replacement: "<email>"
	},
	Rule {
		id: "ipv6_full",
		pattern: "(?:[0-9A-Fa-f]{1,4}:){7}[0-9A-Fa-f]{1,4}",
		replacement: "<ip>"
	},
	Rule {
		id: "ipv6_compressed",
		pattern: "[0-9A-Fa-f]{1,4}(?::[0-9A-Fa-f]{1,4}){0,6}::(?:[0-9A-Fa-f]{1,4}(?\
		          ::[0-9A-Fa-f]{1,4}){0,6})?",
		replacement: "<ip>"
	},
	Rule {
		id: "ipv6_leading",
		pattern: "::(?:(?:[0-9A-Fa-f]{1,4}:){1,6}(?:[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,\
		          3}\\.[0-9]{1,3}|[0-9A-Fa-f]{1,4})|[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,\
		          3}\\.[0-9]{1,3}|[0-9A-Fa-f]{4}|[0-9A-Fa-f]{0,2}[0-9][0-9A-Fa-f]{0,2})",
		replacement: "<ip>"
	},
	Rule {
		id: "ipv4",
		pattern: "[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,3}",
		replacement: "<ip>"
	},
	Rule {
		id: "windows_home",
		pattern: "[A-Za-z]:\\\\[Uu][Ss][Ee][Rr][Ss]\\\\[^\\\\/\\r\\n]+",
		replacement: "C:\\Users\\<user>"
	},
	Rule {
		id: "windows_home_slash",
		pattern: "[A-Za-z]:/[Uu][Ss][Ee][Rr][Ss]/[^\\\\/\\r\\n]+",
		replacement: "C:/Users/<user>"
	},
	Rule {
		id: "mac_home",
		pattern: "/Users/[^\\\\/\\r\\n]+",
		replacement: "/Users/<user>"
	},
	Rule {
		id: "linux_home",
		pattern: "/home/[^\\\\/\\r\\n]+",
		replacement: "/home/<user>"
	}
];

const FORBIDDEN: &[&str] = &[
	"\\w", "\\W", "\\d", "\\D", "\\s", "\\S", "\\b", "\\B", "\\p", "\\P", "(?i", "(?=",
	"(?!", "(?<", "[[:"
];

struct Compiled {
	version: String,
	rules: Vec<(&'static Rule, Regex)>
}

fn rule_problem(rule: &Rule) -> Option<String> {
	if let Some(token) = FORBIDDEN
		.iter()
		.find(|token| rule.pattern.contains(**token))
	{
		return Some(format!("rule {} uses {token}", rule.id));
	}
	if rule.replacement.contains('$') {
		return Some(format!(
			"rule {} has a capture reference in its replacement",
			rule.id
		));
	}
	Regex::new(rule.pattern)
		.err()
		.map(|error| format!("rule {} doesn't compile: {error}", rule.id))
}

static COMPILED: LazyLock<Result<Compiled, String>> = LazyLock::new(|| {
	let mut hasher = Sha256::new();
	let mut rules = Vec::with_capacity(RULES.len());
	for rule in RULES {
		if let Some(problem) = rule_problem(rule) {
			return Err(problem);
		}
		hasher.update(rule.id.as_bytes());
		hasher.update([0]);
		hasher.update(rule.pattern.as_bytes());
		hasher.update([0]);
		hasher.update(rule.replacement.as_bytes());
		hasher.update([0]);
		let regex = Regex::new(rule.pattern).map_err(|error| error.to_string())?;
		rules.push((rule, regex));
	}
	let digest = hasher.finalize();
	let version = digest
		.iter()
		.take(6)
		.map(|byte| format!("{byte:02x}"))
		.collect();
	Ok(Compiled { version, rules })
});

pub(super) fn check_rules() -> Result<(), String> {
	COMPILED.as_ref().map(|_| ()).map_err(Clone::clone)
}

pub(super) fn version() -> &'static str {
	COMPILED
		.as_ref()
		.map_or("", |compiled| compiled.version.as_str())
}

pub(super) fn redact(text: &str) -> String {
	let Ok(compiled) = COMPILED.as_ref() else {
		return String::new();
	};
	let mut text = text.to_owned();
	for (rule, regex) in &compiled.rules {
		if regex.is_match(&text) {
			text = regex
				.replace_all(&text, NoExpand(rule.replacement))
				.into_owned();
		}
	}
	text
}

pub(super) async fn redact_file(text: String) -> SupportResult<String> {
	spawn_blocking(move || redact(&text))
		.await
		.map_err(|error| SupportError::internal(error.to_string()))
}

#[derive(Debug, Serialize, JsonSchema)]
struct RuleView {
	id: &'static str,
	pattern: &'static str,
	replacement: &'static str
}

#[derive(Debug, Serialize, JsonSchema)]
struct RuleSet {
	version: &'static str,
	rules: Vec<RuleView>
}

fn rules_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportRedactionRules")
		.summary("The log redaction rules clients apply before upload")
		.description(
			"Apply the rules in order. Replacements are literal text. Cache the set by \
			 `version` and send it as `redaction_version` with each upload."
		)
		.tag("support")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/support/redaction-rules", get_with(rules, rules_doc))
}

async fn rules() -> Json<RuleSet> {
	Json(RuleSet {
		version: version(),
		rules: RULES
			.iter()
			.map(|rule| RuleView {
				id: rule.id,
				pattern: rule.pattern,
				replacement: rule.replacement
			})
			.collect()
	})
}

#[cfg(test)]
mod tests {
	use super::{RULES, check_rules, redact, rule_problem, version};

	const CASES: &[(&str, &str, &str)] = &[
		(
			"access_token_arg",
			"java -jar game.jar --accessToken abc.def-123 --version 1.21",
			"java -jar game.jar --accessToken <redacted> --version 1.21"
		),
		(
			"uuid_arg",
			"--username Steve --uuid 069a79f444e94726a5befca90e38aaf5 --demo",
			"--username Steve --uuid <redacted> --demo"
		),
		(
			"polyplus_token",
			"POLYPLUS_TOKEN=v4.local.secret",
			"POLYPLUS_TOKEN=<redacted>"
		),
		(
			"authorization_header",
			"> authorization: Bearer abc123\nnext line",
			"> Authorization: <redacted>\nnext line"
		),
		(
			"session_id",
			"Setting user: Steve (Session ID is token:abc:def)",
			"Setting user: Steve (Session ID is <redacted>)"
		),
		(
			"jwt",
			"token=eyJhbGciOi.eyJzdWIiOi.c2lnbmF0dXJl end",
			"token=<token> end"
		),
		(
			"email",
			"contact steve.mc+test@example.co.uk now",
			"contact <email> now"
		),
		(
			"ipv6_full",
			"from 2001:0db8:85a3:0000:0000:8a2e:0370:7334 ok",
			"from <ip> ok"
		),
		(
			"ipv6_compressed",
			"bound to fe80::1ff:fe23:4567 port",
			"bound to <ip> port"
		),
		(
			"ipv6_leading",
			"listening on [::1]:25565",
			"listening on [<ip>]:25565"
		),
		(
			"ipv6_leading",
			"mapped ::ffff:c000:201 here",
			"mapped <ip> here"
		),
		(
			"ipv6_leading",
			"mapped ::ffff:192.0.2.1 here",
			"mapped <ip> here"
		),
		("ipv6_leading", "peer ::abcd here", "peer <ip> here"),
		("ipv6_leading", "peer [::1ff]:25565", "peer [<ip>]:25565"),
		(
			"ipv4",
			"Connecting to 192.168.1.20, 25565",
			"Connecting to <ip>, 25565"
		),
		(
			"windows_home",
			"at C:\\Users\\Jane Doe\\AppData\\Roaming\\.minecraft",
			"at C:\\Users\\<user>\\AppData\\Roaming\\.minecraft"
		),
		(
			"windows_home_slash",
			"file:/D:/users/jane/curseforge/instance",
			"file:/C:/Users/<user>/curseforge/instance"
		),
		(
			"mac_home",
			"/Users/jane/Library/Application Support/minecraft",
			"/Users/<user>/Library/Application Support/minecraft"
		),
		(
			"linux_home",
			"/home/jane/.minecraft/logs",
			"/home/<user>/.minecraft/logs"
		)
	];

	#[test]
	fn every_rule_is_portable_and_compiles() {
		assert_eq!(check_rules(), Ok(()));
		for rule in RULES {
			assert_eq!(rule_problem(rule), None, "{}", rule.id);
		}
		assert_eq!(version().len(), 12);
	}

	#[test]
	fn every_rule_has_a_case() {
		for rule in RULES {
			assert!(
				CASES.iter().any(|(id, ..)| *id == rule.id),
				"no case for {}",
				rule.id
			);
		}
	}

	#[test]
	fn cases_redact_as_expected() {
		for (id, raw, expected) in CASES {
			assert_eq!(redact(raw), *expected, "{id}");
		}
	}

	#[test]
	fn timestamps_and_versions_survive() {
		let line = "[12:34:56] [main/INFO]: Loading Minecraft 1.21.11 with Fabric 0.17.2";
		assert_eq!(redact(line), line);
		let paths = "calls Foo::bar and Item::get";
		assert_eq!(redact(paths), paths);
	}

	#[test]
	fn forbidden_tokens_are_caught() {
		let rule = super::Rule {
			id: "bad",
			pattern: "\\d+",
			replacement: "$1"
		};
		assert!(rule_problem(&rule).is_some());
	}
}
