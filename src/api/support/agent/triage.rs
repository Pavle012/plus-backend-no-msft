use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, TimeDelta};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportAuthorKind,
	support_agent_turns,
	support_attachments,
	support_messages
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	sea_query::Expr
};
use serde::Serialize;
use uuid::Uuid;

use crate::{
	api::support::{SupportResult, settings::SupportAgentSettings},
	utils::encryption::MessageCipher
};

const SHORT_CHARS: usize = 20;
const COMPLETE_WORDS: usize = 12;
const LOG_LINES: usize = 6;
const LOG_SIGNS: &[&str] = &[
	"exception",
	"caused by",
	"stacktrace",
	"crash report",
	"\tat ",
	"[main/",
	"[render thread/",
	"[server thread/",
	"/error]",
	"/warn]"
];
const RUN_WORDS: &[&str] = &[
	"fixed", "fix", "still", "crash", "crashes", "crashed", "crashing", "error",
	"errors", "broken", "broke", "again", "bug", "help"
];
const ACK_WORDS: &[&str] = &[
	"thanks",
	"thank",
	"you",
	"u",
	"ty",
	"tysm",
	"thx",
	"tx",
	"ok",
	"okay",
	"okey",
	"k",
	"kk",
	"cool",
	"nice",
	"great",
	"alright",
	"np",
	"perfect",
	"awesome",
	"got",
	"it",
	"sure",
	"danke",
	"merci",
	"gracias",
	"obrigado",
	"obrigada",
	"dzięki",
	"dziękuję",
	"dzieki",
	"dziekuje",
	"teşekkürler",
	"tesekkurler",
	"sağol",
	"sagol",
	"спасибо",
	"ок"
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum Triage {
	Ack,
	Run,
	Classify
}

fn has_link(text: &str) -> bool {
	let lower = text.to_lowercase();
	if lower.contains("://") || lower.contains("www.") {
		return true;
	}
	lower.split_whitespace().any(|token| {
		let token = token.trim_matches(|c: char| !c.is_alphanumeric());
		token.split_once('.').is_some_and(|(head, tail)| {
			let tld: String = tail.chars().take_while(|c| c.is_alphabetic()).collect();
			!head.is_empty() && tld.chars().count() >= 2
		})
	})
}

fn words(text: &str) -> Vec<String> {
	text.to_lowercase()
		.replace('\u{2019}', "'")
		.split(|c: char| !(c.is_alphanumeric() || c == '\''))
		.filter(|word| !word.is_empty())
		.map(str::to_owned)
		.collect()
}

pub(in crate::api) fn triage(content: &str, attachments: usize) -> Triage {
	let content = content.trim();
	if attachments > 0 || content.contains('?') || has_link(content) {
		return Triage::Run;
	}
	let words = words(content);
	if words.iter().any(|word| RUN_WORDS.contains(&word.as_str())) {
		return Triage::Run;
	}
	if content.chars().count() > SHORT_CHARS {
		return Triage::Run;
	}
	if words.iter().all(|word| ACK_WORDS.contains(&word.as_str())) {
		return Triage::Ack;
	}
	Triage::Classify
}

pub(in crate::api) fn complete(content: &str, attachments: usize) -> bool {
	let content = content.trim();
	let lower = content.to_lowercase();
	attachments > 0
		|| content.contains(['?', '\u{ff1f}'])
		|| has_link(content)
		|| content.lines().count() >= LOG_LINES
		|| LOG_SIGNS.iter().any(|sign| lower.contains(sign))
		|| words(content).len() > COMPLETE_WORDS
}

pub(in crate::api) fn quiet_window(agent: &SupportAgentSettings) -> TimeDelta {
	i64::try_from(agent.quiet_window_secs)
		.ok()
		.and_then(TimeDelta::try_seconds)
		.unwrap_or(TimeDelta::seconds(30))
}

pub(in crate::api) fn wait_after(
	agent: &SupportAgentSettings,
	content: &str,
	attachments: usize
) -> TimeDelta {
	if complete(content, attachments) {
		TimeDelta::zero()
	} else {
		quiet_window(agent)
	}
}

pub(in crate::api) async fn covered_since(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> SupportResult<Option<DateTime<FixedOffset>>> {
	let last: Option<Option<DateTime<FixedOffset>>> = SupportAgentTurns::find()
		.select_only()
		.column_as(Expr::cust("MAX(started_at)"), "covered")
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.filter(support_agent_turns::Column::EndedAt.is_not_null())
		.filter(Expr::cust("outcome IS DISTINCT FROM 'error'"))
		.into_tuple()
		.one(db)
		.await?;
	Ok(last.flatten())
}

pub(in crate::api) async fn attachment_counts(
	db: &impl ConnectionTrait,
	ids: Vec<i64>
) -> SupportResult<HashMap<i64, usize>> {
	let mut counts = HashMap::new();
	if ids.is_empty() {
		return Ok(counts);
	}
	let rows: Vec<i64> = SupportAttachments::find()
		.select_only()
		.column(support_attachments::Column::MessageId)
		.filter(support_attachments::Column::MessageId.is_in(ids))
		.into_tuple()
		.all(db)
		.await?;
	for id in rows {
		*counts.entry(id).or_default() += 1;
	}
	Ok(counts)
}

#[derive(Debug, Default, Clone, Copy)]
pub(in crate::api) struct Waiting {
	pub(in crate::api) needs_turn: bool,
	pub(in crate::api) whisper: bool,
	pub(in crate::api) last_contact_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) last_complete: bool
}

impl Waiting {
	pub(in crate::api) fn ready_at(
		&self,
		agent: &SupportAgentSettings
	) -> Option<DateTime<FixedOffset>> {
		if self.whisper {
			return None;
		}
		self.last_contact_at.map(|at| {
			if self.last_complete {
				at
			} else {
				at + quiet_window(agent)
			}
		})
	}
}

pub(in crate::api) async fn waiting(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	agent_owned: bool
) -> SupportResult<Waiting> {
	let mut select = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::AwaitingChoice.eq(false));
	if let Some(since) = covered_since(db, ticket_id).await? {
		select = select.filter(support_messages::Column::CreatedAt.gt(since));
	}
	let rows: Vec<support_messages::Model> = select
		.all(db)
		.await?
		.into_iter()
		.filter(|row| {
			(row.to_agent && agent_owned)
				|| (row.author_kind == SupportAuthorKind::Contact && !row.internal)
		})
		.collect();
	let files = attachment_counts(db, rows.iter().map(|row| row.id).collect()).await?;
	let mut found = Waiting::default();
	for row in rows {
		if row.to_agent {
			found.whisper = true;
			found.needs_turn = true;
			continue;
		}
		let text = cipher.decrypt(&row.content)?;
		let attached = files.get(&row.id).copied().unwrap_or(0);
		if found.last_contact_at.is_none_or(|last| row.created_at >= last) {
			found.last_contact_at = Some(row.created_at);
			found.last_complete = complete(&text, attached);
		}
		if triage(&text, attached) != Triage::Ack {
			found.needs_turn = true;
		}
	}
	Ok(found)
}

#[cfg(test)]
mod tests {
	use super::{Triage, triage};

	#[test]
	fn plain_thanks_is_an_acknowledgement() {
		assert_eq!(triage("thanks!", 0), Triage::Ack);
		assert_eq!(triage("ok ty", 0), Triage::Ack);
		assert_eq!(triage("👍", 0), Triage::Ack);
		assert_eq!(triage("Danke", 0), Triage::Ack);
	}

	#[test]
	fn files_links_questions_and_keywords_always_run() {
		assert_eq!(triage("thanks", 1), Triage::Run);
		assert_eq!(triage("ok?", 0), Triage::Run);
		assert_eq!(triage("mclo.gs/abc", 0), Triage::Run);
		assert_eq!(triage("still", 0), Triage::Run);
		assert_eq!(triage("thanks, fixed", 0), Triage::Run);
		assert_eq!(triage("ok it crashed again", 0), Triage::Run);
		assert_eq!(
			triage("it happens every time I join a server", 0),
			Triage::Run
		);
	}

	#[test]
	fn short_messages_the_rule_cannot_place_go_to_the_classifier() {
		assert_eq!(triage("fabric", 0), Triage::Classify);
		assert_eq!(triage("1.21.1", 0), Triage::Classify);
		assert_eq!(triage("yes", 0), Triage::Classify);
	}
}
