use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{issue_guess_runs, prelude::*, support_agent_usage};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	Set,
	Statement,
	Value as SqlValue
};
use serde_json::{Value, json};
use tokio::time::{MissedTickBehavior, interval};
use uuid::Uuid;

use super::{
	haiku::{
		BatchState,
		CallError,
		Guess,
		IssueText,
		MAX_TICKETS,
		Outcome,
		PROMPT_VERSION,
		Prepared,
		Reply,
		TicketText,
		Usage,
		guess_of,
		params
	},
	settings::AiSettings,
	store::{refresh_search, write_event}
};
use crate::api::{
	ApiState,
	support::{
		agent::pacing::{self, Pick},
		alerts,
		contacts,
		screening::filter,
		staff::views::open_json
	}
};

const QUEUE_NOW_SQL: &str = concat!(
	"INSERT INTO issue_guess_queue (issue_id, due_at, reason, attempts, updated_at) ",
	"VALUES ($1, now(), $2, 0, now()) ON CONFLICT (issue_id) DO UPDATE SET ",
	"due_at = LEAST(COALESCE(issue_guess_queue.due_at, now()), now()), ",
	"reason = EXCLUDED.reason, attempts = 0, updated_at = now()"
);
const QUEUE_LATER_SQL: &str = concat!(
	"INSERT INTO issue_guess_queue (issue_id, due_at, reason, attempts, updated_at) ",
	"VALUES ($1, now() + make_interval(mins => $3), $2, 0, now()) ",
	"ON CONFLICT (issue_id) DO UPDATE SET due_at = EXCLUDED.due_at, ",
	"reason = EXCLUDED.reason, attempts = 0, updated_at = now()"
);
const NEW_LINKS_SQL: &str = concat!(
	"SELECT DISTINCT g.id FROM github_issues g ",
	"JOIN support_ticket_issues l ON l.issue_id = g.support_issue_id ",
	"WHERE g.gone_at IS NULL AND g.state = 'open' AND l.created_at > $1 ",
	"UNION SELECT g.id FROM (",
	incident_issues!(),
	") x JOIN github_issues g ON g.id = x.issue_id ",
	"JOIN support_tickets k ON k.incident_id = x.incident_id ",
	"WHERE g.gone_at IS NULL AND g.state = 'open' AND (k.created_at > $1 ",
	"OR EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = k.id ",
	"AND e.kind = 'incident' AND e.data->>'action' = 'join' ",
	"AND e.data->>'incident_id' = k.incident_id::text AND e.created_at > $1))"
);
const INCIDENT_URL_SQL: &str = concat!(
	"SELECT DISTINCT g.id FROM support_incidents i JOIN (github_issues g ",
	"JOIN github_repos r ON r.id = g.repo_id) ON ",
	incident_url_matches!(),
	" WHERE i.id = $1 AND g.gone_at IS NULL AND g.state = 'open' ",
	"AND EXISTS (SELECT 1 FROM support_tickets k WHERE k.incident_id = i.id)"
);
const QUEUE_TICKETS_SQL: &str = concat!(
	"INSERT INTO issue_guess_queue (issue_id, due_at, reason, attempts, updated_at) ",
	"SELECT id, now(), 'ticket', 0, now() FROM unnest($1::uuid[]) AS id ",
	"ON CONFLICT (issue_id) DO UPDATE SET due_at = LEAST(",
	"COALESCE(issue_guess_queue.due_at, 'infinity'), GREATEST(now(), ",
	"COALESCE(issue_guess_queue.ticket_guess_at + make_interval(hours => $2), now()))), ",
	"reason = CASE WHEN issue_guess_queue.due_at IS NULL THEN 'ticket' ",
	"ELSE issue_guess_queue.reason END, ",
	"attempts = CASE WHEN issue_guess_queue.due_at IS NULL THEN 0 ",
	"ELSE issue_guess_queue.attempts END, updated_at = now()"
);
const DROP_CLOSED_SQL: &str = concat!(
	"UPDATE issue_guess_queue q SET due_at = NULL, updated_at = now() ",
	"FROM github_issues g WHERE g.id = q.issue_id AND q.due_at IS NOT NULL ",
	"AND q.run_id IS NULL AND (g.state <> 'open' OR g.gone_at IS NOT NULL)"
);
const RELEASE_ORPHANS_SQL: &str = concat!(
	"UPDATE issue_guess_queue q SET run_id = NULL, input_hash = NULL, ",
	"due_at = COALESCE(q.due_at, now()), updated_at = now() WHERE q.run_id IS NOT NULL ",
	"AND NOT EXISTS (SELECT 1 FROM issue_guess_runs r WHERE r.id = q.run_id ",
	"AND r.status = 'submitted')"
);
const USED_TODAY_SQL: &str = concat!(
	"SELECT COALESCE(SUM(requests - retries), 0)::bigint AS used FROM issue_guess_runs ",
	"WHERE created_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'"
);
const CLAIM_SQL: &str = concat!(
	"WITH picked AS (SELECT q.issue_id FROM issue_guess_queue q ",
	"JOIN github_issues g ON g.id = q.issue_id WHERE q.due_at <= now() ",
	"AND q.run_id IS NULL AND g.state = 'open' AND g.gone_at IS NULL ",
	"AND (q.attempts > 0) = $2 ORDER BY q.due_at LIMIT $3 FOR UPDATE OF q SKIP LOCKED) ",
	"UPDATE issue_guess_queue q SET run_id = $1, due_at = NULL, ",
	"ticket_guess_at = CASE WHEN q.reason = 'ticket' THEN now() ELSE q.ticket_guess_at \
	 END, ",
	"updated_at = now() FROM picked WHERE q.issue_id = picked.issue_id ",
	"RETURNING q.issue_id, q.reason, q.attempts"
);
const STORED_HASH_SQL: &str = concat!(
	"SELECT input_hash FROM issue_ai_guesses WHERE issue_id = $1 ",
	"AND status IN ('ok', 'screened')"
);
const ISSUE_SQL: &str =
	"SELECT title, body, labels FROM github_issues WHERE id = $1 AND gone_at IS NULL";
const TICKETS_SQL: &str = concat!(
	"WITH linked AS (SELECT l.ticket_id FROM github_issues g ",
	"JOIN support_ticket_issues l ON l.issue_id = g.support_issue_id WHERE g.id = $1 ",
	"UNION SELECT k.id FROM github_issues g JOIN github_repos r ON r.id = g.repo_id ",
	"JOIN support_incidents i ON ",
	incident_url_matches!(),
	" JOIN support_tickets k ON k.incident_id = i.id WHERE g.id = $1) ",
	"SELECT k.category, k.subject, k.log_summary, k.contact_id FROM linked x ",
	"JOIN support_tickets k ON k.id = x.ticket_id ORDER BY k.created_at DESC, k.id \
	 LIMIT $2"
);
const DONE_SQL: &str = concat!(
	"UPDATE issue_guess_queue SET run_id = NULL, input_hash = NULL, attempts = 0, ",
	"updated_at = now() WHERE issue_id = $1"
);
const RELEASE_SQL: &str = concat!(
	"UPDATE issue_guess_queue SET run_id = NULL, input_hash = NULL, ",
	"due_at = COALESCE(due_at, now()), updated_at = now() WHERE issue_id = ANY($1)"
);
const FAIL_SQL: &str = concat!(
	"UPDATE issue_guess_queue SET run_id = NULL, input_hash = NULL, attempts = attempts \
	 + 1, ",
	"due_at = CASE WHEN due_at IS NOT NULL THEN due_at WHEN attempts >= $2 THEN NULL ",
	"ELSE now() + make_interval(mins => $3 * power(3, attempts)::int) END, ",
	"updated_at = now() WHERE issue_id = $1 RETURNING due_at"
);
const SET_HASH_SQL: &str =
	"UPDATE issue_guess_queue SET input_hash = $2 WHERE issue_id = $1";
const IN_FLIGHT_SQL: &str =
	"SELECT issue_id, input_hash FROM issue_guess_queue WHERE run_id = $1";
const UPSERT_GUESS_SQL: &str = concat!(
	"INSERT INTO issue_ai_guesses (issue_id, status, summary, severity, \
	 data_loss_kinds, ",
	"reason, model, prompt_version, input_hash, tokens_in, tokens_out, cost_usd, \
	 created_at) ",
	"VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, now()) ",
	"ON CONFLICT (issue_id) DO UPDATE SET status = EXCLUDED.status, ",
	"summary = EXCLUDED.summary, severity = EXCLUDED.severity, ",
	"data_loss_kinds = EXCLUDED.data_loss_kinds, reason = EXCLUDED.reason, ",
	"model = EXCLUDED.model, prompt_version = EXCLUDED.prompt_version, ",
	"input_hash = EXCLUDED.input_hash, tokens_in = EXCLUDED.tokens_in, ",
	"tokens_out = EXCLUDED.tokens_out, cost_usd = EXCLUDED.cost_usd, created_at = now()"
);
const KEEP_OK_SQL: &str = " WHERE issue_ai_guesses.status <> 'ok'";

pub(super) const BACKFILL: &str = "backfill";
const TICK: Duration = Duration::from_secs(30);
const MAX_RETRIES: i16 = 3;
const BACKOFF_MINUTES: i32 = 5;
const BATCH_MAX: u64 = 500;
const LIVE_MAX: usize = 20;
const LIVE_REASONS: [&str; 2] = ["opened", "reopened"];
const STALE_BATCH: TimeDelta = TimeDelta::hours(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trigger {
	Now,
	Debounced
}

fn statement(sql: &str, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

pub(super) async fn queue(
	state: &ApiState,
	issue_id: Uuid,
	reason: &str,
	trigger: Trigger
) -> Result<(), DbErr> {
	let settings = state.settings.get();
	let statement = match trigger {
		Trigger::Now => statement(QUEUE_NOW_SQL, vec![issue_id.into(), reason.into()]),
		Trigger::Debounced => {
			let minutes = i32::try_from(settings.issue_tracker.ai.debounce_minutes)
				.unwrap_or(i32::MAX);
			statement(QUEUE_LATER_SQL, vec![
				issue_id.into(),
				reason.into(),
				minutes.into(),
			])
		}
	};
	state.database.execute(statement).await?;
	Ok(())
}

pub(super) async fn queue_tickets(
	state: &ApiState,
	since: DateTime<Utc>
) -> Result<(), DbErr> {
	queue_linked(state, NEW_LINKS_SQL, vec![since.fixed_offset().into()]).await
}

pub(super) async fn queue_incident(
	state: &ApiState,
	incident_id: Uuid
) -> Result<(), DbErr> {
	queue_linked(state, INCIDENT_URL_SQL, vec![incident_id.into()]).await
}

async fn queue_linked(
	state: &ApiState,
	sql: &str,
	values: Vec<SqlValue>
) -> Result<(), DbErr> {
	let settings = state.settings.get();
	let db = &state.database;
	let rows = db.query_all(statement(sql, values)).await?;
	let ids: Vec<Uuid> = rows
		.iter()
		.filter_map(|row| row.try_get("", "id").ok())
		.collect();
	if ids.is_empty() {
		return Ok(());
	}
	let hours =
		i32::try_from(settings.issue_tracker.ai.ticket_reguess_hours).unwrap_or(i32::MAX);
	db.execute(statement(QUEUE_TICKETS_SQL, vec![ids.into(), hours.into()]))
		.await?;
	Ok(())
}

#[derive(Debug, FromQueryResult)]
struct Claimed {
	issue_id: Uuid,
	reason: Option<String>,
	attempts: i16
}

#[derive(Debug, FromQueryResult)]
struct IssueRow {
	title: String,
	body: String,
	labels: Vec<String>
}

#[derive(Debug, FromQueryResult)]
struct TicketRow {
	category: Option<String>,
	subject: String,
	log_summary: Option<Value>,
	contact_id: Uuid
}

#[derive(Debug, FromQueryResult)]
struct InFlight {
	issue_id: Uuid,
	input_hash: Option<String>
}

struct Key {
	organization: String,
	key_ref: String,
	secret: String
}

struct Stored<'a> {
	status: &'a str,
	guess: Option<&'a Guess>,
	model: &'a str,
	hash: Option<&'a str>,
	usage: Usage,
	batch: bool
}

struct Run<'a> {
	id: Uuid,
	status: &'a str,
	issue_ids: Vec<Uuid>,
	requests: usize,
	retries: usize,
	batch_id: Option<String>,
	error: Option<String>
}

type Item = (Claimed, Prepared);

fn model_of(ai: &AiSettings, fallback: &str) -> String {
	let model = ai.model.trim();
	if model.is_empty() {
		fallback.to_owned()
	} else {
		model.to_owned()
	}
}

async fn names_of(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> Result<Vec<String>, DbErr> {
	let Some(contact) = contacts::by_id(db, contact_id).await? else {
		return Ok(Vec::new());
	};
	let mut names = vec![contact.display_name.clone()];
	names.extend(contact.discord_username.clone());
	names.extend(contact.discord_user_id.clone());
	if let Some(user_id) = contact.user_id {
		if let Some(user) = User::find_by_id(user_id).one(db).await? {
			names.extend(user.username.clone());
			names.push(user.minecraft_uuid.hyphenated().to_string());
			names.push(user.minecraft_uuid.simple().to_string());
		}
		if let Some(link) = contacts::discord_link_of(db, user_id).await? {
			names.extend(link.username);
		}
	}
	Ok(names)
}

async fn issue_text(
	state: &ApiState,
	issue_id: Uuid
) -> Result<Option<IssueText>, DbErr> {
	let db = &state.database;
	let Some(issue) =
		IssueRow::find_by_statement(statement(ISSUE_SQL, vec![issue_id.into()]))
			.one(db)
			.await?
	else {
		return Ok(None);
	};
	let limit = i64::try_from(MAX_TICKETS).unwrap_or(i64::MAX);
	let rows = TicketRow::find_by_statement(statement(TICKETS_SQL, vec![
		issue_id.into(),
		limit.into(),
	]))
	.all(db)
	.await?;
	let cipher = state.support_runtime.cipher().ok();
	let mut tickets = Vec::with_capacity(rows.len());
	for row in rows {
		let summary = match cipher {
			Some(cipher) => open_json(cipher, row.log_summary).ok().flatten(),
			None => row.log_summary
		};
		tickets.push(TicketText::from_parts(
			row.category,
			row.subject,
			summary.as_ref().filter(|summary| summary.is_object()),
			names_of(db, row.contact_id).await?
		));
	}
	Ok(Some(IssueText {
		title: issue.title,
		body: issue.body,
		labels: issue.labels,
		tickets
	}))
}

async fn used_today(db: &impl ConnectionTrait) -> Result<u64, DbErr> {
	let used: i64 = db
		.query_one(statement(USED_TODAY_SQL, Vec::new()))
		.await?
		.map(|row| row.try_get("", "used"))
		.transpose()?
		.unwrap_or(0);
	Ok(u64::try_from(used).unwrap_or(0))
}

async fn claim(
	db: &impl ConnectionTrait,
	run_id: Uuid,
	retries: bool,
	limit: u64
) -> Result<Vec<Claimed>, DbErr> {
	let limit = i64::try_from(limit).unwrap_or(i64::MAX);
	Claimed::find_by_statement(statement(CLAIM_SQL, vec![
		run_id.into(),
		retries.into(),
		limit.into(),
	]))
	.all(db)
	.await
}

async fn stored_hash(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<Option<String>, DbErr> {
	Ok(db
		.query_one(statement(STORED_HASH_SQL, vec![issue_id.into()]))
		.await?
		.and_then(|row| row.try_get::<Option<String>>("", "input_hash").ok())
		.flatten())
}

async fn done(db: &impl ConnectionTrait, issue_id: Uuid) -> Result<(), DbErr> {
	db.execute(statement(DONE_SQL, vec![issue_id.into()]))
		.await?;
	Ok(())
}

async fn release(db: &impl ConnectionTrait, ids: Vec<Uuid>) -> Result<(), DbErr> {
	if ids.is_empty() {
		return Ok(());
	}
	db.execute(statement(RELEASE_SQL, vec![ids.into()])).await?;
	Ok(())
}

async fn record_usage(
	state: &ApiState,
	organization: Option<String>,
	model: &str,
	usage: &Usage,
	batch: bool
) {
	if usage.tokens_in() == 0 && usage.output_tokens == 0 {
		return;
	}
	let row = support_agent_usage::ActiveModel {
		run_id: Set(Uuid::nil()),
		turn_id: Set(None),
		organization: Set(organization),
		model: Set(model.to_owned()),
		tokens_in: Set(i64::try_from(usage.tokens_in()).unwrap_or(i64::MAX)),
		tokens_out: Set(i64::try_from(usage.output_tokens).unwrap_or(i64::MAX)),
		cost_usd: Set(usage.cost(batch)),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	};
	if let Err(error) = row.insert(&state.database).await {
		tracing::warn!(%error, "couldn't record an issue guess's usage");
	}
}

async fn log_run(
	db: &impl ConnectionTrait,
	key: &Key,
	model: &str,
	run: Run<'_>
) -> Result<(), DbErr> {
	let now = Utc::now().fixed_offset();
	issue_guess_runs::ActiveModel {
		id: Set(run.id),
		batch_id: Set(run.batch_id),
		organization: Set(Some(key.organization.clone())),
		key_ref: Set(Some(key.key_ref.clone())),
		model: Set(model.to_owned()),
		status: Set(run.status.to_owned()),
		issue_ids: Set(run.issue_ids),
		requests: Set(i32::try_from(run.requests).unwrap_or(i32::MAX)),
		retries: Set(i32::try_from(run.retries).unwrap_or(i32::MAX)),
		error: Set(run.error),
		created_at: Set(now),
		ended_at: Set((run.status != "submitted").then_some(now))
	}
	.insert(db)
	.await?;
	Ok(())
}

async fn store_guess(
	state: &ApiState,
	issue_id: Uuid,
	stored: Stored<'_>
) -> Result<(), DbErr> {
	let db = &state.database;
	let guess = stored.guess;
	let kinds: Vec<String> = guess
		.map(|guess| guess.data_loss_kinds.clone())
		.unwrap_or_default();
	let sql = if stored.status == "failed" {
		format!("{UPSERT_GUESS_SQL}{KEEP_OK_SQL}")
	} else {
		UPSERT_GUESS_SQL.to_owned()
	};
	let result = db
		.execute(statement(&sql, vec![
			issue_id.into(),
			stored.status.into(),
			guess.map(|guess| guess.summary.clone()).into(),
			guess.map(|guess| guess.severity.clone()).into(),
			kinds.clone().into(),
			guess.and_then(|guess| guess.reason.clone()).into(),
			stored.model.into(),
			PROMPT_VERSION.into(),
			stored.hash.map(str::to_owned).into(),
			i32::try_from(stored.usage.tokens_in())
				.unwrap_or(i32::MAX)
				.into(),
			i32::try_from(stored.usage.output_tokens)
				.unwrap_or(i32::MAX)
				.into(),
			stored.usage.cost(stored.batch).into(),
		]))
		.await?;
	if result.rows_affected() == 0 {
		return Ok(());
	}
	write_event(
		db,
		issue_id,
		None,
		"guessed",
		json!({
			"status": stored.status,
			"severity": guess.map(|guess| guess.severity.as_str()),
			"data_loss_kinds": kinds,
			"model": stored.model
		})
	)
	.await?;
	refresh_search(db, &[issue_id]).await?;
	state.support_runtime.tracker().mark_dirty([issue_id]);
	Ok(())
}

async fn fail(state: &ApiState, issue_id: Uuid, model: &str) -> Result<(), DbErr> {
	let row = state
		.database
		.query_one(statement(FAIL_SQL, vec![
			issue_id.into(),
			MAX_RETRIES.into(),
			BACKOFF_MINUTES.into(),
		]))
		.await?;
	let Some(row) = row else {
		return Ok(());
	};
	let due: Option<DateTime<FixedOffset>> = row.try_get("", "due_at")?;
	if due.is_some() {
		return Ok(());
	}
	store_guess(state, issue_id, Stored {
		status: "failed",
		guess: None,
		model,
		hash: None,
		usage: Usage::default(),
		batch: false
	})
	.await
}

async fn answer(
	state: &ApiState,
	issue_id: Uuid,
	reply: &Reply,
	model: &str,
	hash: Option<&str>,
	batch: bool
) -> Result<(), DbErr> {
	match guess_of(reply) {
		Ok(guess) => {
			store_guess(state, issue_id, Stored {
				status: "ok",
				guess: Some(&guess),
				model,
				hash,
				usage: reply.usage,
				batch
			})
			.await?;
			done(&state.database, issue_id).await
		}
		Err(error) => {
			tracing::debug!(%issue_id, error, "an issue guess was rejected");
			fail(state, issue_id, model).await
		}
	}
}

async fn switch_key(state: &ApiState, key_ref: &str) -> Result<(), DbErr> {
	let settings = state.settings.get();
	let Some(entry) = pacing::organization_of(&settings.support_agent, key_ref) else {
		return Ok(());
	};
	let until = pacing::mark_empty(&state.database, entry, Utc::now()).await?;
	if let Err(error) = pacing::raise(
		state,
		alerts::AGENT_KEY_SWITCH,
		json!({ "from": entry.organization, "empty_until": until, "by": "issue_tracker" })
	)
	.await
	{
		tracing::warn!(%error, "couldn't raise the key switch alert");
	}
	Ok(())
}

async fn run_live(
	state: &ApiState,
	key: &Key,
	model: &str,
	live: Vec<Item>
) -> Result<Option<Vec<Uuid>>, DbErr> {
	let db = &state.database;
	let haiku = state.support_runtime.tracker().haiku();
	let mut pending = live.into_iter();
	while let Some((item, prepared)) = pending.next() {
		let run = |status, error| Run {
			id: Uuid::new_v4(),
			status,
			issue_ids: vec![item.issue_id],
			requests: 1,
			retries: usize::from(item.attempts > 0),
			batch_id: None,
			error
		};
		match haiku
			.live(&key.secret, &params(model, &prepared.content))
			.await
		{
			Err(CallError::OutOfCredit) => {
				switch_key(state, &key.key_ref).await?;
				let mut rest = vec![item.issue_id];
				rest.extend(pending.map(|(item, _)| item.issue_id));
				return Ok(Some(rest));
			}
			Err(CallError::Failed(error)) => {
				tracing::warn!(issue_id = %item.issue_id, error, "a live issue guess failed");
				log_run(db, key, model, run("failed", Some(error))).await?;
				fail(state, item.issue_id, model).await?;
			}
			Ok(reply) => {
				log_run(db, key, model, run("ended", None)).await?;
				record_usage(
					state,
					Some(key.organization.clone()),
					model,
					&reply.usage,
					false
				)
				.await;
				answer(
					state,
					item.issue_id,
					&reply,
					model,
					Some(&prepared.hash),
					false
				)
				.await?;
			}
		}
	}
	Ok(None)
}

async fn submit_batch(
	state: &ApiState,
	run_id: Uuid,
	key: &Key,
	model: &str,
	batch: Vec<Item>
) -> Result<(), DbErr> {
	if batch.is_empty() {
		return Ok(());
	}
	let db = &state.database;
	let haiku = state.support_runtime.tracker().haiku();
	let requests: Vec<(Uuid, Value)> = batch
		.iter()
		.map(|(item, prepared)| (item.issue_id, params(model, &prepared.content)))
		.collect();
	let ids: Vec<Uuid> = batch.iter().map(|(item, _)| item.issue_id).collect();
	let retries = batch.iter().filter(|(item, _)| item.attempts > 0).count();
	match haiku.submit(&key.secret, &requests).await {
		Ok(batch_id) => {
			log_run(db, key, model, Run {
				id: run_id,
				status: "submitted",
				issue_ids: ids,
				requests: batch.len(),
				retries,
				batch_id: Some(batch_id),
				error: None
			})
			.await?;
			for (item, prepared) in &batch {
				db.execute(statement(SET_HASH_SQL, vec![
					item.issue_id.into(),
					prepared.hash.clone().into(),
				]))
				.await?;
			}
		}
		Err(CallError::OutOfCredit) => {
			switch_key(state, &key.key_ref).await?;
			release(db, ids).await?;
		}
		Err(CallError::Failed(error)) => {
			tracing::warn!(error, "an issue guess batch couldn't be sent");
			log_run(db, key, model, Run {
				id: run_id,
				status: "failed",
				issue_ids: ids,
				requests: 0,
				retries: 0,
				batch_id: None,
				error: Some(error)
			})
			.await?;
			for (item, _) in &batch {
				fail(state, item.issue_id, model).await?;
			}
		}
	}
	Ok(())
}

async fn end_run(
	db: &impl ConnectionTrait,
	run: issue_guess_runs::Model,
	status: &str,
	error: Option<String>
) -> Result<(), DbErr> {
	let mut active: issue_guess_runs::ActiveModel = run.into();
	active.status = Set(status.to_owned());
	active.error = Set(error);
	active.ended_at = Set(Some(Utc::now().fixed_offset()));
	active.update(db).await?;
	Ok(())
}

async fn in_flight(
	db: &impl ConnectionTrait,
	run_id: Uuid
) -> Result<Vec<InFlight>, DbErr> {
	InFlight::find_by_statement(statement(IN_FLIGHT_SQL, vec![run_id.into()]))
		.all(db)
		.await
}

async fn finish_batch(
	state: &ApiState,
	run: issue_guess_runs::Model,
	results: Vec<(Uuid, Outcome)>
) -> Result<(), DbErr> {
	let db = &state.database;
	let hashes: HashMap<Uuid, Option<String>> = in_flight(db, run.id)
		.await?
		.into_iter()
		.map(|row| (row.issue_id, row.input_hash))
		.collect();
	let mut outcomes: HashMap<Uuid, Outcome> = results.into_iter().collect();
	let mut total = Usage::default();
	let mut failed = 0_usize;
	for issue_id in &run.issue_ids {
		let Some(hash) = hashes.get(issue_id) else {
			continue;
		};
		match outcomes.remove(issue_id) {
			Some(Outcome::Done(reply)) => {
				total.add(&reply.usage);
				answer(state, *issue_id, &reply, &run.model, hash.as_deref(), true)
					.await?;
			}
			Some(Outcome::Failed(error)) => {
				failed += 1;
				tracing::debug!(%issue_id, error, "a batched issue guess failed");
				fail(state, *issue_id, &run.model).await?;
			}
			None => {
				failed += 1;
				fail(state, *issue_id, &run.model).await?;
			}
		}
	}
	record_usage(state, run.organization.clone(), &run.model, &total, true).await;
	let error = (failed > 0).then(|| format!("{failed} requests failed"));
	end_run(db, run, "ended", error).await
}

async fn fail_run(
	state: &ApiState,
	run: issue_guess_runs::Model,
	error: &str
) -> Result<(), DbErr> {
	let db = &state.database;
	for row in in_flight(db, run.id).await? {
		fail(state, row.issue_id, &run.model).await?;
	}
	end_run(db, run, "failed", Some(error.to_owned())).await
}

async fn collect(state: &ApiState) -> Result<(), DbErr> {
	let runs = IssueGuessRuns::find()
		.filter(issue_guess_runs::Column::Status.eq("submitted"))
		.all(&state.database)
		.await?;
	let haiku = state.support_runtime.tracker().haiku();
	let screener = state.support_runtime.screener();
	let now = Utc::now();
	for run in runs {
		let stale = now - run.created_at.to_utc() > STALE_BATCH;
		let key = run
			.key_ref
			.as_deref()
			.and_then(|key_ref| screener.key(key_ref))
			.map(str::to_owned);
		let (Some(batch_id), Some(key)) = (run.batch_id.clone(), key) else {
			if stale {
				fail_run(state, run, "the batch or its key is missing").await?;
			}
			continue;
		};
		let checked = match haiku.state(&key, &batch_id).await {
			Ok(BatchState::Ended) => haiku.results(&key, &batch_id).await.map(Some),
			Ok(BatchState::Running) => Ok(None),
			Err(error) => Err(error)
		};
		match checked {
			Ok(Some(results)) => finish_batch(state, run, results).await?,
			Ok(None) if stale => fail_run(state, run, "the batch never ended").await?,
			Ok(None) => {}
			Err(error) => {
				tracing::warn!(%error, batch_id, "couldn't read an issue guess batch");
				if stale {
					fail_run(state, run, &error.to_string()).await?;
				}
			}
		}
	}
	Ok(())
}

async fn tick(state: &ApiState) -> Result<(), DbErr> {
	collect(state).await?;
	let db = &state.database;
	db.execute(statement(DROP_CLOSED_SQL, Vec::new())).await?;
	db.execute(statement(RELEASE_ORPHANS_SQL, Vec::new()))
		.await?;
	let settings = state.settings.get();
	let ai = &settings.issue_tracker.ai;
	if !ai.enabled || pacing::step() >= 3 || pacing::exhausted() {
		return Ok(());
	}
	let haiku = state.support_runtime.tracker().haiku();
	let model = model_of(ai, haiku.default_model());
	if model.is_empty() {
		return Ok(());
	}
	let Pick::Key {
		organization,
		key_ref
	} = pacing::pick(db, &settings.support_agent, None, Utc::now()).await?
	else {
		return Ok(());
	};
	let Some(secret) = state.support_runtime.screener().key(&key_ref) else {
		tracing::warn!(
			key_ref,
			"SUPPORT_ANTHROPIC_KEYS has no key for this key_ref"
		);
		return Ok(());
	};
	let key = Key {
		organization,
		key_ref,
		secret: secret.to_owned()
	};
	let room = u64::from(ai.daily_cap).saturating_sub(used_today(db).await?);
	let run_id = Uuid::new_v4();
	let mut claimed = claim(db, run_id, true, BATCH_MAX).await?;
	if room > 0 {
		claimed.extend(claim(db, run_id, false, room.min(BATCH_MAX)).await?);
	}
	let list = &settings.support_agent.screening.jailbreak_list;
	let mut live = Vec::new();
	let mut batch = Vec::new();
	for item in claimed {
		let Some(issue) = issue_text(state, item.issue_id).await? else {
			done(db, item.issue_id).await?;
			continue;
		};
		let prepared = issue.prepare(|text| filter::check(text, list).is_some());
		if stored_hash(db, item.issue_id).await?.as_deref()
			== Some(prepared.hash.as_str())
		{
			done(db, item.issue_id).await?;
			continue;
		}
		if prepared.flagged {
			store_guess(state, item.issue_id, Stored {
				status: "screened",
				guess: None,
				model: &model,
				hash: Some(&prepared.hash),
				usage: Usage::default(),
				batch: false
			})
			.await?;
			done(db, item.issue_id).await?;
			continue;
		}
		let urgent = item
			.reason
			.as_deref()
			.is_some_and(|reason| LIVE_REASONS.contains(&reason));
		if urgent && live.len() < LIVE_MAX {
			live.push((item, prepared));
		} else {
			batch.push((item, prepared));
		}
	}
	if let Some(mut rest) = run_live(state, &key, &model, live).await? {
		rest.extend(batch.iter().map(|(item, _)| item.issue_id));
		return release(db, rest).await;
	}
	submit_batch(state, run_id, &key, &model, batch).await
}

pub(super) fn spawn_guesser(state: ApiState) {
	tokio::spawn(async move {
		let mut ticker = interval(TICK);
		ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			ticker.tick().await;
			if let Err(error) = tick(&state).await {
				tracing::warn!(%error, "the issue guess pass failed");
			}
		}
	});
}
