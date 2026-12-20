use std::{collections::HashSet, time::Duration};

use chrono::{DateTime, NaiveDate, TimeDelta, Timelike, Utc};
use entities::{github_issues, github_repos, prelude::*};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	QueryFilter,
	Set,
	Statement,
	TransactionTrait,
	Value as SqlValue
};
use serde_json::{Value, json};
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use super::{
	access,
	github::{ReadError, ReadResult, TrackerGitHub},
	guess::{self, BACKFILL, Trigger},
	model::{issue_fields, issue_from_graphql, issue_from_rest, repo_from_rest},
	reach,
	rescore::rescore_open,
	store::{self, GONE_DELETED, GONE_TRANSFERRED},
	webhook::{current_pr, pr_from_payload, save_repo, suspended}
};
use crate::api::{
	ApiState,
	support::{github::repo_of_api_url, webhooks}
};

const TICK: Duration = Duration::from_secs(60);
const SWEEP_EVERY: TimeDelta = TimeDelta::minutes(5);
const HOURLY: TimeDelta = TimeDelta::hours(1);
const RECONCILE_RETRY: TimeDelta = TimeDelta::minutes(15);
const PAGE: i64 = 100;
const MAX_PAGES: usize = 200;
const DELIVERY_LOOKBACK: TimeDelta = TimeDelta::hours(2);
const ATTACH_SQL: &str = concat!(
	"WITH target AS (SELECT g.id AS issue_id, s.id AS support_id FROM github_issues g ",
	"JOIN github_repos r ON r.id = g.repo_id JOIN support_issues s ",
	"ON lower(s.repo) = lower(r.full_name) AND s.number = g.number ",
	"WHERE s.number IS NOT NULL AND ($1::text IS NULL OR (lower(s.repo) = lower($1) ",
	"AND s.number = $2))), cleared AS (UPDATE github_issues g SET support_issue_id = \
	 NULL, ",
	"updated_at = now() FROM target t WHERE g.support_issue_id = t.support_id ",
	"AND g.id <> t.issue_id RETURNING g.id) ",
	"UPDATE github_issues g SET support_issue_id = t.support_id, updated_at = now() ",
	"FROM target t WHERE g.id = t.issue_id AND g.support_issue_id IS DISTINCT FROM ",
	"t.support_id AND NOT EXISTS (SELECT 1 FROM cleared WHERE cleared.id = g.id) ",
	"RETURNING g.id"
);
const DETACH_SQL: &str = concat!(
	"UPDATE github_issues g SET support_issue_id = NULL, updated_at = now() ",
	"FROM github_repos r WHERE r.id = g.repo_id AND g.support_issue_id IS NOT NULL ",
	"AND NOT EXISTS (SELECT 1 FROM support_issues s WHERE s.id = g.support_issue_id ",
	"AND lower(s.repo) = lower(r.full_name) AND s.number = g.number) RETURNING g.id"
);
const SUPPORT_CHANGES_SQL: &str = concat!(
	"SELECT DISTINCT g.id FROM github_issues g ",
	"JOIN support_ticket_issues l ON l.issue_id = g.support_issue_id ",
	"JOIN support_tickets t ON t.id = l.ticket_id ",
	"WHERE g.gone_at IS NULL AND (l.created_at > $1 OR t.updated_at > $1) ",
	"UNION SELECT g.id FROM (",
	incident_issues!(),
	") x JOIN github_issues g ON g.id = x.issue_id ",
	"JOIN support_incidents i ON i.id = x.incident_id WHERE g.gone_at IS NULL AND ",
	"(i.created_at > $1 OR i.fixed_at > $1 OR EXISTS (SELECT 1 FROM support_tickets t ",
	"WHERE t.incident_id = i.id AND t.updated_at > $1)) ",
	"UNION SELECT g.id FROM github_issues g JOIN support_release_notes n ",
	"ON n.project_id = g.project_id WHERE g.gone_at IS NULL AND g.state = 'open' ",
	"AND n.fetched_at > $1"
);
const RECENT_TICKETS_SQL: &str = concat!(
	"SELECT DISTINCT g.id FROM github_issues g ",
	"JOIN support_ticket_issues l ON l.issue_id = g.support_issue_id ",
	"JOIN support_tickets t ON t.id = l.ticket_id ",
	"WHERE g.gone_at IS NULL AND g.state = 'open' AND t.created_at > now() - interval \
	 '15 days' ",
	"UNION SELECT g.id FROM github_issues g JOIN github_repos r ON r.id = g.repo_id ",
	"JOIN support_incidents i ON ",
	incident_url_matches!(),
	" JOIN support_tickets t ON t.incident_id = i.id ",
	"WHERE g.gone_at IS NULL AND g.state = 'open' AND t.created_at > now() - interval \
	 '15 days'"
);

fn statement(sql: &str, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn issues_query() -> String {
	format!(
		"query($owner: String!, $name: String!, $cursor: String, $states: \
		 [IssueState!], $since: DateTime) {{ repository(owner: $owner, name: $name) {{ \
		 issues(first: {PAGE}, after: $cursor, states: $states, filterBy: {{since: \
		 $since}}, orderBy: {{field: UPDATED_AT, direction: DESC}}) {{ pageInfo {{ \
		 hasNextPage endCursor }} nodes {{ {} }} }} }} rateLimit {{ limit remaining \
		 resetAt }} }}",
		issue_fields()
	)
}

async fn ids(
	db: &impl ConnectionTrait,
	sql: &str,
	values: Vec<SqlValue>
) -> Result<Vec<Uuid>, DbErr> {
	let rows = db.query_all(statement(sql, values)).await?;
	Ok(rows
		.iter()
		.filter_map(|row| row.try_get("", "id").ok())
		.collect())
}

pub(super) async fn attach(
	state: &ApiState,
	repo: Option<&str>,
	number: Option<i32>
) -> Result<Vec<Uuid>, DbErr> {
	let db = &state.database;
	let mut touched = ids(db, ATTACH_SQL, vec![
		repo.map(str::to_owned).into(),
		number.into(),
	])
	.await?;
	if repo.is_none() {
		touched.extend(ids(db, DETACH_SQL, Vec::new()).await?);
	}
	if !touched.is_empty() {
		touched.extend(store::derive_projects(db).await?);
	}
	Ok(touched)
}

pub(super) async fn support_changes(
	db: &impl ConnectionTrait,
	since: DateTime<Utc>
) -> Result<Vec<Uuid>, DbErr> {
	ids(db, SUPPORT_CHANGES_SQL, vec![since.fixed_offset().into()]).await
}

pub(super) async fn recent_ticket_issues(
	db: &impl ConnectionTrait
) -> Result<Vec<Uuid>, DbErr> {
	ids(db, RECENT_TICKETS_SQL, Vec::new()).await
}

pub(super) async fn queue_guess(
	state: &ApiState,
	open: bool,
	stored: store::Stored
) -> Result<(), DbErr> {
	if !open {
		return Ok(());
	}
	match stored.change {
		store::IssueChange::Opened | store::IssueChange::Reopened =>
			guess::queue(state, stored.id, BACKFILL, Trigger::Now).await,
		store::IssueChange::Same if stored.inputs_changed =>
			guess::queue(state, stored.id, "edited", Trigger::Debounced).await,
		_ => Ok(())
	}
}

#[derive(Debug, Default)]
struct Pass {
	seen_open: HashSet<i32>,
	touched: Vec<Uuid>,
	opened: bool
}

async fn page_through(
	state: &ApiState,
	repo: &github_repos::Model,
	states: Option<&[&str]>,
	since: Option<DateTime<Utc>>,
	pass: &mut Pass
) -> ReadResult<()> {
	let github = state.support_runtime.tracker().github();
	let dberr = |error: DbErr| ReadError::Shape(error.to_string());
	let query = issues_query();
	let mut cursor: Option<String> = None;
	for _ in 0..MAX_PAGES {
		let data = github
			.graphql(
				repo.installation_id,
				&query,
				json!({
					"owner": repo.owner,
					"name": repo.name,
					"cursor": cursor,
					"states": states,
					"since": since
				})
			)
			.await?;
		let Some(issues) = data.pointer("/repository/issues") else {
			return Err(ReadError::Shape("a repository without issues".to_owned()));
		};
		for node in issues
			.pointer("/nodes")
			.and_then(Value::as_array)
			.into_iter()
			.flatten()
		{
			let Some(issue) = issue_from_graphql(node) else {
				continue;
			};
			let stored = store::upsert_issue(&state.database, repo, &issue)
				.await
				.map_err(dberr)?;
			queue_guess(state, issue.open, stored)
				.await
				.map_err(dberr)?;
			if issue.open {
				pass.seen_open.insert(issue.number);
				if stored.change == store::IssueChange::Opened {
					pass.opened = true;
				}
			}
			pass.touched.push(stored.id);
		}
		let more = issues
			.pointer("/pageInfo/hasNextPage")
			.and_then(Value::as_bool)
			.unwrap_or(false);
		cursor = issues
			.pointer("/pageInfo/endCursor")
			.and_then(Value::as_str)
			.map(str::to_owned);
		if !more || cursor.is_none() {
			break;
		}
	}
	Ok(())
}

async fn finish_pass(
	state: &ApiState,
	repo: &github_repos::Model,
	pass: Pass
) -> Result<(), DbErr> {
	if pass.opened {
		state
			.support_runtime
			.tracker()
			.mark_dirty(attach(state, None, None).await?);
	}
	state.support_runtime.tracker().mark_dirty(pass.touched);
	let mut active: github_repos::ActiveModel = repo.clone().into();
	active.issues_synced_at = Set(Some(Utc::now().fixed_offset()));
	active.update(&state.database).await?;
	Ok(())
}

pub(super) async fn backfill(
	state: &ApiState,
	repo: &github_repos::Model
) -> ReadResult<()> {
	let settings = state.settings.get();
	let days = i64::from(settings.issue_tracker.sync.closed_backfill_days);
	let mut pass = Pass::default();
	page_through(state, repo, Some(&["OPEN"]), None, &mut pass).await?;
	page_through(
		state,
		repo,
		Some(&["CLOSED"]),
		Some(Utc::now() - TimeDelta::days(days)),
		&mut pass
	)
	.await?;
	finish_pass(state, repo, pass)
		.await
		.map_err(|error| ReadError::Shape(error.to_string()))
}

pub(super) async fn reconcile(
	state: &ApiState,
	repo: &github_repos::Model
) -> ReadResult<()> {
	let Some(since) = repo.issues_synced_at else {
		return backfill(state, repo).await;
	};
	let mut pass = Pass::default();
	page_through(state, repo, Some(&["OPEN"]), None, &mut pass).await?;
	let open_rows = GithubIssues::find()
		.filter(github_issues::Column::RepoId.eq(repo.id))
		.filter(github_issues::Column::State.eq("open"))
		.filter(github_issues::Column::GoneAt.is_null())
		.all(&state.database)
		.await
		.map_err(|error| ReadError::Shape(error.to_string()))?;
	let mut since_pass = Pass::default();
	page_through(
		state,
		repo,
		None,
		Some(since.with_timezone(&Utc) - TimeDelta::minutes(5)),
		&mut since_pass
	)
	.await?;
	pass.touched.extend(since_pass.touched);
	pass.opened |= since_pass.opened;
	for row in open_rows {
		if !pass.seen_open.contains(&row.number) {
			pass.touched.extend(refetch(state, repo, row).await?);
		}
	}
	finish_pass(state, repo, pass)
		.await
		.map_err(|error| ReadError::Shape(error.to_string()))
}

pub(super) async fn refetch(
	state: &ApiState,
	repo: &github_repos::Model,
	row: github_issues::Model
) -> ReadResult<Vec<Uuid>> {
	let github = state.support_runtime.tracker().github();
	let db = &state.database;
	let dberr = |error: DbErr| ReadError::Shape(error.to_string());
	let reply = github
		.get(
			repo.installation_id,
			&format!("repos/{}/issues/{}", repo.full_name, row.number)
		)
		.await?;
	let id = row.id;
	match reply.status.as_u16() {
		200 => {
			if let Some(issue) = issue_from_rest(&reply.body) {
				let stored =
					store::upsert_issue(db, repo, &issue).await.map_err(dberr)?;
				queue_guess(state, issue.open, stored)
					.await
					.map_err(dberr)?;
			}
			Ok(vec![id])
		}
		301 => {
			let Some(location) = reply.location else {
				return Ok(Vec::new());
			};
			moved(state, github, repo, row, &location).await
		}
		410 => {
			store::mark_gone(db, row, GONE_DELETED)
				.await
				.map_err(dberr)?;
			Ok(vec![id])
		}
		404 => {
			check_repo(state, repo).await?;
			Ok(Vec::new())
		}
		_ => Err(ReadError::Status {
			status: reply.status,
			body: reply.body.to_string()
		})
	}
}

async fn moved(
	state: &ApiState,
	github: &TrackerGitHub,
	repo: &github_repos::Model,
	row: github_issues::Model,
	location: &str
) -> ReadResult<Vec<Uuid>> {
	let db = &state.database;
	let dberr = |error: DbErr| ReadError::Shape(error.to_string());
	let id = row.id;
	let reply = github.get(repo.installation_id, location).await?;
	let target = reply
		.status
		.is_success()
		.then(|| {
			let issue = issue_from_rest(&reply.body)?;
			let full_name = reply
				.body
				.get("repository_url")
				.and_then(Value::as_str)
				.and_then(repo_of_api_url)?;
			Some((issue, full_name))
		})
		.flatten();
	let Some((issue, full_name)) = target else {
		store::mark_gone(db, row, GONE_TRANSFERRED)
			.await
			.map_err(dberr)?;
		return Ok(vec![id]);
	};
	let Some(to_repo) = store::find_repo(db, &full_name).await.map_err(dberr)? else {
		store::mark_gone(db, row, GONE_TRANSFERRED)
			.await
			.map_err(dberr)?;
		return Ok(vec![id]);
	};
	let txn = db.begin().await.map_err(dberr)?;
	store::transfer(
		&txn,
		row,
		&to_repo,
		issue.github_id,
		&issue.node_id,
		issue.number
	)
	.await
	.map_err(dberr)?;
	store::upsert_issue(&txn, &to_repo, &issue)
		.await
		.map_err(dberr)?;
	store::derive_projects(&txn).await.map_err(dberr)?;
	txn.commit().await.map_err(dberr)?;
	Ok(vec![id])
}

async fn check_repo(state: &ApiState, repo: &github_repos::Model) -> ReadResult<()> {
	let github = state.support_runtime.tracker().github();
	let reply = github
		.get(repo.installation_id, &format!("repos/{}", repo.full_name))
		.await?;
	let dberr = |error: DbErr| ReadError::Shape(error.to_string());
	if reply.status.as_u16() == 404 {
		let touched = store::remove_repo(&state.database, repo.github_id)
			.await
			.map_err(dberr)?;
		state.support_runtime.tracker().mark_dirty(touched);
	} else if reply.status.is_success()
		&& let Some(data) = repo_from_rest(&reply.body)
	{
		save_repo(state, &data, repo.installation_id)
			.await
			.map_err(dberr)?;
	}
	Ok(())
}

pub(super) async fn discover(state: &ApiState) -> ReadResult<()> {
	let github = state.support_runtime.tracker().github();
	let installations = github.app_get("app/installations?per_page=100").await?;
	for installation in installations.as_array().into_iter().flatten() {
		let Some(id) = installation.get("id").and_then(Value::as_i64) else {
			continue;
		};
		if installation
			.get("suspended_at")
			.is_some_and(|at| !at.is_null())
		{
			continue;
		}
		for page in 1..=20 {
			let listed = github
				.get_ok(
					id,
					&format!("installation/repositories?per_page=100&page={page}")
				)
				.await?;
			let repos: Vec<Value> = listed
				.get("repositories")
				.and_then(Value::as_array)
				.cloned()
				.unwrap_or_default();
			for repo in &repos {
				let Some(data) = repo_from_rest(repo) else {
					continue;
				};
				save_repo(state, &data, id)
					.await
					.map_err(|error| ReadError::Shape(error.to_string()))?;
			}
			if repos.len() < 100 {
				break;
			}
		}
	}
	Ok(())
}

fn failed_delivery(delivery: &Value) -> bool {
	let code = delivery
		.get("status_code")
		.and_then(Value::as_i64)
		.unwrap_or(0);
	!(200..300).contains(&code)
}

pub(super) async fn missed_deliveries(state: &ApiState) -> ReadResult<Vec<Uuid>> {
	let github = state.support_runtime.tracker().github();
	let list = github.app_get("app/hook/deliveries?per_page=100").await?;
	let cutoff = Utc::now() - DELIVERY_LOOKBACK;
	let mut touched = Vec::new();
	for delivery in list.as_array().into_iter().flatten() {
		let recent = delivery
			.get("delivered_at")
			.and_then(Value::as_str)
			.and_then(|at| DateTime::parse_from_rfc3339(at).ok())
			.is_some_and(|at| at.with_timezone(&Utc) > cutoff);
		let event = delivery
			.get("event")
			.and_then(Value::as_str)
			.unwrap_or_default();
		if !recent
			|| !failed_delivery(delivery)
			|| !matches!(event, "issues" | "issue_comment" | "pull_request")
		{
			continue;
		}
		let guid = delivery
			.get("guid")
			.and_then(Value::as_str)
			.unwrap_or_default();
		let processed = GithubWebhookDeliveries::find_by_id(guid.to_owned())
			.one(&state.database)
			.await
			.map_err(|error| ReadError::Shape(error.to_string()))?
			.is_some_and(|row| row.processed_at.is_some());
		let Some(id) = delivery.get("id").and_then(Value::as_i64) else {
			continue;
		};
		if processed {
			continue;
		}
		let detail = github.app_get(&format!("app/hook/deliveries/{id}")).await?;
		let Some(payload) = detail.pointer("/request/payload") else {
			continue;
		};
		touched.extend(refetch_from_payload(state, event, payload).await?);
	}
	Ok(touched)
}

async fn refetch_from_payload(
	state: &ApiState,
	event: &str,
	payload: &Value
) -> ReadResult<Vec<Uuid>> {
	let dberr = |error: DbErr| ReadError::Shape(error.to_string());
	let Some(full_name) = payload
		.pointer("/repository/full_name")
		.and_then(Value::as_str)
	else {
		return Ok(Vec::new());
	};
	let Some(repo) = store::find_repo(&state.database, full_name)
		.await
		.map_err(dberr)?
	else {
		return Ok(Vec::new());
	};
	if event == "pull_request" {
		let Some(pr) = payload
			.get("pull_request")
			.and_then(|pull| pr_from_payload(pull, repo.github_id))
		else {
			return Ok(Vec::new());
		};
		let (pr, closing) = current_pr(state, &repo, pr).await?;
		return store::replace_pr_links(&state.database, &pr, &closing)
			.await
			.map_err(dberr);
	}
	let Some(number) = payload
		.pointer("/issue/number")
		.and_then(Value::as_i64)
		.and_then(|number| i32::try_from(number).ok())
	else {
		return Ok(Vec::new());
	};
	match store::find_issue(&state.database, &repo.full_name, number)
		.await
		.map_err(dberr)?
	{
		Some(row) => refetch(state, &repo, row).await,
		None => {
			let reply = state
				.support_runtime
				.tracker()
				.github()
				.get(
					repo.installation_id,
					&format!("repos/{}/issues/{number}", repo.full_name)
				)
				.await?;
			match reply
				.status
				.is_success()
				.then(|| issue_from_rest(&reply.body))
				.flatten()
			{
				Some(issue) => {
					let stored = store::upsert_issue(&state.database, &repo, &issue)
						.await
						.map_err(dberr)?;
					if issue.open {
						guess::queue(state, stored.id, BACKFILL, Trigger::Now)
							.await
							.map_err(dberr)?;
					}
					Ok(vec![stored.id])
				}
				None => Ok(Vec::new())
			}
		}
	}
}

async fn syncable(db: &impl ConnectionTrait) -> Result<Vec<github_repos::Model>, DbErr> {
	GithubRepos::find()
		.filter(github_repos::Column::RemovedAt.is_null())
		.filter(github_repos::Column::HasIssues.eq(true))
		.all(db)
		.await
}

fn log_read(error: &ReadError, what: &str) {
	match error {
		ReadError::Paused(until) => {
			tracing::debug!(%until, what, "GitHub reads are paused")
		}
		ReadError::NotConfigured => {}
		other => {
			tracing::warn!(error = %other, what, "an issue tracker GitHub read failed")
		}
	}
}

async fn backfill_pending(state: &ApiState) -> Result<(), DbErr> {
	let pending = GithubRepos::find()
		.filter(github_repos::Column::RemovedAt.is_null())
		.filter(github_repos::Column::HasIssues.eq(true))
		.filter(github_repos::Column::IssuesSyncedAt.is_null())
		.all(&state.database)
		.await?;
	for repo in pending {
		if let Err(error) = backfill(state, &repo).await {
			log_read(&error, "backfill");
			if matches!(error, ReadError::Paused(_)) {
				break;
			}
		}
	}
	Ok(())
}

async fn nightly(state: &ApiState, since: DateTime<Utc>) -> Result<bool, DbErr> {
	let mut complete = true;
	if let Err(error) = discover(state).await {
		log_read(&error, "repo discovery");
		if matches!(error, ReadError::Paused(_)) {
			return Ok(false);
		}
		complete = false;
	}
	for repo in syncable(&state.database).await? {
		if repo
			.issues_synced_at
			.is_some_and(|at| at.with_timezone(&Utc) >= since)
		{
			continue;
		}
		if let Err(error) = reconcile(state, &repo).await {
			log_read(&error, "reconcile");
			complete = false;
			if matches!(error, ReadError::Paused(_)) {
				break;
			}
		}
	}
	Ok(complete)
}

fn nightly_due(last: Option<NaiveDate>, now: DateTime<Utc>, hour: u32) -> bool {
	now.hour() >= hour && last.is_none_or(|day| day < now.date_naive())
}

struct Clock {
	last_sweep: DateTime<Utc>,
	last_hourly: Option<DateTime<Utc>>,
	last_nightly: Option<NaiveDate>,
	reconcile_since: Option<DateTime<Utc>>,
	reconcile_tried: Option<DateTime<Utc>>
}

async fn try_reconcile(
	state: &ApiState,
	clock: &mut Clock,
	now: DateTime<Utc>
) -> Result<(), DbErr> {
	let Some(since) = clock.reconcile_since else {
		return Ok(());
	};
	clock.reconcile_tried = Some(now);
	if nightly(state, since).await? {
		clock.reconcile_since = None;
	}
	Ok(())
}

async fn tick(state: &ApiState, clock: &mut Clock) -> Result<(), DbErr> {
	let runtime = state.support_runtime.tracker();
	let now = Utc::now();
	let settings = state.settings.get();
	runtime
		.github()
		.set_floor(settings.issue_tracker.sync.rate_floor);
	if now - clock.last_sweep >= SWEEP_EVERY {
		let since = clock.last_sweep;
		clock.last_sweep = now;
		runtime.mark_dirty(attach(state, None, None).await?);
		runtime.mark_dirty(store::derive_projects(&state.database).await?);
		runtime.mark_dirty(
			support_changes(&state.database, since - TimeDelta::minutes(1)).await?
		);
		guess::queue_tickets(state, since - TimeDelta::minutes(1)).await?;
	}
	let reads = runtime.github().configured() && !suspended(&state.database).await?;
	if reads {
		backfill_pending(state).await?;
		if let Err(error) = access::sync_pending(state).await {
			log_read(&error, "collaborators");
		}
	}
	if clock.last_hourly.is_none_or(|at| now - at >= HOURLY) {
		clock.last_hourly = Some(now);
		runtime.mark_dirty(recent_ticket_issues(&state.database).await?);
		let purged = store::purge(&state.database).await?;
		if purged > 0 {
			tracing::debug!(purged, "old tracker rows removed");
		}
		if reads {
			webhooks::replay(state).await;
			match missed_deliveries(state).await {
				Ok(touched) => runtime.mark_dirty(touched),
				Err(error) => log_read(&error, "missed deliveries")
			}
		}
	}
	if nightly_due(
		clock.last_nightly,
		now,
		settings.issue_tracker.sync.reconcile_hour_utc
	) {
		clock.last_nightly = Some(now.date_naive());
		clock.reconcile_since = Some(now);
		clock.reconcile_tried = None;
		if reads {
			try_reconcile(state, clock, now).await?;
		}
		reach::refresh(state).await?;
		runtime.take_dirty();
		let scored = rescore_open(state).await?;
		tracing::debug!(scored, "nightly issue rescore finished");
	} else if reads
		&& clock
			.reconcile_tried
			.is_none_or(|at| now - at >= RECONCILE_RETRY)
	{
		try_reconcile(state, clock, now).await?;
	}
	Ok(())
}

async fn first_run(state: &ApiState) {
	let runtime = state.support_runtime.tracker();
	if !runtime.github().configured() {
		return;
	}
	match GithubRepos::find().one(&state.database).await {
		Ok(None) =>
			if let Err(error) = discover(state).await {
				log_read(&error, "repo discovery");
			},
		Ok(Some(_)) => {}
		Err(error) => tracing::warn!(%error, "couldn't read the tracked repos")
	}
}

pub(super) fn spawn_sync(state: ApiState) {
	tokio::spawn(async move {
		first_run(&state).await;
		let now = Utc::now();
		let hour = state.settings.get().issue_tracker.sync.reconcile_hour_utc;
		let mut clock = Clock {
			last_sweep: now - TimeDelta::hours(1),
			last_hourly: None,
			last_nightly: nightly_due(None, now, hour).then(|| now.date_naive()),
			reconcile_since: None,
			reconcile_tried: None
		};
		let mut ticker = tokio::time::interval(TICK);
		ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			ticker.tick().await;
			if let Err(error) = tick(&state, &mut clock).await {
				tracing::warn!(%error, "an issue tracker sync tick failed");
			}
		}
	});
}

async fn attach_and_find(
	state: &ApiState,
	repo: &str,
	number: i32
) -> Result<(Vec<Uuid>, Option<Uuid>), DbErr> {
	let touched = attach(state, Some(repo), Some(number)).await?;
	let found = store::find_issue(&state.database, repo, number)
		.await?
		.map(|issue| issue.id);
	Ok((touched, found))
}

pub(super) fn spawn_attach(state: ApiState) {
	let Some(mut queue) = state.support_runtime.tracker().take_attach_queue() else {
		return;
	};
	tokio::spawn(async move {
		while let Some((repo, number, force)) = queue.recv().await {
			match attach_and_find(&state, &repo, number).await {
				Ok((touched, found)) => {
					let runtime = state.support_runtime.tracker();
					runtime.mark_dirty(touched);
					if force {
						runtime.force(found);
					} else {
						runtime.mark_dirty(found);
					}
				}
				Err(error) => {
					tracing::warn!(%error, repo, number, "couldn't attach a support issue")
				}
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use chrono::{NaiveDate, TimeZone, Utc};
	use serde_json::json;

	use super::{failed_delivery, issues_query, nightly_due};
	use crate::api::support::tracker::github::is_read_query;

	#[test]
	fn the_issue_query_is_a_read() {
		let query = issues_query();
		assert!(is_read_query(&query));
		assert!(query.contains("closedByPullRequestsReferences"));
		assert!(query.contains("rateLimit"));
	}

	#[test]
	fn nightly_runs_once_a_day_after_the_hour() {
		let at = |hour| {
			Utc.with_ymd_and_hms(2026, 12, 10, hour, 0, 0)
				.single()
				.expect("time")
		};
		assert!(!nightly_due(None, at(2), 3));
		assert!(nightly_due(None, at(3), 3));
		let today = NaiveDate::from_ymd_opt(2026, 12, 10);
		assert!(!nightly_due(today, at(5), 3));
		assert!(nightly_due(NaiveDate::from_ymd_opt(2026, 12, 9), at(4), 3));
	}

	#[test]
	fn only_failed_deliveries_are_refetched() {
		assert!(failed_delivery(&json!({"status_code": 502})));
		assert!(failed_delivery(&json!({"status_code": 0})));
		assert!(failed_delivery(&json!({})));
		assert!(!failed_delivery(&json!({"status_code": 202})));
	}
}
