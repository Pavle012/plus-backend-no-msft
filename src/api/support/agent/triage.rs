use std::collections::{HashMap, HashSet};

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
	QueryTrait,
	sea_query::Expr
};
use serde::Serialize;
use uuid::Uuid;

use crate::{
	api::support::{SupportResult, mclogs, settings::SupportAgentSettings},
	utils::encryption::MessageCipher
};

const LONGEST_WAIT: TimeDelta = TimeDelta::minutes(1);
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
	pub(in crate::api) first_contact_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) last_contact_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) last_complete: bool,
	pub(in crate::api) importing_until: Option<DateTime<FixedOffset>>
}

impl Waiting {
	pub(in crate::api) fn ready_at(
		&self,
		agent: &SupportAgentSettings
	) -> Option<DateTime<FixedOffset>> {
		if self.whisper {
			return None;
		}
		let last = self.last_contact_at?;
		let ready = if self.last_complete {
			last
		} else {
			// Each message restarts the window, so "hello?" would keep pushing the
			// answer back without a limit from the first one.
			let window = quiet_window(agent);
			let limit = self
				.first_contact_at
				.map_or(last, |first| first + window.max(LONGEST_WAIT));
			(last + window).min(limit.max(last))
		};
		Some(self.importing_until.map_or(ready, |until| ready.max(until)))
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
	let mut linked = Vec::new();
	for row in rows {
		if row.to_agent {
			found.whisper = true;
			found.needs_turn = true;
			continue;
		}
		let text = cipher.decrypt(&row.content)?;
		let attached = files.get(&row.id).copied().unwrap_or(0);
		let names: Vec<String> =
			mclogs::ids(&text).iter().map(|id| mclogs::file_name(id)).collect();
		if !names.is_empty() {
			linked.push((row.created_at, names));
		}
		if found.last_contact_at.is_none_or(|last| row.created_at >= last) {
			found.last_contact_at = Some(row.created_at);
			found.last_complete = complete(&text, attached);
		}
		if triage(&text, attached) != Triage::Ack {
			found.needs_turn = true;
			found.first_contact_at = Some(
				found
					.first_contact_at
					.map_or(row.created_at, |first| first.min(row.created_at))
			);
		}
	}
	found.importing_until = importing_until(db, ticket_id, linked).await?;
	Ok(found)
}

/// mclo.gs links are imported after the message lands, so a turn waits for the
/// logs, but never past the import deadline.
async fn importing_until(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	linked: Vec<(DateTime<FixedOffset>, Vec<String>)>
) -> SupportResult<Option<DateTime<FixedOffset>>> {
	if linked.is_empty() {
		return Ok(None);
	}
	let names: Vec<&String> = linked.iter().flat_map(|(_, names)| names).collect();
	let messages = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.into_query();
	let imported: HashSet<String> = SupportAttachments::find()
		.select_only()
		.column(support_attachments::Column::FileName)
		.filter(support_attachments::Column::MessageId.in_subquery(messages))
		.filter(support_attachments::Column::FileName.is_in(names))
		.into_tuple::<String>()
		.all(db)
		.await?
		.into_iter()
		.collect();
	let per_link = TimeDelta::from_std(mclogs::IMPORT_PER_LINK).unwrap_or(LONGEST_WAIT);
	Ok(linked
		.into_iter()
		.filter_map(|(sent, names)| {
			let missing = names.iter().filter(|name| !imported.contains(*name)).count();
			(missing > 0).then(|| sent + per_link * i32::try_from(missing).unwrap_or(i32::MAX))
		})
		.max())
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, TimeDelta};

	use super::{Triage, Waiting, triage};
	use crate::api::support::settings::SupportAgentSettings;

	#[test]
	fn repeated_messages_cannot_push_the_answer_back_forever() {
		let first = DateTime::UNIX_EPOCH.fixed_offset();
		let ready = |window: u64, last: i64| {
			let agent = SupportAgentSettings {
				quiet_window_secs: window,
				..SupportAgentSettings::default()
			};
			let waiting = Waiting {
				needs_turn: true,
				first_contact_at: Some(first),
				last_contact_at: Some(first + TimeDelta::seconds(last)),
				..Waiting::default()
			};
			(waiting.ready_at(&agent).unwrap() - first).num_seconds()
		};
		assert_eq!(ready(30, 0), 30);
		assert_eq!(ready(30, 20), 50);
		assert_eq!(ready(30, 50), 60);
		assert_eq!(ready(180, 170), 180);
		assert_eq!(ready(180, 200), 200);
	}

	#[test]
	fn a_turn_waits_for_linked_logs_to_import() {
		let sent = DateTime::UNIX_EPOCH.fixed_offset();
		let agent = SupportAgentSettings::default();
		let ready = |importing: Option<i64>| {
			let waiting = Waiting {
				needs_turn: true,
				first_contact_at: Some(sent),
				last_contact_at: Some(sent),
				last_complete: true,
				importing_until: importing.map(|secs| sent + TimeDelta::seconds(secs)),
				..Waiting::default()
			};
			(waiting.ready_at(&agent).unwrap() - sent).num_seconds()
		};
		assert_eq!(ready(None), 0);
		assert_eq!(ready(Some(35)), 35);
		assert_eq!(ready(Some(-5)), 0);
	}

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
