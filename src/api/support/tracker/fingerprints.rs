use std::collections::{BTreeSet, HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{DateTime, FixedOffset};
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, DbBackend, DbErr, FromQueryResult, Statement, Value as SqlValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
	access::{Viewer, WRITE_ANY},
	list::Sql,
	rescore::rescore,
	routes::{IssueDetail, IssuePath, detail_of, visible_row},
	store::write_event
};
use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		crashes::{CrashFingerprint, crash_fingerprint},
		staff::{
			access::StaffGate,
			crashes::{CrashPage, crash_picks},
			views::user_names
		}
	}
};

const MAINTAINER: &str = "maintainer";
const HASH_CHARS: usize = 64;
const CODE_FENCE: &str = "```";
const CRASH_REPORT: &str = "---- Minecraft Crash Report ----";

const SYNC_ADD_SQL: &str = concat!(
	"INSERT INTO issue_fingerprints (issue_id, fingerprint, source) ",
	"SELECT DISTINCT $1::uuid, f, CASE WHEN f = ANY($2::text[]) THEN 'tickets' ELSE \
	 'github_body' END ",
	"FROM unnest($2::text[] || $3::text[]) f ON CONFLICT (issue_id, fingerprint) DO NOTHING"
);
const SYNC_DROP_SQL: &str = concat!(
	"DELETE FROM issue_fingerprints WHERE issue_id = $1 ",
	"AND source IN ('tickets', 'github_body') AND removed_at IS NULL ",
	"AND NOT (fingerprint = ANY($2::text[]) OR fingerprint = ANY($3::text[]))"
);
const SYNC_CRASH_SQL: &str = concat!(
	"UPDATE issue_fingerprints f SET exception = b.exception, frames = b.frames ",
	"FROM jsonb_to_recordset($2::jsonb) AS b(fingerprint text, exception text, frames text[]) ",
	"WHERE f.issue_id = $1 AND f.fingerprint = b.fingerprint ",
	"AND (f.exception IS DISTINCT FROM b.exception OR f.frames IS DISTINCT FROM b.frames)"
);
const SYNC_SOURCE_SQL: &str = concat!(
	"UPDATE issue_fingerprints SET source = CASE WHEN fingerprint = ANY($2::text[]) THEN ",
	"'tickets' ELSE 'github_body' END WHERE issue_id = $1 ",
	"AND source IN ('tickets', 'github_body') ",
	"AND (fingerprint = ANY($2::text[]) OR fingerprint = ANY($3::text[])) ",
	"AND source <> CASE WHEN fingerprint = ANY($2::text[]) THEN 'tickets' ELSE \
	 'github_body' END"
);
const ADD_SQL: &str = concat!(
	"INSERT INTO issue_fingerprints (issue_id, fingerprint, source, added_by) ",
	"VALUES ($1, $2, 'maintainer', $3) ON CONFLICT (issue_id, fingerprint) DO UPDATE ",
	"SET removed_at = NULL, removed_by = NULL, source = 'maintainer', added_by = $3 ",
	"WHERE issue_fingerprints.removed_at IS NOT NULL"
);
const REMOVE_SQL: &str = concat!(
	"UPDATE issue_fingerprints SET removed_at = now(), removed_by = $3 ",
	"WHERE issue_id = $1 AND fingerprint = $2 AND removed_at IS NULL"
);
const LISTED_SQL: &str = concat!(
	"SELECT f.fingerprint, f.source, f.added_by, f.removed_at, f.removed_by, ",
	"COALESCE(c.exception, f.exception) AS exception, ",
	"COALESCE(c.frames, f.frames, '{}') AS frames, ",
	"(SELECT count(*) FROM support_tickets t WHERE t.log_summary ->> 'fingerprint' = \
	 f.fingerprint) AS tickets ",
	"FROM issue_fingerprints f LEFT JOIN support_crash_fingerprints c ON c.fingerprint = \
	 f.fingerprint ",
	"WHERE f.issue_id = $1 ORDER BY f.removed_at IS NOT NULL, tickets DESC, f.created_at"
);
const MATCH_SQL: &str = concat!(
	"SELECT g.id, r.full_name AS repo, g.number, g.title, g.support_issue_id ",
	"FROM issue_fingerprints f JOIN github_issues g ON g.id = f.issue_id ",
	"JOIN github_repos r ON r.id = g.repo_id ",
	"WHERE f.fingerprint = $1 AND f.removed_at IS NULL AND g.state = 'open' ",
	"AND g.gone_at IS NULL AND r.removed_at IS NULL AND lower(r.full_name) = ANY($2::text[]) ",
	"ORDER BY (SELECT count(*) FROM support_tickets k WHERE k.id IN (SELECT l.ticket_id ",
	"FROM support_ticket_issues l WHERE l.issue_id = g.support_issue_id) ",
	"OR k.incident_id IN (SELECT i.id FROM support_incidents i WHERE ",
	incident_url_matches!(),
	")) DESC, g.github_created_at, g.id LIMIT 1"
);

const REMOVED_SQL: &str = concat!(
	"SELECT 1 AS removed FROM issue_fingerprints f JOIN github_issues g ON g.id = f.issue_id ",
	"WHERE g.support_issue_id = $1 AND f.fingerprint = $2 AND f.removed_at IS NOT NULL"
);
const RESTORE_SQL: &str = concat!(
	"UPDATE issue_fingerprints f SET removed_at = NULL, removed_by = NULL, ",
	"source = 'maintainer', added_by = $3 FROM github_issues g ",
	"WHERE g.id = f.issue_id AND g.support_issue_id = $1 AND f.fingerprint = $2 ",
	"AND f.removed_at IS NOT NULL RETURNING f.issue_id AS id"
);

type WriteGate = StaffGate<WRITE_ANY>;

pub(super) fn normalized(fingerprint: &str) -> Option<String> {
	let fingerprint = fingerprint.trim().to_ascii_lowercase();
	(fingerprint.len() == HASH_CHARS
		&& fingerprint.chars().all(|character| character.is_ascii_hexdigit()))
	.then_some(fingerprint)
}

pub(super) fn of_tickets<'a>(summaries: impl IntoIterator<Item = Option<&'a Value>>) -> Vec<String> {
	summaries
		.into_iter()
		.flatten()
		.filter_map(|summary| summary.get("fingerprint").and_then(Value::as_str))
		.filter_map(normalized)
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect()
}

fn reports(part: &str) -> Vec<&str> {
	let mut cuts: Vec<usize> = part.match_indices(CRASH_REPORT).map(|(at, _)| at).collect();
	cuts.insert(0, 0);
	cuts.push(part.len());
	cuts.dedup();
	cuts.windows(2).map(|range| &part[range[0]..range[1]]).collect()
}

pub(super) fn of_body(body: &str, packages: &[String]) -> Vec<CrashFingerprint> {
	let mut seen = BTreeSet::new();
	body.split(CODE_FENCE)
		.flat_map(reports)
		.filter_map(|chunk| crash_fingerprint(chunk, packages))
		.filter(|crash| seen.insert(crash.fingerprint.clone()))
		.collect()
}

fn statement(sql: &str, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

pub(super) async fn sync(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	tickets: &[String],
	crashes: &[CrashFingerprint]
) -> Result<(), DbErr> {
	let body: Vec<String> = crashes.iter().map(|crash| crash.fingerprint.clone()).collect();
	let values = || -> Vec<SqlValue> {
		vec![issue_id.into(), tickets.to_vec().into(), body.clone().into()]
	};
	if !tickets.is_empty() || !body.is_empty() {
		db.execute(statement(SYNC_ADD_SQL, values())).await?;
	}
	db.execute(statement(SYNC_DROP_SQL, values())).await?;
	db.execute(statement(SYNC_SOURCE_SQL, values())).await?;
	if !crashes.is_empty() {
		let facts: Vec<Value> = crashes
			.iter()
			.map(|crash| {
				json!({
					"fingerprint": crash.fingerprint,
					"exception": crash.exception,
					"frames": crash.frames
				})
			})
			.collect();
		db.execute(statement(SYNC_CRASH_SQL, vec![
			issue_id.into(),
			Value::Array(facts).into(),
		]))
		.await?;
	}
	Ok(())
}

#[derive(Debug, Clone, FromQueryResult)]
pub(in crate::api) struct FingerprintMatch {
	pub(in crate::api) id: Uuid,
	pub(in crate::api) repo: String,
	pub(in crate::api) number: i32,
	pub(in crate::api) title: String,
	pub(in crate::api) support_issue_id: Option<Uuid>
}

pub(in crate::api) async fn matching_issue(
	db: &impl ConnectionTrait,
	fingerprint: &str,
	repos: &[String]
) -> Result<Option<FingerprintMatch>, DbErr> {
	let Some(fingerprint) = normalized(fingerprint) else {
		return Ok(None);
	};
	let repos: Vec<String> = repos.iter().map(|repo| repo.trim().to_ascii_lowercase()).collect();
	FingerprintMatch::find_by_statement(statement(MATCH_SQL, vec![
		fingerprint.into(),
		repos.into(),
	]))
	.one(db)
	.await
}

pub(in crate::api) async fn removed_from(
	db: &impl ConnectionTrait,
	support_issue_id: Uuid,
	fingerprint: &str
) -> Result<bool, DbErr> {
	let Some(fingerprint) = normalized(fingerprint) else {
		return Ok(false);
	};
	Ok(db
		.query_one(statement(REMOVED_SQL, vec![
			support_issue_id.into(),
			fingerprint.into(),
		]))
		.await?
		.is_some())
}

pub(in crate::api) async fn restore_linked(
	state: &ApiState,
	support_issue_id: Uuid,
	fingerprint: &str,
	user_id: i32
) -> Result<(), DbErr> {
	let Some(fingerprint) = normalized(fingerprint) else {
		return Ok(());
	};
	let db = &state.database;
	let restored: Vec<Uuid> =
		HiddenIssue::find_by_statement(statement(RESTORE_SQL, vec![
			support_issue_id.into(),
			fingerprint.clone().into(),
			user_id.into(),
		]))
		.all(db)
		.await?
		.into_iter()
		.map(|issue| issue.id)
		.collect();
	for issue_id in &restored {
		write_event(
			db,
			*issue_id,
			Some(user_id),
			"fingerprint_added",
			json!({ "fingerprint": fingerprint, "source": MAINTAINER })
		)
		.await?;
	}
	if !restored.is_empty() {
		state.support_runtime.tracker().mark_dirty(restored);
	}
	Ok(())
}

#[derive(Debug, FromQueryResult)]
struct ListedRow {
	fingerprint: String,
	source: String,
	added_by: Option<i32>,
	removed_at: Option<DateTime<FixedOffset>>,
	removed_by: Option<i32>,
	exception: Option<String>,
	frames: Vec<String>,
	tickets: i64
}

#[derive(Debug, FromQueryResult)]
struct ElsewhereRow {
	fingerprint: String,
	issue: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct FingerprintUser {
	id: i32,
	username: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct FingerprintView {
	fingerprint: String,
	source: String,
	added_by: Option<FingerprintUser>,
	removed: bool,
	removed_at: Option<DateTime<FixedOffset>>,
	removed_by: Option<FingerprintUser>,
	exception: Option<String>,
	frames: Vec<String>,
	tickets: i64,
	matches_here: bool,
	matched_issue: Option<String>,
	also_on: Vec<String>
}

pub(super) async fn listed(
	state: &ApiState,
	viewer: &Viewer,
	issue_id: Uuid
) -> Result<Vec<FingerprintView>, DbErr> {
	let db = &state.database;
	let rows = ListedRow::find_by_statement(statement(LISTED_SQL, vec![issue_id.into()]))
		.all(db)
		.await?;
	if rows.is_empty() {
		return Ok(Vec::new());
	}
	let people: Vec<i32> = rows
		.iter()
		.flat_map(|row| [row.added_by, row.removed_by])
		.flatten()
		.collect();
	let names = user_names(db, people).await?;
	let user = |id: Option<i32>| {
		id.map(|id| FingerprintUser {
			id,
			username: names.get(&id).cloned()
		})
	};
	let wanted: Vec<String> = rows.iter().map(|row| row.fingerprint.clone()).collect();
	let mut sql = Sql::default();
	let prints = sql.bind(wanted);
	let issue = sql.bind(issue_id);
	let visible = sql.visible(viewer);
	let text = format!(
		"SELECT f.fingerprint, r.full_name || '#' || g.number AS issue FROM \
		 issue_fingerprints f JOIN github_issues g ON g.id = f.issue_id JOIN github_repos \
		 r ON r.id = g.repo_id WHERE f.fingerprint = ANY({prints}) AND f.issue_id <> \
		 {issue} AND f.removed_at IS NULL AND g.state = 'open' AND {visible} ORDER BY \
		 r.full_name, g.number"
	);
	let mut elsewhere: HashMap<String, Vec<String>> = HashMap::new();
	for row in ElsewhereRow::find_by_statement(sql.statement(&text))
		.all(db)
		.await?
	{
		elsewhere.entry(row.fingerprint).or_default().push(row.issue);
	}
	let repos = state.settings.get().support.github_repos.clone();
	let mut views = Vec::with_capacity(rows.len());
	for row in rows {
		let also_on = elsewhere.remove(&row.fingerprint).unwrap_or_default();
		let found = matching_issue(db, &row.fingerprint, &repos).await?;
		let matches_here = found.as_ref().is_some_and(|found| found.id == issue_id);
		let matched_issue = found
			.map(|found| format!("{}#{}", found.repo, found.number))
			.filter(|issue| matches_here || also_on.contains(issue));
		views.push(FingerprintView {
			fingerprint: row.fingerprint,
			source: row.source,
			added_by: user(row.added_by),
			removed: row.removed_at.is_some(),
			removed_at: row.removed_at,
			removed_by: user(row.removed_by),
			exception: row.exception,
			frames: row.frames,
			tickets: row.tickets,
			matches_here,
			matched_issue,
			also_on
		});
	}
	Ok(views)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct FingerprintPath {
	id: Uuid,
	fingerprint: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PicksQuery {
	cursor: Option<String>
}

#[derive(Debug, FromQueryResult)]
struct HiddenIssue {
	id: Uuid
}

async fn change(
	state: &ApiState,
	gate: &WriteGate,
	path: FingerprintPath,
	add: bool
) -> SupportResult<Json<IssueDetail>> {
	let fingerprint = normalized(&path.fingerprint).ok_or_else(|| {
		SupportError::invalid("A crash fingerprint is 64 hexadecimal characters")
	})?;
	let viewer = Viewer::of(&state.database, &gate.0).await?;
	let row = visible_row(state, &viewer, path.id).await?;
	if !viewer.can_manage(row.project_id) {
		return Err(SupportError::Forbidden(
			"Only maintainers of this issue's project or MANAGE_ISSUES holders can \
			 change its crash fingerprints"
		));
	}
	let db = &state.database;
	let values = vec![
		path.id.into(),
		fingerprint.clone().into(),
		viewer.user_id.into(),
	];
	let changed = db
		.execute(statement(if add { ADD_SQL } else { REMOVE_SQL }, values))
		.await?
		.rows_affected()
		> 0;
	if !add && !changed {
		let known = db
			.query_one(statement(
				"SELECT 1 FROM issue_fingerprints WHERE issue_id = $1 AND fingerprint = $2",
				vec![path.id.into(), fingerprint.clone().into()]
			))
			.await?;
		if known.is_none() {
			return Err(SupportError::NotFound);
		}
	}
	if changed {
		let kind = if add {
			"fingerprint_added"
		} else {
			"fingerprint_removed"
		};
		write_event(
			db,
			path.id,
			Some(viewer.user_id),
			kind,
			json!({ "fingerprint": fingerprint, "source": MAINTAINER })
		)
		.await?;
		if let Err(error) = rescore(state, &[path.id]).await {
			tracing::warn!(%error, issue_id = %path.id, "couldn't rescore an issue after a fingerprint change");
			state.support_runtime.tracker().mark_dirty([path.id]);
		}
		tracing::info!(by = viewer.user_id, issue_id = %path.id, kind, "Changed an issue's crash fingerprints");
	}
	Ok(Json(detail_of(state, &viewer, path.id).await?))
}

pub(super) fn add_doc(op: TransformOperation) -> TransformOperation {
	op.id("addIssueFingerprint")
		.summary("Add a crash fingerprint to an issue")
		.description(
			"`fingerprint` is the 64-character SHA-256 from a ticket's log summary or \
			 the Crashes page. New tickets with it get this issue as their matching \
			 issue. Adding one that was removed brings it back. Needs `MANAGE_ISSUES`, \
			 or `SUPPORT_DEV` as a maintainer of the issue's project."
		)
		.tag("issues")
}

pub(super) async fn add(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<FingerprintPath>
) -> SupportResult<Json<IssueDetail>> {
	change(&state, &gate, path, true).await
}

pub(super) fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("removeIssueFingerprint")
		.summary("Not this bug: take a crash fingerprint off an issue")
		.description(
			"The fingerprint stays removed, so linked tickets and the issue body don't \
			 bring it back. 404 when the issue never had it. Same rights as adding one."
		)
		.tag("issues")
}

pub(super) async fn remove(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<FingerprintPath>
) -> SupportResult<Json<IssueDetail>> {
	change(&state, &gate, path, false).await
}

pub(super) fn picks_doc(op: TransformOperation) -> TransformOperation {
	op.id("listIssueCrashPicks")
		.summary("Crashes to pick from when adding a fingerprint to an issue")
		.description(
			"The Crashes page list for the issue's project, shaped like \
			 `listSupportCrashes`, for the drawer's Pick from Crashes. With no project it \
			 lists every project's crashes. Ignored crashes are left out until they come \
			 back, `newest_ticket_id` is always null, and `issue` is null when it points \
			 at an issue the caller can't see. `cursor` is the `next_cursor` of the \
			 previous page. Same rights as adding a fingerprint."
		)
		.tag("issues")
}

pub(super) async fn picks(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>,
	Query(query): Query<PicksQuery>
) -> SupportResult<Json<CrashPage>> {
	let db = &state.database;
	let viewer = Viewer::of(db, &gate.0).await?;
	let row = visible_row(&state, &viewer, path.id).await?;
	if !viewer.can_manage(row.project_id) {
		return Err(SupportError::Forbidden(
			"Only maintainers of this issue's project or MANAGE_ISSUES holders can \
			 change its crash fingerprints"
		));
	}
	let mut page = crash_picks(db, row.project_id, query.cursor.as_deref()).await?;
	let ids = page.issue_ids();
	if !ids.is_empty() {
		let mut sql = Sql::default();
		let ids = sql.bind(ids);
		let visible = sql.visible(&viewer);
		let text = format!(
			"SELECT g.support_issue_id AS id FROM github_issues g JOIN github_repos r ON \
			 r.id = g.repo_id WHERE g.support_issue_id = ANY({ids}) AND NOT \
			 COALESCE({visible}, false)"
		);
		let hidden: HashSet<Uuid> = HiddenIssue::find_by_statement(sql.statement(&text))
			.all(db)
			.await?
			.into_iter()
			.map(|issue| issue.id)
			.collect();
		page.hide_issues(&hidden);
	}
	Ok(Json(page))
}
