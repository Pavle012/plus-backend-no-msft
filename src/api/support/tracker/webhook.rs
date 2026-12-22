use chrono::{DateTime, FixedOffset};
use entities::{github_issues, github_repos, prelude::*, support_alerts};
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryResult,
	Statement,
	TransactionTrait,
	Value as SqlValue
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
	github::{ReadError, ReadResult},
	guess::{self, Trigger},
	model::{
		PrData,
		RepoData,
		is_pull_request,
		issue_from_rest,
		pr_from_graphql,
		repo_from_rest
	},
	store::{self, GONE_DELETED, GONE_TRANSFERRED, IssueChange},
	sync::{attach, queue_guess}
};
use crate::api::{
	ApiState,
	support::{SupportError, SupportResult, alerts::GITHUB_SUSPENDED}
};

const CLOSING_QUERY: &str = concat!(
	"query($owner: String!, $name: String!, $number: Int!) { ",
	"repository(owner: $owner, name: $name) { pullRequest(number: $number) { ",
	"databaseId number title state isDraft merged url updatedAt author { login } ",
	"repository { databaseId } ",
	"closingIssuesReferences(first: 25) { nodes { databaseId } } } } ",
	"rateLimit { limit remaining resetAt } }"
);
const RENAME_LABEL_SQL: &str = concat!(
	"UPDATE github_issues SET labels = array_replace(labels, $2, $3), updated_at = \
	 now() ",
	"WHERE repo_id = $1 AND $2 = ANY(labels) RETURNING id, ",
	"(state = 'open' AND gone_at IS NULL) AS open"
);
const DROP_LABEL_SQL: &str = concat!(
	"UPDATE github_issues SET labels = array_remove(labels, $2), updated_at = now() ",
	"WHERE repo_id = $1 AND $2 = ANY(labels) RETURNING id, ",
	"(state = 'open' AND gone_at IS NULL) AS open"
);
const COMMENTED_SQL: &str = concat!(
	"UPDATE github_issues SET last_comment_at = GREATEST(last_comment_at, $2), ",
	"last_activity_at = GREATEST(last_activity_at, $2), updated_at = now() WHERE id = $1"
);

fn text<'a>(payload: &'a Value, pointer: &str) -> Option<&'a str> {
	payload.pointer(pointer).and_then(Value::as_str)
}

fn installation_of(payload: &Value) -> Option<i64> {
	payload.pointer("/installation/id").and_then(Value::as_i64)
}

fn statement(sql: &str, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn ids_of(rows: &[QueryResult]) -> Vec<Uuid> {
	rows.iter()
		.filter_map(|row| row.try_get("", "id").ok())
		.collect()
}

pub(super) fn guess_trigger(action: &str, payload: &Value) -> Option<Trigger> {
	match action {
		"opened" | "reopened" => Some(Trigger::Now),
		"edited" => {
			let changes = payload.get("changes")?;
			(changes.get("title").is_some() || changes.get("body").is_some())
				.then_some(Trigger::Debounced)
		}
		"labeled" | "unlabeled" => Some(Trigger::Debounced),
		_ => None
	}
}

pub(in crate::api) async fn suspended(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
	Ok(SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(GITHUB_SUSPENDED))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.count(db)
		.await?
		> 0)
}

async fn repo_of(
	state: &ApiState,
	payload: &Value
) -> Result<Option<github_repos::Model>, DbErr> {
	let (Some(repo), Some(installation)) = (
		payload.get("repository").and_then(repo_from_rest),
		installation_of(payload)
	) else {
		return Ok(None);
	};
	save_repo(state, &repo, installation).await.map(Some)
}

pub(super) async fn save_repo(
	state: &ApiState,
	repo: &RepoData,
	installation: i64
) -> Result<github_repos::Model, DbErr> {
	let txn = state.database.begin().await?;
	let saved = store::upsert_repo(&txn, repo, installation).await?;
	txn.commit().await?;
	state.support_runtime.tracker().mark_dirty(saved.touched);
	Ok(saved.repo)
}

pub(in crate::api) async fn handle_delivery(
	state: &ApiState,
	event: &str,
	payload: &Value
) -> SupportResult<()> {
	let action = text(payload, "/action").unwrap_or_default();
	let touched = match event {
		"issues" => issues(state, action, payload).await?,
		"issue_comment" => comment(state, action, payload).await?,
		"pull_request" => pull_request(state, action, payload).await?,
		"repository" => repository(state, action, payload).await?,
		"installation" => installation(state, action, payload).await?,
		"installation_repositories" =>
			installation_repositories(state, action, payload).await?,
		"member" => {
			if let Some(repo) = repo_of(state, payload).await? {
				store::queue_access(&state.database, Some(repo.id)).await?;
			}
			Vec::new()
		}
		"membership" | "team" => {
			store::queue_access(&state.database, None).await?;
			Vec::new()
		}
		"label" => label(state, action, payload).await?,
		_ => Vec::new()
	};
	state.support_runtime.tracker().mark_dirty(touched);
	Ok(())
}

async fn issues(
	state: &ApiState,
	action: &str,
	payload: &Value
) -> SupportResult<Vec<Uuid>> {
	let db = &state.database;
	let Some(repo) = repo_of(state, payload).await? else {
		return Ok(Vec::new());
	};
	let Some(github_id) = payload.pointer("/issue/id").and_then(Value::as_i64) else {
		return Ok(Vec::new());
	};
	let existing = GithubIssues::find()
		.filter(github_issues::Column::GithubId.eq(github_id))
		.one(db)
		.await?;
	match action {
		"deleted" => {
			let Some(row) = existing else {
				return Ok(Vec::new());
			};
			let id = row.id;
			store::mark_gone(db, row, GONE_DELETED).await?;
			return Ok(vec![id]);
		}
		"transferred" => return transferred(state, &repo, existing, payload).await,
		_ => {}
	}
	let Some(issue) = payload.get("issue").and_then(issue_from_rest) else {
		return Ok(Vec::new());
	};
	let stored = store::upsert_issue(db, &repo, &issue).await?;
	let trigger = match stored.change {
		IssueChange::Reopened | IssueChange::Opened => Some(Trigger::Now),
		IssueChange::Stale => None,
		_ => guess_trigger(action, payload)
	};
	if let Some(trigger) = trigger.filter(|_| issue.open) {
		guess::queue(state, stored.id, action, trigger).await?;
	}
	let mut touched = vec![stored.id];
	if stored.change == IssueChange::Opened {
		touched.extend(attach(state, Some(&repo.full_name), Some(issue.number)).await?);
	}
	Ok(touched)
}

async fn transferred(
	state: &ApiState,
	from: &github_repos::Model,
	existing: Option<github_issues::Model>,
	payload: &Value
) -> SupportResult<Vec<Uuid>> {
	let db = &state.database;
	let Some(row) = existing else {
		return Ok(Vec::new());
	};
	let new_repo = payload
		.pointer("/changes/new_repository")
		.and_then(repo_from_rest)
		.filter(|repo| repo.owner.eq_ignore_ascii_case(&from.owner));
	let new_issue = payload.pointer("/changes/new_issue");
	let target = match (new_repo, new_issue) {
		(Some(repo), Some(issue)) => Some((repo, issue)),
		_ => None
	};
	let Some((repo, issue)) = target else {
		let id = row.id;
		store::mark_gone(db, row, GONE_TRANSFERRED).await?;
		return Ok(vec![id]);
	};
	let (Some(github_id), Some(number)) = (
		issue.get("id").and_then(Value::as_i64),
		issue
			.get("number")
			.and_then(Value::as_i64)
			.and_then(|number| i32::try_from(number).ok())
	) else {
		return Ok(Vec::new());
	};
	let to_repo = save_repo(state, &repo, from.installation_id).await?;
	let node_id = issue
		.get("node_id")
		.and_then(Value::as_str)
		.unwrap_or_default();
	let txn = db.begin().await?;
	let id = store::transfer(&txn, row, &to_repo, github_id, node_id, number).await?;
	if let Some(data) = issue_from_rest(issue) {
		store::upsert_issue(&txn, &to_repo, &data).await?;
	}
	store::derive_projects(&txn).await?;
	txn.commit().await?;
	Ok(vec![id])
}

async fn comment(
	state: &ApiState,
	action: &str,
	payload: &Value
) -> SupportResult<Vec<Uuid>> {
	let Some(issue_value) = payload.get("issue") else {
		return Ok(Vec::new());
	};
	if is_pull_request(issue_value) {
		return Ok(Vec::new());
	}
	let Some(repo) = repo_of(state, payload).await? else {
		return Ok(Vec::new());
	};
	let Some(issue) = issue_from_rest(issue_value) else {
		return Ok(Vec::new());
	};
	let stored = store::upsert_issue(&state.database, &repo, &issue).await?;
	queue_guess(state, issue.open, stored).await?;
	let commented: Option<DateTime<FixedOffset>> = match action {
		"created" => text(payload, "/comment/created_at"),
		"edited" => text(payload, "/comment/updated_at"),
		_ => None
	}
	.and_then(|at| DateTime::parse_from_rfc3339(at).ok());
	if let Some(at) = commented {
		state
			.database
			.execute(statement(COMMENTED_SQL, vec![stored.id.into(), at.into()]))
			.await?;
	}
	Ok(vec![stored.id])
}

pub(super) fn pr_from_payload(pull: &Value, repo_github_id: i64) -> Option<PrData> {
	let merged = pull.get("merged").and_then(Value::as_bool).unwrap_or(false);
	let state = if merged {
		"merged"
	} else if text(pull, "/state") == Some("closed") {
		"closed"
	} else if pull.get("draft").and_then(Value::as_bool).unwrap_or(false) {
		"draft"
	} else {
		"open"
	};
	Some(PrData {
		github_id: pull.get("id")?.as_i64()?,
		repo_github_id,
		number: i32::try_from(pull.get("number")?.as_i64()?).ok()?,
		title: text(pull, "/title").unwrap_or_default().to_owned(),
		state,
		url: text(pull, "/html_url").unwrap_or_default().to_owned(),
		author_login: text(pull, "/user/login").unwrap_or_default().to_owned(),
		updated_at: text(pull, "/updated_at")
			.and_then(|at| DateTime::parse_from_rfc3339(at).ok())?
	})
}

pub(super) async fn current_pr(
	state: &ApiState,
	repo: &github_repos::Model,
	pr: PrData
) -> ReadResult<(PrData, Vec<i64>)> {
	let data = state
		.support_runtime
		.tracker()
		.github()
		.graphql(
			repo.installation_id,
			CLOSING_QUERY,
			json!({ "owner": repo.owner, "name": repo.name, "number": pr.number })
		)
		.await?;
	let closing = data
		.pointer("/repository/pullRequest/closingIssuesReferences/nodes")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(|node| node.get("databaseId").and_then(Value::as_i64))
		.collect();
	let current = data
		.pointer("/repository/pullRequest")
		.and_then(pr_from_graphql)
		.filter(|current| current.github_id == pr.github_id)
		.unwrap_or(pr);
	Ok((current, closing))
}

async fn pull_request(
	state: &ApiState,
	action: &str,
	payload: &Value
) -> SupportResult<Vec<Uuid>> {
	if !matches!(
		action,
		"opened"
			| "edited"
			| "reopened"
			| "closed"
			| "ready_for_review"
			| "converted_to_draft"
	) {
		return Ok(Vec::new());
	}
	let Some(repo) = repo_of(state, payload).await? else {
		return Ok(Vec::new());
	};
	let Some(pr) = payload
		.get("pull_request")
		.and_then(|pull| pr_from_payload(pull, repo.github_id))
	else {
		return Ok(Vec::new());
	};
	let number = pr.number;
	let (pr, closing) = match current_pr(state, &repo, pr).await {
		Ok(current) => current,
		Err(ReadError::NotConfigured) => return Ok(Vec::new()),
		Err(error) => {
			return Err(SupportError::BadGateway(format!(
				"Couldn't read the closing issues of {}#{number}: {error}",
				repo.full_name
			)));
		}
	};
	Ok(store::replace_pr_links(&state.database, &pr, &closing).await?)
}

async fn repository(
	state: &ApiState,
	action: &str,
	payload: &Value
) -> SupportResult<Vec<Uuid>> {
	let db = &state.database;
	let Some(github_id) = payload.pointer("/repository/id").and_then(Value::as_i64)
	else {
		return Ok(Vec::new());
	};
	if action == "deleted" {
		return Ok(store::remove_repo(db, github_id).await?);
	}
	if action == "transferred" {
		let owner = text(payload, "/repository/owner/login");
		let org = text(payload, "/organization/login").or(owner);
		if owner.is_some() && owner != org {
			return Ok(store::remove_repo(db, github_id).await?);
		}
	}
	let Some(repo) = repo_of(state, payload).await? else {
		return Ok(Vec::new());
	};
	if matches!(action, "created" | "transferred") {
		store::queue_backfill(db, repo.id).await?;
	}
	if action == "privatized" {
		store::queue_access(db, Some(repo.id)).await?;
	}
	Ok(Vec::new())
}

fn listed_repos(payload: &Value, pointer: &str) -> Vec<RepoData> {
	payload
		.pointer(pointer)
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(repo_from_rest)
		.collect()
}

async fn add_repos(
	state: &ApiState,
	installation: i64,
	repos: Vec<RepoData>
) -> SupportResult<()> {
	for listed in repos {
		let Some(repo) = full_repo(state, installation, listed).await? else {
			continue;
		};
		let stored = save_repo(state, &repo, installation).await?;
		store::queue_backfill(&state.database, stored.id).await?;
		if stored.private {
			store::queue_access(&state.database, Some(stored.id)).await?;
		}
	}
	Ok(())
}

async fn full_repo(
	state: &ApiState,
	installation: i64,
	repo: RepoData
) -> SupportResult<Option<RepoData>> {
	if repo.archived.is_some() && repo.has_issues.is_some() {
		return Ok(Some(repo));
	}
	let path = format!("repos/{}", repo.full_name);
	match state
		.support_runtime
		.tracker()
		.github()
		.get_ok(installation, &path)
		.await
	{
		Ok(body) =>
			if let Some(full) =
				repo_from_rest(&body).filter(|full| full.github_id == repo.github_id)
			{
				return Ok(Some(full));
			},
		Err(error) => {
			tracing::warn!(%error, repo = repo.full_name, "couldn't read a repo's details");
		}
	}
	let known = GithubRepos::find()
		.filter(github_repos::Column::GithubId.eq(repo.github_id))
		.count(&state.database)
		.await?
		> 0;
	Ok(known.then_some(repo))
}

async fn installation(
	state: &ApiState,
	action: &str,
	payload: &Value
) -> SupportResult<Vec<Uuid>> {
	let Some(installation) = installation_of(payload) else {
		return Ok(Vec::new());
	};
	match action {
		"created" => {
			add_repos(state, installation, listed_repos(payload, "/repositories"))
				.await?;
			Ok(Vec::new())
		}
		"deleted" => {
			let repos = GithubRepos::find()
				.filter(github_repos::Column::InstallationId.eq(installation))
				.all(&state.database)
				.await?;
			let mut touched = Vec::new();
			for repo in repos {
				touched
					.extend(store::remove_repo(&state.database, repo.github_id).await?);
			}
			Ok(touched)
		}
		_ => Ok(Vec::new())
	}
}

async fn installation_repositories(
	state: &ApiState,
	action: &str,
	payload: &Value
) -> SupportResult<Vec<Uuid>> {
	let Some(installation) = installation_of(payload) else {
		return Ok(Vec::new());
	};
	match action {
		"added" => {
			add_repos(
				state,
				installation,
				listed_repos(payload, "/repositories_added")
			)
			.await?;
			Ok(Vec::new())
		}
		"removed" => {
			let mut touched = Vec::new();
			for repo in listed_repos(payload, "/repositories_removed") {
				touched
					.extend(store::remove_repo(&state.database, repo.github_id).await?);
			}
			Ok(touched)
		}
		_ => Ok(Vec::new())
	}
}

async fn label(
	state: &ApiState,
	action: &str,
	payload: &Value
) -> SupportResult<Vec<Uuid>> {
	let Some(repo) = repo_of(state, payload).await? else {
		return Ok(Vec::new());
	};
	let Some(name) = text(payload, "/label/name") else {
		return Ok(Vec::new());
	};
	let rows = match action {
		"edited" => {
			let Some(from) = text(payload, "/changes/name/from") else {
				return Ok(Vec::new());
			};
			state
				.database
				.query_all(statement(RENAME_LABEL_SQL, vec![
					repo.id.into(),
					from.into(),
					name.into(),
				]))
				.await?
		}
		"deleted" =>
			state
				.database
				.query_all(statement(DROP_LABEL_SQL, vec![repo.id.into(), name.into()]))
				.await?,
		_ => Vec::new()
	};
	let touched = ids_of(&rows);
	store::refresh_search(&state.database, &touched).await?;
	for row in &rows {
		if row.try_get::<bool>("", "open").unwrap_or(false)
			&& let Ok(id) = row.try_get::<Uuid>("", "id")
		{
			guess::queue(state, id, "labeled", Trigger::Debounced).await?;
		}
	}
	Ok(touched)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{Trigger, guess_trigger, pr_from_payload};

	#[test]
	fn guesses_follow_title_body_and_label_changes() {
		assert_eq!(guess_trigger("opened", &json!({})), Some(Trigger::Now));
		assert_eq!(
			guess_trigger("edited", &json!({"changes": {"title": {"from": "a"}}})),
			Some(Trigger::Debounced)
		);
		assert_eq!(
			guess_trigger("edited", &json!({"changes": {"milestone": {}}})),
			None
		);
		assert_eq!(
			guess_trigger("labeled", &json!({})),
			Some(Trigger::Debounced)
		);
		assert_eq!(guess_trigger("assigned", &json!({})), None);
	}

	#[test]
	fn webhook_prs_carry_draft_and_merge_state() {
		let pull = json!({
			"id": 5, "number": 9, "title": "Fix", "state": "open", "draft": true,
			"html_url": "https://github.com/a/b/pull/9", "user": {"login": "x"},
			"updated_at": "2026-12-01T00:00:00Z"
		});
		assert_eq!(pr_from_payload(&pull, 1).map(|pr| pr.state), Some("draft"));
		let mut merged = pull.clone();
		merged["merged"] = json!(true);
		merged["state"] = json!("closed");
		assert_eq!(
			pr_from_payload(&merged, 1).map(|pr| pr.state),
			Some("merged")
		);
	}
}
