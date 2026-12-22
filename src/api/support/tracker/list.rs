use std::{collections::HashMap, sync::LazyLock};

use chrono::{DateTime, FixedOffset};
use regex::Regex;
use schemars::JsonSchema;
use sea_orm::{
	ConnectionTrait,
	DbBackend,
	DbErr,
	FromQueryResult,
	Statement,
	Value as SqlValue
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{
	access::Viewer,
	score::{BANDS, DATA_LOSS_KINDS, SEVERITIES, band_from_name, band_name}
};
use crate::api::{
	ApiState,
	permissions::{has, perm},
	support::{SupportError, SupportResult, staff::views::user_names}
};

pub(super) const PAGE: usize = 50;
const MAX_OFFSET: usize = 100_000;
const MAX_Q_CHARS: usize = 200;
const MAX_VALUES: usize = 50;
pub(super) const SORTS: [&str; 4] = ["score", "newest", "last_activity", "oldest"];
const STATES: [&str; 3] = ["open", "closed", "all"];
const SOURCES: [&str; 2] = ["support", "external"];
const MINE: &str = "mine";

static REF: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(r"^(?:(?:([A-Za-z0-9_.-]+)/)?([A-Za-z0-9_.-]+))?#([0-9]{1,9})$").ok()
});

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(super) struct Filters {
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(super) project: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(super) repo: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(super) band: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(super) severity: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) data_loss: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) state: Option<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(super) assignee: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub(super) source: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) q: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) needs_you: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) no_open_pr: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) my_projects: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) drafts: Option<bool>
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub(super) struct ListQuery {
	pub(super) view: Option<String>,
	project: Option<String>,
	repo: Option<String>,
	band: Option<String>,
	severity: Option<String>,
	data_loss: Option<String>,
	state: Option<String>,
	assignee: Option<String>,
	source: Option<String>,
	q: Option<String>,
	pub(super) sort: Option<String>,
	needs_you: Option<String>,
	no_open_pr: Option<String>,
	drafts: Option<String>,
	pub(super) cursor: Option<String>
}

pub(super) fn list_of(raw: &str) -> Vec<String> {
	raw.split(',')
		.map(str::trim)
		.filter(|value| !value.is_empty())
		.map(str::to_owned)
		.collect()
}

fn flag(raw: &str) -> bool { matches!(raw.trim(), "1" | "true" | "yes") }

impl Filters {
	pub(super) fn overlay(mut self, query: &ListQuery) -> Self {
		if query.project.is_some() {
			self.my_projects = None;
		}
		let lists = [
			(&query.project, &mut self.project),
			(&query.repo, &mut self.repo),
			(&query.band, &mut self.band),
			(&query.severity, &mut self.severity),
			(&query.assignee, &mut self.assignee),
			(&query.source, &mut self.source)
		];
		for (raw, target) in lists {
			if let Some(raw) = raw {
				*target = list_of(raw);
			}
		}
		if let Some(raw) = &query.data_loss {
			self.data_loss = Some(flag(raw));
		}
		if let Some(raw) = &query.state {
			self.state = Some(raw.trim().to_owned());
		}
		if let Some(raw) = &query.q {
			self.q = Some(raw.trim().to_owned()).filter(|q| !q.is_empty());
		}
		if let Some(raw) = &query.needs_you {
			self.needs_you = Some(flag(raw));
		}
		if let Some(raw) = &query.no_open_pr {
			self.no_open_pr = Some(flag(raw));
		}
		if let Some(raw) = &query.drafts {
			self.drafts = Some(flag(raw));
		}
		self
	}

	pub(super) fn saved(mut self) -> Self {
		self.needs_you = None;
		self.no_open_pr = None;
		self.my_projects = None;
		self.drafts = None;
		self
	}

	pub(super) fn check(&self) -> SupportResult<()> {
		let lists = [
			&self.project,
			&self.repo,
			&self.band,
			&self.severity,
			&self.assignee,
			&self.source
		];
		if lists.iter().any(|list| list.len() > MAX_VALUES) {
			return Err(SupportError::invalid("Too many filter values"));
		}
		if self.band.iter().any(|band| band_from_name(band).is_none()) {
			return Err(SupportError::invalid(format!(
				"band takes {}",
				BANDS.join(", ")
			)));
		}
		if self
			.severity
			.iter()
			.any(|severity| !SEVERITIES.contains(&severity.as_str()))
		{
			return Err(SupportError::invalid(format!(
				"severity takes {}",
				SEVERITIES.join(", ")
			)));
		}
		if self
			.state
			.as_deref()
			.is_some_and(|state| !STATES.contains(&state))
		{
			return Err(SupportError::invalid("state takes open, closed or all"));
		}
		if self
			.source
			.iter()
			.any(|source| !SOURCES.contains(&source.as_str()))
		{
			return Err(SupportError::invalid("source takes support or external"));
		}
		if self
			.q
			.as_deref()
			.is_some_and(|q| q.chars().count() > MAX_Q_CHARS)
		{
			return Err(SupportError::invalid("The search is too long"));
		}
		Ok(())
	}
}

pub(super) fn check_sort(sort: &str) -> SupportResult<()> {
	if SORTS.contains(&sort) {
		Ok(())
	} else {
		Err(SupportError::invalid(
			"sort takes score, newest, last_activity or oldest"
		))
	}
}

pub(super) fn offset_of(cursor: Option<&str>) -> SupportResult<usize> {
	match cursor.map(str::trim).filter(|cursor| !cursor.is_empty()) {
		None => Ok(0),
		Some(cursor) => cursor
			.parse::<usize>()
			.ok()
			.filter(|offset| *offset <= MAX_OFFSET)
			.ok_or_else(|| SupportError::invalid("That cursor isn't valid"))
	}
}

#[derive(Debug, Default)]
pub(super) struct Sql {
	pub(super) values: Vec<SqlValue>
}

impl Sql {
	pub(super) fn bind(&mut self, value: impl Into<SqlValue>) -> String {
		self.values.push(value.into());
		format!("${}", self.values.len())
	}

	pub(super) fn visible(&mut self, viewer: &Viewer) -> String {
		let (sql, values) = viewer.visible_sql(self.values.len() + 1);
		self.values.extend(values);
		sql
	}

	pub(super) fn repo_visible(&mut self, viewer: &Viewer, alias: &str) -> String {
		let (sql, values) = viewer.repo_visible_sql(alias, self.values.len() + 1);
		self.values.extend(values);
		sql
	}

	pub(super) fn statement(self, sql: &str) -> Statement {
		Statement::from_sql_and_values(DbBackend::Postgres, sql, self.values)
	}

	pub(super) fn needs_you_rule(
		&mut self,
		viewer: &Viewer,
		item: &str,
		project: &str
	) -> String {
		let admin = self.bind(viewer.is_admin());
		let manage = self.bind(has(viewer.bits, perm::MANAGE_SUPPORT));
		let dev = self.bind(has(viewer.bits, perm::SUPPORT_DEV));
		let user = self.bind(viewer.user_id);
		format!(
			"({item}.done_at IS NULL AND (({item}.kind IN ('github_purge', \
			 'scan_data_removal') AND {admin}) OR ({item}.kind IN ('fixed_version', \
			 'duplicate_of') AND ((cardinality(COALESCE({project}.maintainer_ids, \
			 '{{}}')) > 0 AND {dev} AND {user} = ANY({project}.maintainer_ids)) OR \
			 (cardinality(COALESCE({project}.maintainer_ids, '{{}}')) = 0 AND \
			 {manage})))))"
		)
	}
}

pub(super) const SEVERITY_SQL: &str = "COALESCE(o.severity, a.severity, 'unknown')";
pub(super) const DATA_LOSS_SQL: &str =
	"COALESCE(o.data_loss_kinds, a.data_loss_kinds, '{}'::text[])";
pub(super) const FROM_SQL: &str = concat!(
	"FROM github_issues g JOIN github_repos r ON r.id = g.repo_id ",
	"LEFT JOIN support_projects p ON p.id = g.project_id ",
	"LEFT JOIN issue_scores sc ON sc.issue_id = g.id ",
	"LEFT JOIN issue_overrides o ON o.issue_id = g.id ",
	"LEFT JOIN issue_ai_guesses a ON a.issue_id = g.id AND a.status = 'ok' "
);
const OPEN_PR_SQL: &str = concat!(
	"EXISTS (SELECT 1 FROM github_issue_prs x WHERE x.issue_id = g.id ",
	"AND x.state IN ('open', 'draft'))"
);
fn pr_sql(sql: &mut Sql, viewer: &Viewer) -> String {
	let seen = sql.repo_visible(viewer, "xr");
	format!(
		"(SELECT json_build_object('number', x.pr_number, 'state', x.state, 'url', \
		 x.url) FROM github_issue_prs x JOIN github_repos xr ON xr.id = \
		 x.pr_repo_id WHERE x.issue_id = g.id AND (x.pr_repo_id = g.repo_id OR \
		 {seen}) ORDER BY CASE x.state WHEN 'open' THEN 0 WHEN 'draft' THEN 1 WHEN \
		 'merged' THEN 2 ELSE 3 END, x.pr_updated_at DESC LIMIT 1) AS pr"
	)
}

pub(super) fn row_select(sql: &mut Sql, viewer: &Viewer) -> String {
	let rule = sql.needs_you_rule(viewer, "n", "np");
	let pr = pr_sql(sql, viewer);
	format!(
		"SELECT g.id, r.full_name AS repo, g.number, g.title, g.state, g.project_id, \
		 p.slug AS project_slug, p.name AS project_name, g.support_issue_id, a.summary, \
		 sc.score, sc.band, sc.computed_band, o.manual_band, o.manual_band_by, \
		 o.pinned_at, {SEVERITY_SQL} AS severity, CASE WHEN o.severity IS NOT NULL THEN \
		 'override' WHEN a.severity IS NOT NULL THEN 'guess' ELSE 'none' END AS \
		 severity_origin, a.reason AS guess_reason, {DATA_LOSS_SQL} AS data_loss_kinds, \
		 g.kind, sc.inputs, \
		 sc.breakdown, g.assignee_logins, g.github_created_at, g.last_activity_at, \
		 g.closed_at, {pr}, (SELECT json_agg(json_build_object('id', n.id, 'kind', \
		 n.kind, 'support_issue_id', n.issue_id) ORDER BY n.asked_at) FROM \
		 support_needs_you n LEFT JOIN support_projects np ON np.id = n.project_id \
		 WHERE g.support_issue_id IS NOT NULL AND n.issue_id = g.support_issue_id AND \
		 {rule}) AS needs_you {FROM_SQL}"
	)
}

fn order_of(sort: &str) -> &'static str {
	match sort {
		"newest" => "g.github_created_at DESC, g.id",
		"oldest" => "g.github_created_at, g.id",
		"last_activity" => "g.last_activity_at DESC, g.id",
		_ =>
			"o.pinned_at ASC NULLS LAST, COALESCE(sc.band, 4), sc.score DESC NULLS LAST, \
			 g.last_activity_at DESC, g.id",
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Search {
	Number {
		owner: Option<String>,
		name: Option<String>,
		number: i32
	},
	Text(String)
}

pub(super) fn search_of(q: &str) -> Search {
	REF.as_ref()
		.and_then(|regex| regex.captures(q.trim()))
		.and_then(|found| {
			let number = found.get(3)?.as_str().parse().ok()?;
			Some(Search::Number {
				owner: found.get(1).map(|owner| owner.as_str().to_owned()),
				name: found.get(2).map(|name| name.as_str().to_owned()),
				number
			})
		})
		.unwrap_or_else(|| Search::Text(q.trim().to_owned()))
}

pub(super) fn conditions(
	sql: &mut Sql,
	viewer: &Viewer,
	filters: &Filters
) -> Vec<String> {
	let mut out = vec![sql.visible(viewer)];
	match filters.state.as_deref().unwrap_or("open") {
		"all" => {}
		state => {
			let state = sql.bind(state.to_owned());
			out.push(format!("g.state = {state}"));
		}
	}
	let mut projects: Vec<String> = Vec::new();
	let mut mine = filters.my_projects == Some(true) && !viewer.own_projects.is_empty();
	for project in &filters.project {
		if project == MINE {
			mine = true;
		} else {
			projects.push(project.to_lowercase());
		}
	}
	if !projects.is_empty() || mine {
		let mut any = Vec::new();
		if !projects.is_empty() {
			let slugs = sql.bind(projects);
			any.push(format!("lower(p.slug) = ANY({slugs})"));
		}
		if mine {
			let own = sql.bind(viewer.own_projects.clone());
			any.push(format!("g.project_id = ANY({own})"));
		}
		out.push(format!("({})", any.join(" OR ")));
	}
	if !filters.repo.is_empty() {
		let repos: Vec<String> = filters
			.repo
			.iter()
			.map(|repo| repo.to_lowercase())
			.collect();
		let repos = sql.bind(repos);
		out.push(format!("lower(r.full_name) = ANY({repos})"));
	}
	if !filters.band.is_empty() {
		let bands: Vec<i16> = filters
			.band
			.iter()
			.filter_map(|band| band_from_name(band))
			.collect();
		let bands = sql.bind(bands);
		out.push(format!("sc.band = ANY({bands})"));
	}
	if !filters.severity.is_empty() {
		let severities = sql.bind(filters.severity.clone());
		out.push(format!("{SEVERITY_SQL} = ANY({severities})"));
	}
	if filters.data_loss == Some(true) {
		out.push(format!("cardinality({DATA_LOSS_SQL}) > 0"));
	}
	if !filters.assignee.is_empty() {
		let mut logins = Vec::new();
		let mut any = Vec::new();
		for assignee in &filters.assignee {
			match assignee.as_str() {
				"none" => any.push("cardinality(g.assignee_logins) = 0".to_owned()),
				"me" => logins.extend(
					viewer
						.github_login
						.as_ref()
						.map(|login| login.to_lowercase())
				),
				login => logins.push(login.to_lowercase())
			}
		}
		if !logins.is_empty() {
			let logins = sql.bind(logins);
			any.push(format!(
				"EXISTS (SELECT 1 FROM unnest(g.assignee_logins) AS l(login) WHERE \
				 lower(l.login) = ANY({logins}))"
			));
		}
		if any.is_empty() {
			out.push("false".to_owned());
		} else {
			out.push(format!("({})", any.join(" OR ")));
		}
	}
	if filters.source.len() == 1 {
		out.push(
			if filters.source[0] == "support" {
				"g.support_issue_id IS NOT NULL"
			} else {
				"g.support_issue_id IS NULL"
			}
			.to_owned()
		);
	}
	if let Some(q) = filters.q.as_deref().filter(|q| !q.is_empty()) {
		match search_of(q) {
			Search::Number {
				owner,
				name,
				number
			} => {
				let number = sql.bind(number);
				out.push(format!("g.number = {number}"));
				match (owner, name) {
					(Some(owner), Some(name)) => {
						let full = sql.bind(format!("{owner}/{name}").to_lowercase());
						out.push(format!("lower(r.full_name) = {full}"));
					}
					(None, Some(name)) => {
						let name = sql.bind(name.to_lowercase());
						out.push(format!("lower(r.name) = {name}"));
					}
					_ => {}
				}
			}
			Search::Text(text) => {
				let text = sql.bind(text);
				out.push(format!(
					"g.search @@ websearch_to_tsquery('simple', {text})"
				));
			}
		}
	}
	if filters.no_open_pr == Some(true) {
		out.push(format!("NOT {OPEN_PR_SQL}"));
	}
	if filters.needs_you == Some(true) {
		let rule = sql.needs_you_rule(viewer, "n", "np");
		out.push(format!(
			"EXISTS (SELECT 1 FROM support_needs_you n LEFT JOIN support_projects np ON \
			 np.id = n.project_id WHERE g.support_issue_id IS NOT NULL AND n.issue_id = \
			 g.support_issue_id AND {rule})"
		));
	}
	out
}

#[derive(Debug, Clone, FromQueryResult)]
pub(super) struct RowData {
	pub(super) id: Uuid,
	pub(super) repo: String,
	pub(super) number: i32,
	pub(super) title: String,
	pub(super) state: String,
	pub(super) project_id: Option<Uuid>,
	pub(super) project_slug: Option<String>,
	pub(super) project_name: Option<String>,
	pub(super) support_issue_id: Option<Uuid>,
	pub(super) summary: Option<String>,
	pub(super) score: Option<f64>,
	pub(super) band: Option<i16>,
	pub(super) computed_band: Option<i16>,
	pub(super) manual_band: Option<i16>,
	pub(super) manual_band_by: Option<i32>,
	pub(super) pinned_at: Option<DateTime<FixedOffset>>,
	pub(super) severity: String,
	pub(super) severity_origin: String,
	pub(super) guess_reason: Option<String>,
	pub(super) data_loss_kinds: Vec<String>,
	pub(super) kind: String,
	pub(super) inputs: Option<Value>,
	pub(super) breakdown: Option<Value>,
	pub(super) assignee_logins: Vec<String>,
	pub(super) github_created_at: DateTime<FixedOffset>,
	pub(super) last_activity_at: DateTime<FixedOffset>,
	pub(super) closed_at: Option<DateTime<FixedOffset>>,
	pub(super) pr: Option<Value>,
	pub(super) needs_you: Option<Value>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct ProjectRef {
	pub(super) id: Uuid,
	pub(super) slug: String,
	pub(super) name: String
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(super) struct PrRef {
	pub(super) number: i32,
	pub(super) state: String,
	pub(super) url: String
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(super) struct NeedsYouRef {
	pub(super) id: Uuid,
	pub(super) kind: String,
	pub(super) support_issue_id: Option<Uuid>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct IssueRow {
	pub(super) id: Uuid,
	pub(super) repo: String,
	pub(super) number: i32,
	pub(super) url: String,
	pub(super) title: String,
	pub(super) summary: Option<String>,
	pub(super) state: String,
	pub(super) project: Option<ProjectRef>,
	pub(super) source: &'static str,
	pub(super) score: Option<f64>,
	pub(super) band: Option<&'static str>,
	pub(super) computed_band: Option<&'static str>,
	pub(super) manual_band: Option<&'static str>,
	pub(super) manual_by_name: Option<String>,
	pub(super) pinned: bool,
	pub(super) pinned_at: Option<DateTime<FixedOffset>>,
	pub(super) severity: String,
	pub(super) severity_origin: String,
	pub(super) guess_reason: Option<String>,
	pub(super) data_loss_kinds: Vec<String>,
	pub(super) kind: String,
	pub(super) players_affected: i64,
	pub(super) tickets_7d: i64,
	pub(super) tickets_prev_7d: i64,
	pub(super) assignees: Vec<String>,
	pub(super) assigned: bool,
	pub(super) pr: Option<PrRef>,
	pub(super) created_at: DateTime<FixedOffset>,
	pub(super) last_activity_at: DateTime<FixedOffset>,
	pub(super) closed_at: Option<DateTime<FixedOffset>>,
	pub(super) can_manage: bool,
	pub(super) needs_you: Vec<NeedsYouRef>
}

fn count_in(inputs: Option<&Value>, key: &str) -> i64 {
	inputs
		.and_then(|inputs| inputs.get(key))
		.and_then(Value::as_i64)
		.unwrap_or(0)
}

pub(super) fn issue_url(state: &ApiState, repo: &str, number: i32) -> String {
	format!(
		"{}/{repo}/issues/{number}",
		state.support_runtime.tracker().github().web_url()
	)
}

pub(super) fn sorted_kinds(kinds: &[String]) -> Vec<String> {
	DATA_LOSS_KINDS
		.iter()
		.filter(|kind| kinds.iter().any(|known| known == *kind))
		.map(|kind| (*kind).to_owned())
		.collect()
}

pub(super) fn to_row(
	state: &ApiState,
	viewer: &Viewer,
	data: &RowData,
	names: &HashMap<i32, String>
) -> IssueRow {
	let inputs = data.inputs.as_ref();
	let project = match (data.project_id, &data.project_slug, &data.project_name) {
		(Some(id), Some(slug), Some(name)) => Some(ProjectRef {
			id,
			slug: slug.clone(),
			name: name.clone()
		}),
		_ => None
	};
	IssueRow {
		id: data.id,
		url: issue_url(state, &data.repo, data.number),
		repo: data.repo.clone(),
		number: data.number,
		title: data.title.clone(),
		summary: data.summary.clone(),
		state: data.state.clone(),
		project,
		source: if data.support_issue_id.is_some() {
			"support"
		} else {
			"external"
		},
		score: data.score,
		band: data.band.map(band_name),
		computed_band: data.computed_band.map(band_name),
		manual_band: data.manual_band.map(band_name),
		manual_by_name: data
			.manual_band
			.and(data.manual_band_by)
			.and_then(|id| names.get(&id).cloned()),
		pinned: data.pinned_at.is_some(),
		pinned_at: data.pinned_at,
		severity: data.severity.clone(),
		severity_origin: data.severity_origin.clone(),
		guess_reason: data
			.guess_reason
			.clone()
			.filter(|_| data.severity_origin == "guess"),
		data_loss_kinds: sorted_kinds(&data.data_loss_kinds),
		kind: data.kind.clone(),
		players_affected: count_in(inputs, "players"),
		tickets_7d: count_in(inputs, "tickets_7d"),
		tickets_prev_7d: count_in(inputs, "tickets_prev_7d"),
		assigned: !data.assignee_logins.is_empty(),
		assignees: data.assignee_logins.clone(),
		pr: data
			.pr
			.clone()
			.and_then(|pr| serde_json::from_value(pr).ok()),
		created_at: data.github_created_at,
		last_activity_at: data.last_activity_at,
		closed_at: data.closed_at,
		can_manage: viewer.can_manage(data.project_id),
		needs_you: data
			.needs_you
			.clone()
			.and_then(|items| serde_json::from_value(items).ok())
			.unwrap_or_default()
	}
}

pub(super) async fn names_for(
	db: &impl ConnectionTrait,
	rows: &[RowData]
) -> Result<HashMap<i32, String>, DbErr> {
	user_names(
		db,
		rows.iter()
			.filter_map(|row| row.manual_band.and(row.manual_band_by))
	)
	.await
}

pub(super) async fn fetch(
	db: &impl ConnectionTrait,
	viewer: &Viewer,
	filters: &Filters,
	sort: &str,
	offset: usize,
	limit: usize
) -> Result<Vec<RowData>, DbErr> {
	let mut sql = Sql::default();
	let select = row_select(&mut sql, viewer);
	let conditions = conditions(&mut sql, viewer, filters);
	let limit = sql.bind(i64::try_from(limit).unwrap_or(i64::MAX));
	let offset = sql.bind(i64::try_from(offset).unwrap_or(0));
	let text = format!(
		"{select} WHERE {} ORDER BY {} LIMIT {limit} OFFSET {offset}",
		conditions.join(" AND "),
		order_of(sort)
	);
	RowData::find_by_statement(sql.statement(&text))
		.all(db)
		.await
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{Filters, ListQuery, Search, Sql, conditions, offset_of, search_of};
	use crate::api::{permissions::perm, support::tracker::access::Viewer};

	#[test]
	fn query_params_override_view_filters() {
		let view = Filters {
			state: Some("open".to_owned()),
			band: vec!["p0".to_owned()],
			needs_you: Some(true),
			..Filters::default()
		};
		let query = ListQuery {
			band: Some("p1, p2".to_owned()),
			data_loss: Some("1".to_owned()),
			..ListQuery::default()
		};
		let merged = view.overlay(&query);
		assert_eq!(merged.band, vec!["p1".to_owned(), "p2".to_owned()]);
		assert_eq!(merged.state.as_deref(), Some("open"));
		assert_eq!(merged.data_loss, Some(true));
		assert_eq!(merged.needs_you, Some(true));
		assert!(merged.check().is_ok());
		assert_eq!(merged.saved().needs_you, None);
	}

	#[test]
	fn bad_filter_values_are_refused() {
		let bad = [
			Filters {
				band: vec!["p9".to_owned()],
				..Filters::default()
			},
			Filters {
				severity: vec!["awful".to_owned()],
				..Filters::default()
			},
			Filters {
				state: Some("gone".to_owned()),
				..Filters::default()
			},
			Filters {
				source: vec!["mcp".to_owned()],
				..Filters::default()
			},
			Filters {
				q: Some("x".repeat(201)),
				..Filters::default()
			}
		];
		for filters in bad {
			assert!(filters.check().is_err(), "{filters:?}");
		}
		assert!(offset_of(Some("abc")).is_err());
		assert_eq!(offset_of(Some("50")).ok(), Some(50));
		assert_eq!(offset_of(None).ok(), Some(0));
	}

	#[test]
	fn issue_refs_search_exactly() {
		assert_eq!(search_of("#12"), Search::Number {
			owner: None,
			name: None,
			number: 12
		});
		assert_eq!(search_of("Chatting#3"), Search::Number {
			owner: None,
			name: Some("Chatting".to_owned()),
			number: 3
		});
		assert_eq!(search_of("Polyfrost/Chatting#3"), Search::Number {
			owner: Some("Polyfrost".to_owned()),
			name: Some("Chatting".to_owned()),
			number: 3
		});
		assert_eq!(
			search_of("crash on join"),
			Search::Text("crash on join".to_owned())
		);
	}

	#[test]
	fn every_list_query_filters_visibility_first() {
		let viewer = Viewer::new(
			7,
			perm::SUPPORT_DEV,
			vec![Uuid::nil()],
			Some((5, "Octo".to_owned()))
		);
		let filters = Filters {
			project: vec!["mine".to_owned(), "Chatting".to_owned()],
			assignee: vec!["me".to_owned(), "none".to_owned()],
			source: vec!["external".to_owned()],
			state: Some("all".to_owned()),
			..Filters::default()
		};
		let mut sql = Sql::default();
		let found = conditions(&mut sql, &viewer, &filters);
		assert!(found[0].contains("NOT r.private"));
		assert!(
			found
				.iter()
				.any(|condition| condition.contains("lower(p.slug)")
					&& condition.contains("g.project_id = ANY"))
		);
		assert!(found.iter().any(|condition| condition.contains("cardinality(g.assignee_logins) = 0")));
		assert!(found.contains(&"g.support_issue_id IS NULL".to_owned()));
		assert!(
			!found
				.iter()
				.any(|condition| condition.starts_with("g.state"))
		);
		let nobody = Viewer::new(7, perm::VIEW_ISSUES, Vec::new(), None);
		let only_me = Filters {
			assignee: vec!["me".to_owned()],
			..Filters::default()
		};
		let mut sql = Sql::default();
		assert!(conditions(&mut sql, &nobody, &only_me).contains(&"false".to_owned()));
	}
}
