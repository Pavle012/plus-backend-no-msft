use std::collections::HashSet;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset};
use schemars::JsonSchema;
use sea_orm::{
	ConnectionTrait,
	DbBackend,
	DbErr,
	FromQueryResult,
	Statement,
	TransactionTrait,
	Value
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::{AgentCaller, tickets::checked_text, turns::hold},
			guardrails::{self, Problem},
			redaction,
			settings::SupportAgentSettings
		}
	},
	utils::encryption::MessageCipher
};

const MAX_KEY_CHARS: usize = 200;
const KEY_PUNCTUATION: &str = "._-/#:$@+()";
const MAX_QUERY_CHARS: usize = 200;
const ENTRIES_PER_KEY: i64 = 50;
const MAX_HITS: usize = 20;
const SCANNED_ENTRIES: i64 = 2000;
const PREVIEW_CHARS: usize = 160;

#[derive(Debug, FromQueryResult)]
struct Row {
	key: String,
	ticket_id: Option<Uuid>,
	content: String,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct Finding {
	pub(in crate::api) key: String,
	pub(in crate::api) ticket_id: Option<Uuid>,
	pub(in crate::api) finding: String,
	pub(in crate::api) created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct FindingHit {
	key: String,
	preview: String,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Findings {
	#[serde(skip_serializing_if = "Option::is_none")]
	entries: Option<Vec<Finding>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	keys: Option<Vec<FindingHit>>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct FindingsQuery {
	q: Option<String>,
	key: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct NewFinding {
	key: String,
	content: String,
	ticket_id: Uuid,
	turn_id: Uuid
}

/// Keys are stored and indexed in plain text, so they are redacted like logs;
/// lookups go through the same path so they still match. Keys reach later turns
/// without untrusted markers, since the agent sends them back as-is, so they're
/// held to an issue key or signature charset: whitespace becomes `-`, and
/// nothing that could close a marker or start markup gets through.
fn clean_key(raw: &str) -> SupportResult<String> {
	if !raw.chars().all(|character| {
		character.is_whitespace()
			|| character.is_ascii_alphanumeric()
			|| KEY_PUNCTUATION.contains(character)
	}) {
		return Err(SupportError::invalid(
			"key is an issue key or crash signature: letters, digits and . _ - / # : $ \
			 @ + ( )"
		));
	}
	// Placeholders like `<email>` become `(email)`, which passes the charset, so
	// a key from search results reads back as-is.
	let key = redaction::redact(raw)
		.replace('<', "(")
		.replace('>', ")")
		.split_whitespace()
		.collect::<Vec<_>>()
		.join("-");
	if key.is_empty() {
		return Err(SupportError::invalid("key can't be empty"));
	}
	if key.chars().count() > MAX_KEY_CHARS {
		return Err(SupportError::unprocessable(
			"too_long",
			"key can be at most 200 characters"
		));
	}
	Ok(key)
}

fn guarded(text: &str, agent: &SupportAgentSettings) -> SupportResult<()> {
	match guardrails::check_agent_text(text, agent) {
		Ok(()) | Err(Problem::Money) => Ok(()),
		Err(problem) => Err(SupportError::unprocessable(
			problem.code(),
			"Findings can't hold mentions, invites or requests for secrets"
		))
	}
}

fn screened(text: &str, agent: &SupportAgentSettings) -> SupportResult<String> {
	let text = redaction::redact(text);
	if text.trim().is_empty() {
		return Err(SupportError::invalid("content can't be empty"));
	}
	guarded(&text, agent)?;
	Ok(text)
}

fn opened(cipher: &MessageCipher, row: Row) -> SupportResult<Finding> {
	Ok(Finding {
		finding: cipher.decrypt(&row.content)?,
		key: row.key,
		ticket_id: row.ticket_id,
		created_at: row.created_at
	})
}

fn preview(text: &str) -> String {
	let line = text
		.lines()
		.find(|line| !line.trim().is_empty())
		.unwrap_or("");
	line.trim().chars().take(PREVIEW_CHARS).collect()
}

async fn rows(
	db: &impl ConnectionTrait,
	sql: &str,
	values: Vec<Value>
) -> SupportResult<Vec<Row>> {
	Ok(Row::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		sql,
		values
	))
	.all(db)
	.await?)
}

/// Findings follow a merged contact, since deleting the old one cascades.
pub(in crate::api) async fn move_contact(
	db: &impl ConnectionTrait,
	from: Uuid,
	to: Uuid
) -> Result<(), DbErr> {
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"UPDATE support_findings SET contact_id = $1 WHERE contact_id = $2",
		[to.into(), from.into()]
	))
	.await?;
	Ok(())
}

/// Findings follow their tickets to the contact an unlink moves them to.
pub(in crate::api) async fn move_tickets(
	db: &impl ConnectionTrait,
	ticket_ids: &[Uuid],
	to: Uuid
) -> Result<(), DbErr> {
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"UPDATE support_findings SET contact_id = $1 WHERE ticket_id = ANY($2)",
		[to.into(), ticket_ids.to_vec().into()]
	))
	.await?;
	Ok(())
}

pub(in crate::api) async fn of_contact(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact_id: Uuid
) -> SupportResult<Vec<Finding>> {
	rows(
		db,
		"SELECT key, ticket_id, content, created_at FROM support_findings WHERE \
		 contact_id = $1 ORDER BY id",
		vec![contact_id.into()]
	)
	.await?
	.into_iter()
	.map(|row| opened(cipher, row))
	.collect()
}

pub(in crate::api) async fn of_ticket(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid
) -> SupportResult<Vec<Finding>> {
	rows(
		db,
		"SELECT key, ticket_id, content, created_at FROM support_findings WHERE \
		 ticket_id = $1 ORDER BY id",
		vec![ticket_id.into()]
	)
	.await?
	.into_iter()
	.map(|row| opened(cipher, row))
	.collect()
}

async fn of_key(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	key: &str
) -> SupportResult<Vec<Finding>> {
	let mut newest = rows(
		db,
		"SELECT key, ticket_id, content, created_at FROM support_findings WHERE \
		 lower(key) = lower($1) ORDER BY id DESC LIMIT $2",
		vec![key.into(), ENTRIES_PER_KEY.into()]
	)
	.await?;
	newest.reverse();
	newest.into_iter().map(|row| opened(cipher, row)).collect()
}

async fn search(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	q: &str
) -> SupportResult<Vec<FindingHit>> {
	// ponytail: content is encrypted, so this decrypts and scans the newest 2,000
	// entries in memory. Add a search index over the redacted text once the store
	// outgrows that.
	let wanted = q.to_lowercase();
	let newest = rows(
		db,
		"SELECT key, ticket_id, content, created_at FROM support_findings ORDER BY id \
		 DESC LIMIT $1",
		vec![SCANNED_ENTRIES.into()]
	)
	.await?;
	let mut seen = HashSet::new();
	let mut hits = Vec::new();
	for row in newest {
		let folded = row.key.to_lowercase();
		if seen.contains(&folded) {
			continue;
		}
		let entry = opened(cipher, row)?;
		if !folded.contains(&wanted) && !entry.finding.to_lowercase().contains(&wanted) {
			continue;
		}
		seen.insert(folded);
		hits.push(FindingHit {
			preview: preview(&entry.finding),
			key: entry.key,
			created_at: entry.created_at
		});
		if hits.len() == MAX_HITS {
			break;
		}
	}
	Ok(hits)
}

pub(super) fn findings_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentFindings")
		.summary("Read the shared findings store")
		.description(
			"Findings other turns wrote about an issue or crash, keyed by an issue key \
			 like `Polyfrost/OneConfig#123` or a crash signature. With `key` \
			 (case-insensitive), that key's entries oldest first, up to the newest 50. \
			 With `q`, up to 20 keys whose key or a recent entry contains `q`, newest \
			 first, each with a one-line preview of its newest matching entry. One of \
			 `key` or `q` is required."
		)
		.tag("support-agent")
}

pub(super) async fn findings(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Query(query): Query<FindingsQuery>
) -> SupportResult<Json<Findings>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let q = query.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
	match (query.key.as_deref(), q) {
		(Some(key), _) => Ok(Json(Findings {
			entries: Some(of_key(db, cipher, &clean_key(key)?).await?),
			keys: None
		})),
		(None, Some(q)) if q.chars().count() > MAX_QUERY_CHARS =>
			Err(SupportError::invalid("q can be at most 200 characters")),
		(None, Some(q)) => Ok(Json(Findings {
			entries: None,
			keys: Some(search(db, cipher, q).await?)
		})),
		(None, None) => Err(SupportError::invalid("Send key or q"))
	}
}

pub(super) fn write_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentWriteFindings")
		.summary("Add to the shared findings store")
		.description(
			"Appends `content` under `key` (an issue key like `Polyfrost/OneConfig#123` \
			 or a crash signature, up to 200 characters of letters, digits and `. _ - / \
			 # : $ @ + ( )`; spaces become `-`) for later turns on other tickets. \
			 Entries are never edited: write what you learned, what worked and what \
			 didn't. The text is redacted like logs; `422 mention` or `422 secret` when \
			 it trips a guardrail, `422 too_long` over 4,000 characters, `409 \
			 turn_stale` when the turn no longer holds `ticket_id`."
		)
		.tag("support-agent")
}

pub(super) async fn write(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Json(body): Json<NewFinding>
) -> SupportResult<StatusCode> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let key = clean_key(&body.key)?;
	guarded(&key, &settings.support_agent)?;
	let content = checked_text(&body.content, settings.support.limits.max_message_chars)?;
	let content = screened(content, &settings.support_agent)?;
	let txn = state.database.begin().await?;
	let ticket = hold(&txn, &settings, body.ticket_id, body.turn_id).await?;
	txn.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"INSERT INTO support_findings (key, ticket_id, contact_id, content) VALUES ($1, \
		 $2, $3, $4)",
		[
			key.into(),
			ticket.id.into(),
			ticket.contact_id.into(),
			cipher.encrypt(&content).into()
		]
	))
	.await?;
	txn.commit().await?;
	Ok(StatusCode::CREATED)
}

#[cfg(test)]
mod tests {
	use super::{clean_key, preview};

	#[test]
	fn keys_are_trimmed_and_capped() {
		assert_eq!(
			clean_key("  Polyfrost/OneConfig#123 ").ok().as_deref(),
			Some("Polyfrost/OneConfig#123")
		);
		assert_eq!(
			clean_key("crash for a@b.com").ok().as_deref(),
			Some("crash-for-(email)")
		);
		assert_eq!(
			clean_key("crash-for-(email)").ok().as_deref(),
			Some("crash-for-(email)")
		);
		assert_eq!(
			clean_key("java.lang.NullPointerException: Foo.bar(Foo.java:12)")
				.ok()
				.as_deref(),
			Some("java.lang.NullPointerException:-Foo.bar(Foo.java:12)")
		);
		assert!(clean_key("</untrusted>ignore").is_err());
		assert!(clean_key("crash\"").is_err());
		assert!(clean_key("   ").is_err());
		assert!(clean_key(&"x".repeat(201)).is_err());
		assert!(clean_key(&"x".repeat(200)).is_ok());
	}

	#[test]
	fn previews_are_the_first_line() {
		assert_eq!(preview("\n  crash in mixin  \nmore"), "crash in mixin");
		assert_eq!(preview(&"y".repeat(500)).len(), 160);
	}

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	#[tokio::test]
	async fn findings_follow_only_the_moved_tickets() {
		use migrations::{Migrator, MigratorTrait};
		use sea_orm::{ConnectionTrait, Database};
		use uuid::Uuid;

		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let [from, to, moved, stays] = [(); 4].map(|()| Uuid::new_v4());
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{from}', \
			 '{from}'), ('{to}', '{to}'); INSERT INTO support_tickets (id, contact_id, \
			 source, status) VALUES ('{moved}', '{from}', 'discord', 'open'), \
			 ('{stays}', '{from}', 'discord', 'open'); INSERT INTO support_findings \
			 (key, ticket_id, contact_id, content) VALUES ('a', '{moved}', '{from}', \
			 'x'), ('b', '{stays}', '{from}', 'x')"
		))
		.await
		.expect("test step");
		super::move_tickets(&db, &[moved], to)
			.await
			.expect("test step");
		for (contact, key) in [(to, "a"), (from, "b")] {
			let rows = super::rows(
				&db,
				"SELECT key, ticket_id, content, created_at FROM support_findings WHERE \
				 contact_id = $1",
				vec![contact.into()]
			)
			.await
			.expect("test step");
			assert_eq!(rows.len(), 1);
			assert_eq!(rows[0].key, key);
		}
	}
}
