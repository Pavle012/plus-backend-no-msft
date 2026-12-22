use chrono::{TimeDelta, Utc};
use entities::{github_issues, github_repos, issue_events, prelude::*};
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
	Value as SqlValue,
	sea_query::Expr
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::model::{IssueData, PrData, RepoData};
use crate::api::mcp::audit::stamp_event;

pub(super) const GONE_DELETED: &str = "deleted";
pub(super) const GONE_TRANSFERRED: &str = "transferred_out";
pub(super) const GONE_REPO: &str = "repo_removed";
pub(super) const PURGE_AFTER: TimeDelta = TimeDelta::days(30);

const UPSERT_REPO_SQL: &str = concat!(
	"INSERT INTO github_repos (id, github_id, node_id, owner, name, full_name, private, ",
	"archived, has_issues, installation_id) VALUES ($1, $2, $3, $4, $5, $6, $7, ",
	"COALESCE($8, false), COALESCE($9, true), $10) ",
	"ON CONFLICT (github_id) DO UPDATE SET node_id = CASE WHEN EXCLUDED.node_id = '' ",
	"THEN github_repos.node_id ELSE EXCLUDED.node_id END, owner = EXCLUDED.owner, ",
	"name = EXCLUDED.name, full_name = EXCLUDED.full_name, private = EXCLUDED.private, ",
	"archived = COALESCE($8, github_repos.archived), ",
	"has_issues = COALESCE($9, github_repos.has_issues), ",
	"installation_id = EXCLUDED.installation_id, removed_at = NULL, updated_at = now() ",
	"RETURNING id"
);
const RENAME_INCIDENTS_SQL: &str = concat!(
	"UPDATE support_incidents i SET github_issue_url = ",
	"'https://github.com/' || $2 || '/issues/' || g.number FROM github_issues g ",
	"WHERE g.repo_id = $3 AND rtrim(lower(i.github_issue_url), '/') = ",
	"lower('https://github.com/' || $1 || '/issues/' || g.number)"
);
const MOVE_INCIDENTS_SQL: &str = concat!(
	"UPDATE support_incidents SET github_issue_url = $2 ",
	"WHERE rtrim(lower(github_issue_url), '/') = lower($1)"
);
const RESTORE_REPO_ISSUES_SQL: &str = concat!(
	"UPDATE github_issues SET gone_at = NULL, gone_reason = NULL, updated_at = now() ",
	"WHERE repo_id = $1 AND gone_reason = $2 RETURNING id"
);
const PROJECT_OF_REPOS_SQL: &str = concat!(
	"WITH matched AS (SELECT r.id, (SELECT CASE WHEN count(*) = 1 THEN \
	 (array_agg(p.id))[1] END ",
	"FROM support_projects p WHERE lower(p.github_repo) = lower(r.full_name)) AS \
	 project_id ",
	"FROM github_repos r) UPDATE github_repos r SET project_id = matched.project_id, ",
	"updated_at = now() FROM matched WHERE r.id = matched.id ",
	"AND r.project_id IS DISTINCT FROM matched.project_id"
);
const PROJECT_OF_ISSUES_SQL: &str = concat!(
	"WITH wanted AS (SELECT g.id, COALESCE(s.project_id, r.project_id) AS project_id ",
	"FROM github_issues g JOIN github_repos r ON r.id = g.repo_id ",
	"LEFT JOIN support_issues s ON s.id = g.support_issue_id) ",
	"UPDATE github_issues g SET project_id = wanted.project_id, updated_at = now() ",
	"FROM wanted WHERE g.id = wanted.id AND g.project_id IS DISTINCT FROM \
	 wanted.project_id ",
	"RETURNING g.id"
);
const UPSERT_ISSUE_SQL: &str = concat!(
	"WITH old AS (SELECT state, gone_reason, title, body, labels FROM github_issues ",
	"WHERE github_id = $2) ",
	"INSERT INTO github_issues (id, github_id, node_id, repo_id, number, title, body, ",
	"body_truncated, author_login, state, state_reason, issue_type, labels, \
	 assignee_logins, ",
	"comments_count, project_id, github_created_at, github_updated_at, closed_at, ",
	"last_comment_at, last_activity_at, reactions_up) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, \
	 $10, $11, ",
	"$12, $13, $14, $15, (SELECT project_id FROM github_repos WHERE id = $4), $16, $17, \
	 $18, ",
	"$19, GREATEST($17, $19), COALESCE($20, 0)) ",
	"ON CONFLICT (github_id) DO UPDATE SET node_id = EXCLUDED.node_id, ",
	"repo_id = EXCLUDED.repo_id, number = EXCLUDED.number, title = EXCLUDED.title, ",
	"body = EXCLUDED.body, body_truncated = EXCLUDED.body_truncated, ",
	"author_login = EXCLUDED.author_login, state = EXCLUDED.state, ",
	"state_reason = EXCLUDED.state_reason, issue_type = EXCLUDED.issue_type, ",
	"labels = EXCLUDED.labels, assignee_logins = EXCLUDED.assignee_logins, ",
	"comments_count = EXCLUDED.comments_count, ",
	"reactions_up = COALESCE($20, github_issues.reactions_up), ",
	"github_created_at = EXCLUDED.github_created_at, ",
	"github_updated_at = EXCLUDED.github_updated_at, closed_at = EXCLUDED.closed_at, ",
	"last_comment_at = GREATEST(github_issues.last_comment_at, \
	 EXCLUDED.last_comment_at), ",
	"last_activity_at = GREATEST(github_issues.last_activity_at, \
	 EXCLUDED.last_activity_at), ",
	"gone_at = NULL, gone_reason = NULL, synced_at = now(), updated_at = now() ",
	"WHERE EXCLUDED.github_updated_at >= github_issues.github_updated_at ",
	"OR github_issues.gone_at IS NOT NULL ",
	"RETURNING id, (SELECT state FROM old) AS old_state, state, ",
	"(SELECT gone_reason FROM old) AS old_gone_reason, ",
	"((SELECT title FROM old) IS DISTINCT FROM title ",
	"OR (SELECT body FROM old) IS DISTINCT FROM body ",
	"OR (SELECT labels FROM old) IS DISTINCT FROM labels) AS inputs_changed"
);
const SEARCH_SQL: &str = concat!(
	"UPDATE github_issues g SET search = setweight(to_tsvector('simple', g.title), 'A') \
	 || ",
	"setweight(to_tsvector('simple', array_to_string(g.labels, ' ')), 'B') || ",
	"setweight(to_tsvector('simple', COALESCE((SELECT a.summary FROM issue_ai_guesses a ",
	"WHERE a.issue_id = g.id), '')), 'B') || ",
	"setweight(to_tsvector('simple', g.body), 'C') WHERE g.id = ANY($1)"
);
const PR_ROWS_SQL: &str = concat!(
	"INSERT INTO github_issue_prs (issue_id, pr_github_id, pr_repo_id, pr_number, \
	 title, ",
	"state, url, author_login, pr_updated_at) SELECT $1, $2, r.id, $3, $4, $5, $6, $7, \
	 $8 ",
	"FROM github_repos r WHERE r.github_id = $9 ",
	"ON CONFLICT (issue_id, pr_github_id) DO UPDATE SET pr_repo_id = \
	 EXCLUDED.pr_repo_id, ",
	"pr_number = EXCLUDED.pr_number, title = EXCLUDED.title, state = EXCLUDED.state, ",
	"url = EXCLUDED.url, author_login = EXCLUDED.author_login, ",
	"pr_updated_at = EXCLUDED.pr_updated_at"
);

#[derive(Debug, Clone, FromQueryResult)]
struct Upserted {
	id: Uuid,
	old_state: Option<String>,
	state: String,
	old_gone_reason: Option<String>,
	inputs_changed: bool
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IssueChange {
	Opened,
	Reopened,
	Closed,
	Same,
	Stale
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Stored {
	pub(super) id: Uuid,
	pub(super) change: IssueChange,
	pub(super) inputs_changed: bool
}

fn statement(sql: &str, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

#[derive(Debug, Clone)]
pub(super) struct SavedRepo {
	pub(super) repo: github_repos::Model,
	pub(super) touched: Vec<Uuid>
}

pub(super) async fn upsert_repo(
	db: &impl ConnectionTrait,
	repo: &RepoData,
	installation: i64
) -> Result<SavedRepo, DbErr> {
	let before = GithubRepos::find()
		.filter(github_repos::Column::GithubId.eq(repo.github_id))
		.one(db)
		.await?;
	let row = db
		.query_one(statement(UPSERT_REPO_SQL, vec![
			Uuid::now_v7().into(),
			repo.github_id.into(),
			repo.node_id.clone().into(),
			repo.owner.clone().into(),
			repo.name.clone().into(),
			repo.full_name.clone().into(),
			repo.private.into(),
			repo.archived.into(),
			repo.has_issues.into(),
			installation.into(),
		]))
		.await?
		.ok_or(DbErr::RecordNotInserted)?;
	let id: Uuid = row.try_get("", "id")?;
	if let Some(old) = before.as_ref().filter(|old| old.full_name != repo.full_name) {
		db.execute(statement(RENAME_INCIDENTS_SQL, vec![
			old.full_name.clone().into(),
			repo.full_name.clone().into(),
			id.into(),
		]))
		.await?;
	}
	let mut touched = Vec::new();
	let restored = before.as_ref().is_some_and(|old| old.removed_at.is_some());
	if restored {
		let rows = db
			.query_all(statement(RESTORE_REPO_ISSUES_SQL, vec![
				id.into(),
				GONE_REPO.into(),
			]))
			.await?;
		for row in rows {
			let issue: Uuid = row.try_get("", "id")?;
			write_event(db, issue, None, "restored", json!({ "reason": GONE_REPO }))
				.await?;
			touched.push(issue);
		}
	}
	let issues_back = before
		.as_ref()
		.is_some_and(|old| !old.has_issues && repo.has_issues == Some(true));
	if restored || issues_back {
		queue_backfill(db, id).await?;
	}
	if before
		.as_ref()
		.is_none_or(|old| !old.full_name.eq_ignore_ascii_case(&repo.full_name))
	{
		touched.extend(derive_projects(db).await?);
	}
	let repo = GithubRepos::find_by_id(id)
		.one(db)
		.await?
		.ok_or(DbErr::RecordNotFound("github repo".to_owned()))?;
	Ok(SavedRepo { repo, touched })
}

pub(super) async fn derive_projects(
	db: &impl ConnectionTrait
) -> Result<Vec<Uuid>, DbErr> {
	db.execute(statement(PROJECT_OF_REPOS_SQL, Vec::new()))
		.await?;
	let rows = db
		.query_all(statement(PROJECT_OF_ISSUES_SQL, Vec::new()))
		.await?;
	rows.iter().map(|row| row.try_get("", "id")).collect()
}

pub(super) async fn remove_repo(
	db: &impl ConnectionTrait,
	github_id: i64
) -> Result<Vec<Uuid>, DbErr> {
	let Some(repo) = GithubRepos::find()
		.filter(github_repos::Column::GithubId.eq(github_id))
		.one(db)
		.await?
	else {
		return Ok(Vec::new());
	};
	let now = Utc::now().fixed_offset();
	if repo.removed_at.is_none() {
		let mut active: github_repos::ActiveModel = repo.clone().into();
		active.removed_at = Set(Some(now));
		active.updated_at = Set(now);
		active.update(db).await?;
	}
	let gone: Vec<github_issues::Model> = GithubIssues::find()
		.filter(github_issues::Column::RepoId.eq(repo.id))
		.filter(github_issues::Column::GoneAt.is_null())
		.all(db)
		.await?;
	let ids: Vec<Uuid> = gone.iter().map(|issue| issue.id).collect();
	for issue in gone {
		mark_gone(db, issue, GONE_REPO).await?;
	}
	Ok(ids)
}

pub(super) async fn upsert_issue(
	db: &impl ConnectionTrait,
	repo: &github_repos::Model,
	issue: &IssueData
) -> Result<Stored, DbErr> {
	db.execute(statement(
		"DELETE FROM github_issues WHERE repo_id = $1 AND number = $2 AND github_id <> \
		 $3 AND gone_at IS NOT NULL",
		vec![repo.id.into(), issue.number.into(), issue.github_id.into()]
	))
	.await?;
	let row = db
		.query_one(statement(UPSERT_ISSUE_SQL, vec![
			Uuid::now_v7().into(),
			issue.github_id.into(),
			issue.node_id.clone().into(),
			repo.id.into(),
			issue.number.into(),
			issue.title.clone().into(),
			issue.body.clone().into(),
			issue.body_truncated.into(),
			issue.author_login.clone().into(),
			(if issue.open { "open" } else { "closed" }).into(),
			issue.state_reason.clone().into(),
			issue.issue_type.clone().into(),
			issue.labels.clone().into(),
			issue.assignees.clone().into(),
			issue.comments_count.into(),
			issue.created_at.into(),
			issue.updated_at.into(),
			issue.closed_at.into(),
			issue.last_comment_at.into(),
			issue.reactions_up.into(),
		]))
		.await?;
	let Some(row) = row else {
		let id = GithubIssues::find()
			.filter(github_issues::Column::GithubId.eq(issue.github_id))
			.one(db)
			.await?
			.map(|row| row.id)
			.ok_or(DbErr::RecordNotFound("github issue".to_owned()))?;
		return Ok(Stored {
			id,
			change: IssueChange::Stale,
			inputs_changed: false
		});
	};
	let upserted = Upserted::from_query_result(&row, "")?;
	let change = match (upserted.old_state.as_deref(), upserted.state.as_str()) {
		(None, _) => IssueChange::Opened,
		(Some("closed"), "open") => IssueChange::Reopened,
		(Some("open"), "closed") => IssueChange::Closed,
		_ => IssueChange::Same
	};
	if let Some(reason) = &upserted.old_gone_reason {
		write_event(
			db,
			upserted.id,
			None,
			"restored",
			json!({ "reason": reason })
		)
		.await?;
	}
	if let Some(prs) = &issue.closing_prs {
		replace_issue_prs(db, upserted.id, prs).await?;
	}
	refresh_search(db, &[upserted.id]).await?;
	Ok(Stored {
		id: upserted.id,
		change,
		inputs_changed: upserted.inputs_changed
	})
}

async fn insert_pr(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	pr: &PrData
) -> Result<(), DbErr> {
	db.execute(statement(PR_ROWS_SQL, vec![
		issue_id.into(),
		pr.github_id.into(),
		pr.number.into(),
		pr.title.clone().into(),
		pr.state.into(),
		pr.url.clone().into(),
		pr.author_login.clone().into(),
		pr.updated_at.into(),
		pr.repo_github_id.into(),
	]))
	.await?;
	Ok(())
}

pub(super) async fn replace_issue_prs(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	prs: &[PrData]
) -> Result<(), DbErr> {
	db.execute(statement(
		"DELETE FROM github_issue_prs WHERE issue_id = $1",
		vec![issue_id.into()]
	))
	.await?;
	for pr in prs {
		insert_pr(db, issue_id, pr).await?;
	}
	Ok(())
}

pub(super) async fn replace_pr_links(
	db: &impl ConnectionTrait,
	pr: &PrData,
	issue_github_ids: &[i64]
) -> Result<Vec<Uuid>, DbErr> {
	let before = db
		.query_all(statement(
			"DELETE FROM github_issue_prs WHERE pr_github_id = $1 RETURNING issue_id",
			vec![pr.github_id.into()]
		))
		.await?;
	let mut touched: Vec<Uuid> = before
		.iter()
		.filter_map(|row| row.try_get("", "issue_id").ok())
		.collect();
	let issues = GithubIssues::find()
		.filter(github_issues::Column::GithubId.is_in(issue_github_ids.to_vec()))
		.all(db)
		.await?;
	for issue in issues {
		insert_pr(db, issue.id, pr).await?;
		touched.push(issue.id);
	}
	touched.sort_unstable();
	touched.dedup();
	Ok(touched)
}

pub(super) async fn refresh_search(
	db: &impl ConnectionTrait,
	ids: &[Uuid]
) -> Result<(), DbErr> {
	if ids.is_empty() {
		return Ok(());
	}
	db.execute(statement(SEARCH_SQL, vec![ids.to_vec().into()]))
		.await?;
	Ok(())
}

pub(super) fn via_of(data: Value) -> (String, Option<String>, Value) {
	let stamped = stamp_event(data);
	let via = stamped
		.get("via")
		.and_then(Value::as_str)
		.filter(|via| *via == "mcp")
		.unwrap_or("panel")
		.to_owned();
	let client = stamped
		.get("client")
		.and_then(Value::as_str)
		.map(str::to_owned);
	(via, client, stamped)
}

pub(super) async fn write_event(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	actor: Option<i32>,
	kind: &str,
	data: Value
) -> Result<(), DbErr> {
	let (via, client, data) = match actor {
		Some(_) => via_of(data),
		None => ("system".to_owned(), None, data)
	};
	issue_events::ActiveModel {
		issue_id: Set(issue_id),
		actor_user_id: Set(actor),
		via: Set(via),
		client_name: Set(client),
		kind: Set(kind.to_owned()),
		data: Set(data),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	}
	.insert(db)
	.await?;
	Ok(())
}

pub(super) async fn mark_gone(
	db: &impl ConnectionTrait,
	issue: github_issues::Model,
	reason: &str
) -> Result<(), DbErr> {
	if issue.gone_at.is_some() {
		return Ok(());
	}
	let id = issue.id;
	let now = Utc::now().fixed_offset();
	let mut active: github_issues::ActiveModel = issue.into();
	active.gone_at = Set(Some(now));
	active.gone_reason = Set(Some(reason.to_owned()));
	active.updated_at = Set(now);
	active.update(db).await?;
	IssueScores::delete_by_id(id).exec(db).await?;
	write_event(db, id, None, "gone", json!({ "reason": reason })).await
}

pub(super) async fn transfer(
	db: &impl ConnectionTrait,
	row: github_issues::Model,
	to_repo: &github_repos::Model,
	new_github_id: i64,
	new_node_id: &str,
	new_number: i32
) -> Result<Uuid, DbErr> {
	let from_repo = GithubRepos::find_by_id(row.repo_id).one(db).await?;
	db.execute(statement(
		"DELETE FROM github_issues WHERE (github_id = $1 OR (repo_id = $2 AND number = \
		 $3)) AND id <> $4",
		vec![
			new_github_id.into(),
			to_repo.id.into(),
			new_number.into(),
			row.id.into(),
		]
	))
	.await?;
	let id = row.id;
	let mut refs = row.previous_refs.as_array().cloned().unwrap_or_default();
	let old_name = from_repo.map(|repo| repo.full_name).unwrap_or_default();
	refs.push(json!({
		"repo_full_name": old_name,
		"number": row.number,
		"until": Utc::now()
	}));
	let old_number = row.number;
	let mut active: github_issues::ActiveModel = row.into();
	active.repo_id = Set(to_repo.id);
	active.github_id = Set(new_github_id);
	if !new_node_id.is_empty() {
		active.node_id = Set(new_node_id.to_owned());
	}
	active.number = Set(new_number);
	active.previous_refs = Set(Value::Array(refs));
	active.gone_at = Set(None);
	active.gone_reason = Set(None);
	active.updated_at = Set(Utc::now().fixed_offset());
	active.update(db).await?;
	if !old_name.is_empty() {
		let old_url = format!("https://github.com/{old_name}/issues/{old_number}");
		let new_url =
			format!("https://github.com/{}/issues/{new_number}", to_repo.full_name);
		db.execute(statement(MOVE_INCIDENTS_SQL, vec![
			old_url.into(),
			new_url.into(),
		]))
		.await?;
	}
	write_event(
		db,
		id,
		None,
		"transferred",
		json!({
			"from": { "repo": old_name, "number": old_number },
			"to": { "repo": to_repo.full_name, "number": new_number }
		})
	)
	.await?;
	Ok(id)
}

pub(super) async fn purge(db: &impl ConnectionTrait) -> Result<u64, DbErr> {
	let cutoff = (Utc::now() - PURGE_AFTER).fixed_offset();
	let issues = GithubIssues::delete_many()
		.filter(github_issues::Column::GoneAt.lt(cutoff))
		.exec(db)
		.await?
		.rows_affected;
	let repos = GithubRepos::delete_many()
		.filter(github_repos::Column::RemovedAt.lt(cutoff))
		.exec(db)
		.await?
		.rows_affected;
	Ok(issues + repos)
}

pub(super) async fn find_issue(
	db: &impl ConnectionTrait,
	repo_full_name: &str,
	number: i32
) -> Result<Option<github_issues::Model>, DbErr> {
	GithubIssues::find()
		.filter(Expr::cust_with_values(
			concat!(
				"github_issues.repo_id IN (SELECT id FROM github_repos ",
				"WHERE lower(full_name) = lower($1))"
			),
			[repo_full_name.to_owned()]
		))
		.filter(github_issues::Column::Number.eq(number))
		.one(db)
		.await
}

pub(super) async fn find_repo(
	db: &impl ConnectionTrait,
	full_name: &str
) -> Result<Option<github_repos::Model>, DbErr> {
	GithubRepos::find()
		.filter(Expr::cust_with_values(
			"lower(github_repos.full_name) = lower($1)",
			[full_name.to_owned()]
		))
		.one(db)
		.await
}

pub(super) async fn queue_backfill(
	db: &impl ConnectionTrait,
	repo_id: Uuid
) -> Result<(), DbErr> {
	db.execute(statement(
		"UPDATE github_repos SET issues_synced_at = NULL WHERE id = $1",
		vec![repo_id.into()]
	))
	.await?;
	Ok(())
}

pub(super) async fn queue_access(
	db: &impl ConnectionTrait,
	repo_id: Option<Uuid>
) -> Result<(), DbErr> {
	db.execute(statement(
		"UPDATE github_repos SET access_synced_at = NULL WHERE private AND ($1::uuid IS \
		 NULL OR id = $1)",
		vec![repo_id.into()]
	))
	.await?;
	Ok(())
}
