use std::collections::{BTreeMap, HashSet};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with, put_with}
	},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{DateTime, FixedOffset, NaiveDate, TimeDelta, Utc};
use entities::{
	github_issues,
	issue_ai_guesses,
	issue_events,
	issue_overrides,
	prelude::*,
	support_issues
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	DbBackend,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Statement
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{
	access::{READ_ANY, Viewer},
	edits,
	environments::{Environments, environments},
	fingerprints::{self, FingerprintView},
	list::{
		FROM_SQL,
		Filters,
		IssueRow,
		ListQuery,
		PAGE,
		RowData,
		Sql,
		check_sort,
		conditions,
		fetch,
		list_of,
		names_for,
		offset_of,
		row_select,
		sorted_kinds,
		to_row
	},
	score::band_name,
	send,
	views,
	workaround::{self, KnownWorkaround, known_workaround}
};
use crate::api::{
	ApiState,
	permissions::{has, perm},
	support::{
		SupportError,
		SupportResult,
		staff::{
			access::{APPEAL, StaffGate},
			views::user_names
		}
	}
};

pub(super) type ReadGate = StaffGate<READ_ANY>;

const NEXT_DEFAULT: usize = 5;
const NEXT_MAX: usize = 50;
const EVENTS_PAGE: u64 = 100;
const PER_DAY: i64 = 30;

pub(super) async fn viewer_of(
	state: &ApiState,
	gate: &StaffGate<READ_ANY>
) -> SupportResult<Viewer> {
	Ok(Viewer::of(&state.database, &gate.0).await?)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IssuePage {
	items: Vec<IssueRow>,
	next: Option<String>
}

pub(super) async fn page(
	state: &ApiState,
	viewer: &Viewer,
	filters: &Filters,
	sort: &str,
	offset: usize
) -> SupportResult<IssuePage> {
	let db = &state.database;
	let mut rows = fetch(db, viewer, filters, sort, offset, PAGE + 1).await?;
	let more = rows.len() > PAGE;
	rows.truncate(PAGE);
	let names = names_for(db, &rows).await?;
	Ok(IssuePage {
		items: rows
			.iter()
			.map(|row| to_row(state, viewer, row, &names))
			.collect(),
		next: more.then(|| (offset + PAGE).to_string())
	})
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listIssues")
		.summary("Tracked GitHub issues the caller can see")
		.description(
			"Multi-value filters are comma-separated. `view` applies a saved view first \
			 and explicit params override it; an explicit `project`, even an empty one, \
			 replaces the view's own project rule. `state` defaults to `open` and `sort` \
			 to `score` (pinned first, oldest pin first, then band, score and newest \
			 activity). `q` searches title, body, labels and AI summary; `#123` and \
			 `repo#123` match exactly. `project=mine` means the projects the caller \
			 maintains, and `assignee` takes logins, `me` \
			 and `none`. `drafts=1` is ignored. Pass `next` back as `cursor` for the \
			 next 50. Private repos show only with GitHub access or as a maintainer of \
			 the issue's project."
		)
		.tag("issues")
}

async fn list(
	State(state): State<ApiState>,
	gate: ReadGate,
	Query(query): Query<ListQuery>
) -> SupportResult<Json<IssuePage>> {
	let viewer = viewer_of(&state, &gate).await?;
	let (base, base_sort) = match query
		.view
		.as_deref()
		.map(str::trim)
		.filter(|view| !view.is_empty())
	{
		Some(slug) => {
			let view = views::find(&state.database, slug)
				.await?
				.ok_or(SupportError::NotFound)?;
			(views::filters_of(&view), Some(view.sort))
		}
		None => (Filters::default(), None)
	};
	let filters = base.overlay(&query);
	filters.check()?;
	let sort = query
		.sort
		.clone()
		.or(base_sort)
		.unwrap_or_else(|| "score".to_owned());
	check_sort(&sort)?;
	let offset = offset_of(query.cursor.as_deref())?;
	Ok(Json(page(&state, &viewer, &filters, &sort, offset).await?))
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NextQuery {
	project: Option<String>,
	limit: Option<usize>
}

#[derive(Debug, Serialize, JsonSchema)]
struct NextItem {
	#[serde(flatten)]
	row: IssueRow,
	breakdown: Value
}

#[derive(Debug, Serialize, JsonSchema)]
struct NextPage {
	items: Vec<NextItem>
}

fn next_doc(op: TransformOperation) -> TransformOperation {
	op.id("nextIssues")
		.summary("What to work on next")
		.description(
			"Top open issues by score with their breakdowns, default 5 and at most 50. \
			 Issues with an open or draft linked PR are left out and assigned ones keep \
			 `assigned: true`. `project` takes slugs, comma-separated; it defaults to \
			 the projects the caller maintains, if any, and an empty `project=` lists \
			 every project."
		)
		.tag("issues")
}

async fn next(
	State(state): State<ApiState>,
	gate: ReadGate,
	Query(query): Query<NextQuery>
) -> SupportResult<Json<NextPage>> {
	let viewer = viewer_of(&state, &gate).await?;
	let limit = query.limit.unwrap_or(NEXT_DEFAULT).clamp(1, NEXT_MAX);
	let mut filters = Filters {
		state: Some("open".to_owned()),
		no_open_pr: Some(true),
		..Filters::default()
	};
	match query.project.as_deref() {
		Some(project) => filters.project = list_of(project),
		None => filters.my_projects = Some(true)
	}
	filters.check()?;
	let db = &state.database;
	let rows = fetch(db, &viewer, &filters, "score", 0, limit).await?;
	let names = names_for(db, &rows).await?;
	Ok(Json(NextPage {
		items: rows
			.iter()
			.map(|row| NextItem {
				row: to_row(&state, &viewer, row, &names),
				breakdown: row.breakdown.clone().unwrap_or(Value::Array(Vec::new()))
			})
			.collect()
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FacetQuery {
	state: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
struct ProjectFacet {
	slug: String,
	name: String,
	count: i64,
	mine: bool
}

#[derive(Debug, Serialize, JsonSchema)]
struct RepoFacet {
	full_name: String,
	project_slug: Option<String>,
	count: i64
}

#[derive(Debug, Serialize, JsonSchema)]
struct AssigneeFacet {
	login: String,
	count: i64
}

#[derive(Debug, Serialize, JsonSchema)]
struct Facets {
	projects: Vec<ProjectFacet>,
	repos: Vec<RepoFacet>,
	assignees: Vec<AssigneeFacet>
}

#[derive(Debug, FromQueryResult)]
struct ProjectCount {
	project_id: Uuid,
	slug: String,
	name: String,
	count: i64
}

#[derive(Debug, FromQueryResult)]
struct RepoCount {
	full_name: String,
	project_slug: Option<String>,
	count: i64
}

#[derive(Debug, FromQueryResult)]
struct LoginCount {
	login: String,
	count: i64
}

fn facets_doc(op: TransformOperation) -> TransformOperation {
	op.id("listIssueFacets")
		.summary("Projects, repos and assignees with issue counts")
		.description(
			"For the filter pickers. Counts only issues the caller can see, in `state` \
			 (default `open`). `mine` marks projects the caller maintains. Repos with \
			 no project have `project_slug: null`."
		)
		.tag("issues")
}

async fn facets(
	State(state): State<ApiState>,
	gate: ReadGate,
	Query(query): Query<FacetQuery>
) -> SupportResult<Json<Facets>> {
	let viewer = viewer_of(&state, &gate).await?;
	let filters = Filters {
		state: query.state.clone(),
		..Filters::default()
	};
	filters.check()?;
	let db = &state.database;
	let shaped = |select: &str, group: &str| {
		let mut sql = Sql::default();
		let found = conditions(&mut sql, &viewer, &filters);
		let text = format!("{select} {FROM_SQL} WHERE {} {group}", found.join(" AND "));
		sql.statement(&text)
	};
	let projects = ProjectCount::find_by_statement(shaped(
		"SELECT g.project_id, p.slug, p.name, count(*) AS count",
		"AND g.project_id IS NOT NULL GROUP BY g.project_id, p.slug, p.name ORDER BY \
		 p.name"
	))
	.all(db)
	.await?;
	let repos = RepoCount::find_by_statement(shaped(
		"SELECT r.full_name, rp.slug AS project_slug, count(*) AS count",
		"GROUP BY r.full_name, rp.slug ORDER BY r.full_name"
	))
	.all(db)
	.await;
	let repos = match repos {
		Ok(repos) => repos,
		Err(_) =>
			RepoCount::find_by_statement(shaped(
				"SELECT r.full_name, max(p.slug) AS project_slug, count(*) AS count",
				"GROUP BY r.full_name ORDER BY r.full_name"
			))
			.all(db)
			.await?,
	};
	let assignees = LoginCount::find_by_statement(shaped(
		"SELECT l.login, count(*) AS count",
		"GROUP BY l.login ORDER BY count(*) DESC, l.login"
	))
	.all(db)
	.await;
	let assignees = match assignees {
		Ok(assignees) => assignees,
		Err(_) => {
			let mut sql = Sql::default();
			let found = conditions(&mut sql, &viewer, &filters);
			let text = format!(
				"SELECT l.login, count(*) AS count {FROM_SQL} CROSS JOIN LATERAL \
				 unnest(g.assignee_logins) AS l(login) WHERE {} GROUP BY l.login ORDER \
				 BY count(*) DESC, l.login",
				found.join(" AND ")
			);
			LoginCount::find_by_statement(sql.statement(&text))
				.all(db)
				.await?
		}
	};
	Ok(Json(Facets {
		projects: projects
			.into_iter()
			.map(|project| ProjectFacet {
				mine: viewer.own_projects.contains(&project.project_id),
				slug: project.slug,
				name: project.name,
				count: project.count
			})
			.collect(),
		repos: repos
			.into_iter()
			.map(|repo| RepoFacet {
				full_name: repo.full_name,
				project_slug: repo.project_slug,
				count: repo.count
			})
			.collect(),
		assignees: assignees
			.into_iter()
			.map(|assignee| AssigneeFacet {
				login: assignee.login,
				count: assignee.count
			})
			.collect()
	}))
}

pub(super) async fn visible_row(
	state: &ApiState,
	viewer: &Viewer,
	id: Uuid
) -> SupportResult<RowData> {
	let mut sql = Sql::default();
	let select = row_select(&mut sql, viewer);
	let visible = sql.visible(viewer);
	let id = sql.bind(id);
	let text = format!("{select} WHERE {visible} AND g.id = {id}");
	RowData::find_by_statement(sql.statement(&text))
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IssuePath {
	pub(super) id: Uuid
}

#[derive(Debug, FromQueryResult)]
struct IssueId {
	id: Uuid
}

const BY_REF_SQL: &str = concat!(
	"SELECT g.id FROM github_issues g JOIN github_repos r ON r.id = g.repo_id ",
	"WHERE g.gone_at IS NULL AND ((lower(r.full_name) = $1 AND g.number = $2) OR EXISTS ",
	"(SELECT 1 FROM jsonb_array_elements(g.previous_refs) e WHERE ",
	"lower(e->>'repo_full_name') = $1 AND (e->>'number')::int = $2)) ",
	"ORDER BY (lower(r.full_name) = $1 AND g.number = $2) DESC, g.updated_at DESC LIMIT \
	 1"
);

#[derive(Debug, Deserialize, JsonSchema)]
struct RefPath {
	owner: String,
	repo: String,
	number: i32
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct Provenance {
	origin: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	by_name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	at: Option<DateTime<FixedOffset>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	detail: Option<String>
}

impl Provenance {
	fn none() -> Self {
		Self {
			origin: "none".to_owned(),
			by_name: None,
			at: None,
			detail: None
		}
	}

	fn stored(value: Option<&Value>) -> Self {
		value
			.and_then(|value| {
				Some(Self {
					origin: value.get("origin")?.as_str()?.to_owned(),
					by_name: value
						.get("by_name")
						.and_then(Value::as_str)
						.map(str::to_owned),
					at: value
						.get("at")
						.and_then(Value::as_str)
						.and_then(|at| DateTime::parse_from_rfc3339(at).ok()),
					detail: value
						.get("detail")
						.and_then(Value::as_str)
						.map(str::to_owned)
				})
			})
			.unwrap_or_else(Self::none)
	}
}

#[derive(Debug, Serialize, JsonSchema)]
struct Signal {
	value: bool,
	provenance: Provenance
}

#[derive(Debug, Serialize, JsonSchema)]
struct TicketLink {
	id: Option<Uuid>,
	number: Option<i64>,
	link: &'static str
}

#[derive(Debug, Serialize, JsonSchema)]
struct DayCount {
	day: NaiveDate,
	count: i64
}

#[derive(Debug, Serialize, JsonSchema)]
struct IncidentRef {
	id: Uuid,
	title: String
}

#[derive(Debug, Serialize, JsonSchema)]
struct SupportBlock {
	tickets: Option<Vec<TicketLink>>,
	ticket_count: usize,
	players_affected: usize,
	per_day: Vec<DayCount>,
	incident: Option<IncidentRef>,
	fixed_in_version: Option<String>,
	support_issue_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
struct PrDetail {
	number: i32,
	repo: String,
	title: String,
	url: String,
	state: String,
	author: String
}

#[derive(Debug, Serialize, JsonSchema)]
struct GuessView {
	status: String,
	summary: Option<String>,
	severity: Option<String>,
	data_loss_kinds: Vec<String>,
	reason: Option<String>,
	guessed_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IssueDetail {
	#[serde(flatten)]
	row: IssueRow,
	body: String,
	body_truncated: bool,
	labels: Vec<String>,
	issue_type: Option<String>,
	author: String,
	updated_at: DateTime<FixedOffset>,
	previous_refs: Vec<String>,
	reason: Option<String>,
	guess: Option<GuessView>,
	severity_note: Option<String>,
	severity_provenance: Provenance,
	data_loss_provenance: Provenance,
	has_repro: Signal,
	regression: Signal,
	pin_note: Option<String>,
	manual_band_note: Option<String>,
	breakdown: Value,
	support: Option<SupportBlock>,
	environments: Option<Environments>,
	fingerprints: Vec<FingerprintView>,
	prs: Vec<PrDetail>,
	known_workaround: Option<KnownWorkaround>
}

#[derive(Debug, FromQueryResult)]
struct LinkedTicket {
	id: Uuid,
	number: i64,
	created_at: DateTime<FixedOffset>,
	direct: bool,
	escalated: bool,
	project_ids: Vec<Uuid>,
	category: Option<String>,
	person: Option<String>
}

const LINKED_SQL: &str = concat!(
	"WITH links AS (SELECT l.ticket_id, l.created_at AS linked_at, true AS direct ",
	"FROM github_issues g JOIN support_ticket_issues l ON l.issue_id = \
	 g.support_issue_id ",
	"WHERE g.id = $1 ",
	"UNION ALL SELECT k.id, k.created_at, false FROM github_issues g ",
	"JOIN github_repos r ON r.id = g.repo_id JOIN support_incidents i ON ",
	incident_url_matches!(),
	" JOIN support_tickets k ON k.incident_id = i.id WHERE g.id = $1) ",
	"SELECT DISTINCT ON (k.id) k.id, k.number, k.created_at, x.direct, ",
	"(k.escalated_at IS NOT NULL) AS escalated, k.project_ids, k.category, ",
	"COALESCE(c.user_id::text, c.id::text) AS person FROM links x ",
	"JOIN support_tickets k ON k.id = x.ticket_id ",
	"LEFT JOIN support_contacts c ON c.id = k.contact_id ",
	"ORDER BY k.id, x.direct DESC, x.linked_at"
);
const INCIDENT_SQL: &str = concat!(
	"SELECT i.id, i.title FROM (",
	incident_issues!(),
	") x JOIN support_incidents i ON i.id = x.incident_id ",
	"WHERE x.issue_id = $1 AND i.status = 'active' ORDER BY i.created_at DESC LIMIT 1"
);
fn prs_statement(viewer: &Viewer, id: Uuid) -> Statement {
	let mut sql = Sql::default();
	let issue = sql.bind(id);
	let seen = sql.repo_visible(viewer, "pr");
	let text = format!(
		"SELECT x.pr_number AS number, pr.full_name AS repo, x.title, x.url, x.state, \
		 x.author_login AS author FROM github_issue_prs x JOIN github_repos pr ON \
		 pr.id = x.pr_repo_id JOIN github_issues g ON g.id = x.issue_id WHERE \
		 x.issue_id = {issue} AND (x.pr_repo_id = g.repo_id OR {seen}) ORDER BY \
		 x.pr_updated_at DESC"
	);
	sql.statement(&text)
}

#[derive(Debug, FromQueryResult)]
struct IncidentRow {
	id: Uuid,
	title: String
}

#[derive(Debug, FromQueryResult)]
struct PrRow {
	number: i32,
	repo: String,
	title: String,
	url: String,
	state: String,
	author: String
}

fn hidden_appeal(viewer: &Viewer, ticket: &LinkedTicket) -> bool {
	ticket.category.as_deref() == Some(APPEAL) && !has(viewer.bits, perm::VIEW_REPORTS)
}

fn ticket_link(
	viewer: &Viewer,
	project: Option<Uuid>,
	ticket: &LinkedTicket
) -> &'static str {
	if hidden_appeal(viewer, ticket) {
		return "none";
	}
	if has(viewer.bits, perm::VIEW_SUPPORT) {
		return "full";
	}
	let ours = project.is_some_and(|project| viewer.maintained.contains(&project));
	let escalated_here = ticket.escalated
		&& ticket
			.project_ids
			.iter()
			.any(|id| viewer.maintained.contains(id));
	if (ours && ticket.direct) || escalated_here {
		"redacted"
	} else {
		"none"
	}
}

async fn support_block(
	state: &ApiState,
	viewer: &Viewer,
	row: &RowData
) -> SupportResult<Option<SupportBlock>> {
	let db = &state.database;
	let linked = LinkedTicket::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		LINKED_SQL,
		[row.id.into()]
	))
	.all(db)
	.await?;
	let incident = IncidentRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		INCIDENT_SQL,
		[row.id.into()]
	))
	.one(db)
	.await?;
	let support_issue = match row.support_issue_id {
		Some(id) => SupportIssues::find_by_id(id).one(db).await?,
		None => None
	};
	if linked.is_empty() && incident.is_none() && support_issue.is_none() {
		return Ok(None);
	}
	let maintains = row
		.project_id
		.is_some_and(|project| viewer.maintained.contains(&project));
	let shows_numbers = has(viewer.bits, perm::VIEW_SUPPORT) || maintains;
	let players: HashSet<&str> = linked
		.iter()
		.filter_map(|ticket| ticket.person.as_deref())
		.collect();
	let today = Utc::now().date_naive();
	let mut days: BTreeMap<NaiveDate, i64> = (0..PER_DAY)
		.map(|back| (today - TimeDelta::days(back), 0))
		.collect();
	for ticket in &linked {
		if let Some(count) = days.get_mut(&ticket.created_at.date_naive()) {
			*count += 1;
		}
	}
	Ok(Some(SupportBlock {
		tickets: shows_numbers.then(|| {
			linked
				.iter()
				.map(|ticket| {
					let link = ticket_link(viewer, row.project_id, ticket);
					TicketLink {
						id: (link != "none").then_some(ticket.id),
						number: (!hidden_appeal(viewer, ticket)).then_some(ticket.number),
						link
					}
				})
				.collect()
		}),
		ticket_count: linked.len(),
		players_affected: players.len(),
		per_day: days
			.into_iter()
			.map(|(day, count)| DayCount { day, count })
			.collect(),
		incident: incident.map(|incident| IncidentRef {
			id: incident.id,
			title: incident.title
		}),
		fixed_in_version: support_issue
			.as_ref()
			.and_then(|issue: &support_issues::Model| issue.fixed_in_version.clone()),
		support_issue_id: row.support_issue_id
	}))
}

fn refs_of(value: &Value) -> Vec<String> {
	value
		.as_array()
		.map(|refs| {
			refs.iter()
				.filter_map(|item| {
					let repo = item.get("repo_full_name")?.as_str()?;
					let number = item.get("number")?.as_i64()?;
					Some(format!("{repo}#{number}"))
				})
				.collect()
		})
		.unwrap_or_default()
}

pub(super) async fn detail_of(
	state: &ApiState,
	viewer: &Viewer,
	id: Uuid
) -> SupportResult<IssueDetail> {
	let db = &state.database;
	let data = visible_row(state, viewer, id).await?;
	let issue: github_issues::Model = GithubIssues::find_by_id(id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let overrides: Option<issue_overrides::Model> =
		IssueOverrides::find_by_id(id).one(db).await?;
	let guess: Option<issue_ai_guesses::Model> =
		IssueAiGuesses::find_by_id(id).one(db).await?;
	let mut people: Vec<i32> = Vec::new();
	if let Some(overrides) = &overrides {
		people.extend(overrides.severity_by);
		people.extend(overrides.manual_band_by);
	}
	let mut names = names_for(db, std::slice::from_ref(&data)).await?;
	names.extend(user_names(db, people).await?);
	let row = to_row(state, viewer, &data, &names);
	let inputs = data.inputs.as_ref();
	let ok_guess = guess.as_ref().filter(|guess| guess.status == "ok");
	let severity_provenance = match (&overrides, ok_guess) {
		(Some(overrides), _) if overrides.severity.is_some() => Provenance {
			origin: "override".to_owned(),
			by_name: overrides.severity_by.and_then(|id| names.get(&id).cloned()),
			at: overrides.severity_at,
			detail: None
		},
		(_, Some(guess)) => Provenance {
			origin: "guess".to_owned(),
			by_name: None,
			at: Some(guess.created_at),
			detail: guess.reason.clone()
		},
		_ => Provenance::none()
	};
	let data_loss_provenance = match &overrides {
		Some(overrides) if overrides.data_loss_kinds.is_some() =>
			severity_provenance.clone(),
		_ if ok_guess.is_some() => Provenance {
			origin: "guess".to_owned(),
			by_name: None,
			at: ok_guess.map(|guess| guess.created_at),
			detail: None
		},
		_ => Provenance::none()
	};
	let signal = |value: &str, source: &str, fallback: bool| Signal {
		value: inputs
			.and_then(|inputs| inputs.get(value))
			.and_then(Value::as_bool)
			.unwrap_or(fallback),
		provenance: Provenance::stored(inputs.and_then(|inputs| inputs.get(source)))
	};
	let prs = PrRow::find_by_statement(prs_statement(viewer, id))
		.all(db)
		.await?;
	Ok(IssueDetail {
		body: issue.body.clone(),
		body_truncated: issue.body_truncated,
		labels: issue.labels.clone(),
		issue_type: issue.issue_type.clone(),
		author: issue.author_login.clone(),
		updated_at: issue.github_updated_at,
		previous_refs: refs_of(&issue.previous_refs),
		reason: ok_guess.and_then(|guess| guess.reason.clone()),
		guess: guess.as_ref().map(|guess| GuessView {
			status: guess.status.clone(),
			summary: guess.summary.clone(),
			severity: guess.severity.clone(),
			data_loss_kinds: sorted_kinds(&guess.data_loss_kinds),
			reason: guess.reason.clone(),
			guessed_at: guess.created_at
		}),
		severity_note: overrides
			.as_ref()
			.and_then(|overrides| overrides.severity_note.clone()),
		severity_provenance,
		data_loss_provenance,
		has_repro: signal("has_repro", "repro_source", issue.has_repro),
		regression: signal("regression", "regression_source", issue.regression),
		pin_note: overrides
			.as_ref()
			.and_then(|overrides| overrides.pin_note.clone()),
		manual_band_note: overrides
			.as_ref()
			.and_then(|overrides| overrides.manual_band_note.clone()),
		breakdown: data.breakdown.clone().unwrap_or(Value::Array(Vec::new())),
		support: support_block(state, viewer, &data).await?,
		environments: environments(state, &data).await?,
		fingerprints: fingerprints::listed(state, viewer, id).await?,
		prs: prs
			.into_iter()
			.map(|pr| PrDetail {
				number: pr.number,
				repo: pr.repo,
				title: pr.title,
				url: pr.url,
				state: pr.state,
				author: pr.author
			})
			.collect(),
		known_workaround: known_workaround(db, id).await?,
		row
	})
}

fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getIssue")
		.summary("One tracked issue with everything the drawer shows")
		.description(
			"The list row plus body, labels, provenance for severity, data loss, repro \
			 and regression, the score breakdown, linked PRs and the support block. \
			 `environments` counts what linked tickets ran (top 5 values per field \
			 plus `other`, first and last mod version seen; tickets from blocked \
			 contacts left out and counted in `blocked_left_out`), null without \
			 linked tickets. `fingerprints` lists the issue's crash fingerprints \
			 with exception, top frames, source, `added_by` for ones a maintainer \
			 added, ticket count, `also_on` (other open issues with it) and \
			 `matches_here` (new tickets with it match this issue; `matched_issue` \
			 names the issue they match, the open one with most linked tickets). \
			 Fingerprints marked \"not this bug\" come last with `removed`, \
			 `removed_at` and `removed_by`. \
			 Ticket numbers show for `VIEW_SUPPORT` (`link: full`) and for maintainers \
			 of the issue's project (`redacted` or `none`); everyone else gets counts \
			 only (`tickets: null`). `guess` is Haiku's stored answer with its `status` \
			 (`ok`, `failed` or `screened`), shown even when an override wins; it's \
			 null when the issue was never guessed. 404 when the caller can't see the \
			 issue."
		)
		.tag("issues")
}

async fn get(
	State(state): State<ApiState>,
	gate: ReadGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<IssueDetail>> {
	let viewer = viewer_of(&state, &gate).await?;
	Ok(Json(detail_of(&state, &viewer, path.id).await?))
}

fn by_ref_doc(op: TransformOperation) -> TransformOperation {
	op.id("getIssueByRef")
		.summary("One tracked issue by repo and number")
		.description(
			"Same answer as `getIssue`. Follows transfers: a ref the issue had before \
			 still finds it."
		)
		.tag("issues")
}

async fn by_ref(
	State(state): State<ApiState>,
	gate: ReadGate,
	Path(path): Path<RefPath>
) -> SupportResult<Json<IssueDetail>> {
	let viewer = viewer_of(&state, &gate).await?;
	let full = format!("{}/{}", path.owner, path.repo).to_lowercase();
	let found = IssueId::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		BY_REF_SQL,
		[full.into(), path.number.into()]
	))
	.one(&state.database)
	.await?;
	let issue = found.ok_or(SupportError::NotFound)?;
	Ok(Json(detail_of(&state, &viewer, issue.id).await?))
}

#[derive(Debug, Serialize, JsonSchema)]
struct ScoreView {
	score: Option<f64>,
	band: Option<&'static str>,
	computed_band: Option<&'static str>,
	manual_band: Option<&'static str>,
	pinned: bool,
	breakdown: Value,
	settings_version: Option<i32>,
	computed_at: Option<DateTime<FixedOffset>>
}

fn score_doc(op: TransformOperation) -> TransformOperation {
	op.id("getIssueScore")
		.summary("An issue's score, bands and breakdown")
		.description(
			"`breakdown` lists every signal with its input, points, weight, cap and \
			 source, plus a `floor` entry when the score was raised to 0. All null \
			 until the issue is first scored."
		)
		.tag("issues")
}

async fn score(
	State(state): State<ApiState>,
	gate: ReadGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<ScoreView>> {
	let viewer = viewer_of(&state, &gate).await?;
	let data = visible_row(&state, &viewer, path.id).await?;
	let stored = IssueScores::find_by_id(path.id)
		.one(&state.database)
		.await?;
	Ok(Json(ScoreView {
		score: data.score,
		band: data.band.map(band_name),
		computed_band: data.computed_band.map(band_name),
		manual_band: data.manual_band.map(band_name),
		pinned: data.pinned_at.is_some(),
		breakdown: data.breakdown.clone().unwrap_or(Value::Array(Vec::new())),
		settings_version: stored.as_ref().map(|stored| stored.settings_version),
		computed_at: stored.map(|stored| stored.computed_at)
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EventsQuery {
	cursor: Option<i64>
}

#[derive(Debug, Serialize, JsonSchema)]
struct EventView {
	id: i64,
	kind: String,
	actor_name: Option<String>,
	via: String,
	client_name: Option<String>,
	data: Value,
	note: Option<String>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
struct EventPage {
	items: Vec<EventView>,
	next_cursor: Option<i64>
}

fn events_doc(op: TransformOperation) -> TransformOperation {
	op.id("listIssueEvents")
		.summary("An issue's event log")
		.description(
			"Newest first, 100 at a time; pass `next_cursor` back as `cursor`. System \
			 events have no actor. `note` is the staff note on overrides, pins and \
			 manual priority."
		)
		.tag("issues")
}

async fn events(
	State(state): State<ApiState>,
	gate: ReadGate,
	Path(path): Path<IssuePath>,
	Query(query): Query<EventsQuery>
) -> SupportResult<Json<EventPage>> {
	let viewer = viewer_of(&state, &gate).await?;
	visible_row(&state, &viewer, path.id).await?;
	let db = &state.database;
	let mut select = IssueEvents::find()
		.filter(issue_events::Column::IssueId.eq(path.id))
		.order_by_desc(issue_events::Column::Id)
		.limit(EVENTS_PAGE + 1);
	if let Some(cursor) = query.cursor {
		select = select.filter(issue_events::Column::Id.lt(cursor));
	}
	let mut rows = select.all(db).await?;
	let more = rows.len() > usize::try_from(EVENTS_PAGE).unwrap_or(usize::MAX);
	rows.truncate(usize::try_from(EVENTS_PAGE).unwrap_or(usize::MAX));
	let names = user_names(db, rows.iter().filter_map(|row| row.actor_user_id)).await?;
	let next_cursor = more.then(|| rows.last().map(|row| row.id)).flatten();
	Ok(Json(EventPage {
		items: rows
			.into_iter()
			.map(|row| EventView {
				id: row.id,
				kind: row.kind,
				actor_name: row.actor_user_id.and_then(|id| names.get(&id).cloned()),
				via: row.via,
				client_name: row.client_name,
				note: row
					.data
					.get("note")
					.and_then(Value::as_str)
					.map(str::to_owned),
				data: row.data,
				created_at: row.created_at
			})
			.collect(),
		next_cursor
	}))
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/admin/issues", get_with(list, list_doc))
		.api_route("/admin/issues/next", get_with(next, next_doc))
		.api_route("/admin/issues/facets", get_with(facets, facets_doc))
		.api_route(
			"/admin/issues/views",
			get_with(views::list, views::list_doc)
				.post_with(views::create, views::create_doc)
		)
		.api_route(
			"/admin/issues/views/{slug}",
			get_with(views::get, views::get_doc)
				.put_with(views::update, views::update_doc)
				.delete_with(views::delete, views::delete_doc)
		)
		.api_route(
			"/admin/issues/settings",
			get_with(edits::get_settings, edits::get_settings_doc)
				.put_with(edits::put_settings, edits::put_settings_doc)
		)
		.api_route(
			"/admin/issues/settings/history",
			get_with(edits::history, edits::history_doc)
		)
		.api_route(
			"/admin/issues/me/github",
			get_with(edits::my_github, edits::my_github_doc)
				.delete_with(edits::unlink_github, edits::unlink_github_doc)
		)
		.api_route(
			"/admin/issues/me/github/link",
			post_with(edits::start_link, edits::start_link_doc)
		)
		.api_route(
			"/admin/issues/by-ref/{owner}/{repo}/{number}",
			get_with(by_ref, by_ref_doc)
		)
		.api_route("/admin/issues/{id}", get_with(get, get_doc))
		.api_route("/admin/issues/{id}/score", get_with(score, score_doc))
		.api_route("/admin/issues/{id}/events", get_with(events, events_doc))
		.api_route(
			"/admin/issues/{id}/severity",
			put_with(edits::set_severity, edits::set_severity_doc)
				.delete_with(edits::clear_severity, edits::clear_severity_doc)
		)
		.api_route(
			"/admin/issues/{id}/pin",
			put_with(edits::pin, edits::pin_doc)
				.delete_with(edits::unpin, edits::unpin_doc)
		)
		.api_route(
			"/admin/issues/{id}/priority",
			put_with(edits::set_priority, edits::set_priority_doc)
				.delete_with(edits::clear_priority, edits::clear_priority_doc)
		)
		.api_route(
			"/admin/issues/{id}/repro",
			put_with(edits::set_repro, edits::set_repro_doc)
				.delete_with(edits::clear_repro, edits::clear_repro_doc)
		)
		.api_route(
			"/admin/issues/{id}/regression",
			put_with(edits::set_regression, edits::set_regression_doc)
				.delete_with(edits::clear_regression, edits::clear_regression_doc)
		)
		.api_route(
			"/admin/issues/{id}/fingerprints/{fingerprint}",
			put_with(fingerprints::add, fingerprints::add_doc)
				.delete_with(fingerprints::remove, fingerprints::remove_doc)
		)
		.api_route(
			"/admin/issues/{id}/crash-picks",
			get_with(fingerprints::picks, fingerprints::picks_doc)
		)
		.api_route(
			"/admin/issues/{id}/source-builds",
			get_with(send::sources, send::sources_doc)
		)
		.api_route(
			"/admin/issues/{id}/send-to-tickets/preview",
			post_with(send::preview, send::preview_doc)
		)
		.api_route(
			"/admin/issues/{id}/send-to-tickets",
			post_with(send::send, send::send_doc)
		)
		.api_route(
			"/admin/issues/{id}/send-to-tickets/{send_id}",
			get_with(send::get, send::get_doc)
		)
		.api_route(
			"/admin/issues/{id}/send-to-tickets/{send_id}/tickets/{ticket_id}/retry",
			post_with(send::retry, send::retry_doc)
		)
		.api_route(
			"/admin/issues/{id}/workaround",
			put_with(workaround::set, workaround::set_doc)
				.delete_with(workaround::clear, workaround::clear_doc)
		)
		.api_route(
			"/admin/issues/{id}/workaround/approve",
			post_with(workaround::approve, workaround::approve_doc)
		)
		.api_route(
			"/admin/issues/{id}/workaround/send",
			post_with(workaround::send, workaround::send_doc)
		)
}

pub(super) fn public_router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/v1/admin/issues/github/callback",
		get_with(edits::finish_link, edits::finish_link_doc)
	)
}
