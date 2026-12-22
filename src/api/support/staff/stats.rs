use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State}
};
use chrono::{DateTime, TimeDelta, Utc};
use entities::{prelude::*, support_rules};
use schemars::JsonSchema;
use sea_orm::{
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryOrder,
	Statement
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		agent::org_usage::{self, Reconciliation},
		persona::{self, Arm},
		staff::access::{APPEAL, StaffGate, StatsGate}
	}
};

const DEFAULT_DAYS: i64 = 30;
const FILTER_MARK: &str = "@FILTER@";
const FILTER: &str = "AND ($3 OR t.category IS DISTINCT FROM $4)
	AND (cardinality($5::uuid[]) = 0 OR t.project_ids && $5::uuid[])
	AND (cardinality($6::text[]) = 0 OR t.category = ANY($6::text[]))";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct StatsQuery {
	from: Option<DateTime<Utc>>,
	to: Option<DateTime<Utc>>,
	project_id: Option<String>,
	category: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct SupportStats {
	from: DateTime<Utc>,
	to: DateTime<Utc>,
	open_count: i64,
	open_breakdown: OpenBreakdown,
	created: i64,
	per_day: Vec<DayCount>,
	first_reply_secs: Percentiles,
	resolution_median_secs: Option<f64>,
	by_category: Vec<CategoryCount>,
	by_project: Vec<ProjectCount>,
	our_bugs_by_project: Vec<ProjectCount>,
	by_resolution: Vec<ResolutionCount>,
	by_persona: Vec<PersonaStats>,
	rules: Vec<RuleHits>,
	agent: Option<AgentStats>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct OpenBreakdown {
	waiting_on_staff: i64,
	pending: i64,
	on_hold: i64
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct DayCount {
	day: String,
	count: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PersonaStats {
	persona: String,
	arm: Option<Arm>,
	tickets: i64,
	resolved: Option<f64>,
	agent_resolved: Option<f64>,
	handoffs: Option<f64>,
	human_requests: Option<f64>,
	thumbs_down: Option<f64>,
	reopened_7d: Option<f64>,
	no_reply: Option<f64>,
	flagged: Option<f64>,
	first_reply_median_secs: Option<f64>
}

#[derive(Debug, FromQueryResult)]
struct PersonaRow {
	persona: String,
	tickets: i64,
	resolved: i64,
	agent_resolved: i64,
	handoffs: i64,
	human_requests: i64,
	rated_up: i64,
	rated_down: i64,
	reopened_7d: i64,
	no_reply: i64,
	flagged: i64,
	first_reply_median: Option<f64>
}

fn share(part: i64, whole: i64) -> Option<f64> {
	(whole > 0).then(|| part as f64 / whole as f64)
}

impl From<PersonaRow> for PersonaStats {
	fn from(row: PersonaRow) -> Self {
		Self {
			arm: persona::arm_of(&row.persona),
			persona: row.persona,
			tickets: row.tickets,
			resolved: share(row.resolved, row.tickets),
			agent_resolved: share(row.agent_resolved, row.tickets),
			handoffs: share(row.handoffs, row.tickets),
			human_requests: share(row.human_requests, row.tickets),
			thumbs_down: share(row.rated_down, row.rated_up + row.rated_down),
			reopened_7d: share(row.reopened_7d, row.resolved),
			no_reply: share(row.no_reply, row.tickets),
			flagged: share(row.flagged, row.tickets),
			first_reply_median_secs: row.first_reply_median
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Percentiles {
	median: Option<f64>,
	p90: Option<f64>
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct CategoryCount {
	category: Option<String>,
	count: i64
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ProjectCount {
	project_id: Uuid,
	name: Option<String>,
	count: i64
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ResolutionCount {
	resolution: String,
	count: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RuleHits {
	id: Uuid,
	name: String,
	enabled: bool,
	hits: i32,
	accepted: i32
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentStats {
	tickets: i64,
	resolved_share: Option<f64>,
	handoffs_by_reason: Vec<ReasonCount>,
	first_reply_secs: Percentiles,
	reopen_rate: Option<f64>,
	thumbs_down_rate: Option<f64>,
	flag_rate: Option<f64>,
	cost_per_day: Vec<DayCost>,
	total_cost: f64,
	cost_per_resolved: Option<f64>,
	cost_filtered: bool,
	kb_gaps: i64,
	by_model: Vec<ModelStats>,
	reconciliation: Option<Reconciliation>
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ReasonCount {
	reason: String,
	count: i64
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct DayCost {
	day: String,
	cost_usd: f64,
	turns: i64
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ModelStats {
	model: String,
	prompt_version: String,
	turns: i64,
	cost_usd: f64
}

#[derive(Debug, FromQueryResult)]
struct Totals {
	open_count: i64,
	pending_count: i64,
	on_hold_count: i64,
	created: i64,
	first_reply_median: Option<f64>,
	first_reply_p90: Option<f64>,
	resolution_median: Option<f64>
}

#[derive(Debug, FromQueryResult)]
struct AgentTotals {
	tickets: i64,
	agent_resolved: i64,
	reopened: i64,
	rated: i64,
	rated_down: i64,
	first_reply_median: Option<f64>,
	first_reply_p90: Option<f64>,
	flags: i64,
	replies: i64,
	kb_gaps: i64
}

const TOTALS: &str = "SELECT
	(SELECT count(*) FROM support_tickets t WHERE t.status = 'open' @FILTER@) AS open_count,
	(SELECT count(*) FROM support_tickets t WHERE t.status = 'pending' @FILTER@)
		AS pending_count,
	(SELECT count(*) FROM support_tickets t WHERE t.status = 'on_hold' @FILTER@)
		AS on_hold_count,
	(SELECT count(*) FROM support_tickets t WHERE t.created_at >= $1 AND t.created_at < $2
		@FILTER@) AS created,
	(SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY EXTRACT(EPOCH FROM
		t.first_response_at - t.created_at)::float8)
		FROM support_tickets t
		WHERE t.created_at >= $1 AND t.created_at < $2 AND t.first_response_at IS NOT NULL
		@FILTER@) AS first_reply_median,
	(SELECT percentile_cont(0.9) WITHIN GROUP (ORDER BY EXTRACT(EPOCH FROM
		t.first_response_at - t.created_at)::float8)
		FROM support_tickets t
		WHERE t.created_at >= $1 AND t.created_at < $2 AND t.first_response_at IS NOT NULL
		@FILTER@) AS first_reply_p90,
	(SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY EXTRACT(EPOCH FROM
		t.resolved_at - t.created_at)::float8)
		FROM support_tickets t
		WHERE t.resolved_at >= $1 AND t.resolved_at < $2
		@FILTER@) AS resolution_median";

const PER_DAY: &str = "SELECT to_char(date_trunc('day', t.created_at AT TIME ZONE \
                       'UTC'),
	'YYYY-MM-DD') AS day, count(*) AS count
	FROM support_tickets t
	WHERE t.created_at >= $1 AND t.created_at < $2 @FILTER@
	GROUP BY 1 ORDER BY 1";

const BY_CATEGORY: &str = "SELECT t.category AS category, count(*) AS count
	FROM support_tickets t
	WHERE t.created_at >= $1 AND t.created_at < $2 @FILTER@
	GROUP BY t.category ORDER BY count DESC";

const BY_PROJECT: &str = "SELECT p.project_id AS project_id, sp.name AS name, count(*) \
                          AS count
	FROM support_tickets t
	CROSS JOIN LATERAL unnest(t.project_ids) AS p(project_id)
	LEFT JOIN support_projects sp ON sp.id = p.project_id
	WHERE t.created_at >= $1 AND t.created_at < $2 @FILTER@
	GROUP BY p.project_id, sp.name ORDER BY count DESC";

const OUR_BUGS: &str = "SELECT p.project_id AS project_id, sp.name AS name, count(*) AS \
                        count
	FROM support_tickets t
	CROSS JOIN LATERAL unnest(t.project_ids) AS p(project_id)
	LEFT JOIN support_projects sp ON sp.id = p.project_id
	WHERE t.resolution = 'bug_filed'
	AND COALESCE(t.resolved_at, t.closed_at) >= $1 AND COALESCE(t.resolved_at, t.closed_at) \
                        < $2
	@FILTER@
	GROUP BY p.project_id, sp.name ORDER BY count DESC";

const BY_RESOLUTION: &str = "SELECT t.resolution::text AS resolution, count(*) AS count
	FROM support_tickets t
	WHERE t.resolution IS NOT NULL
	AND COALESCE(t.resolved_at, t.closed_at) >= $1 AND COALESCE(t.resolved_at, t.closed_at) \
                             < $2
	@FILTER@
	GROUP BY t.resolution ORDER BY count DESC";

const BY_PERSONA: &str = "SELECT t.persona AS persona, count(*) AS tickets,
	count(*) FILTER (WHERE t.resolution IS NOT NULL) AS resolved,
	count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_events e
		WHERE e.ticket_id = t.id AND e.kind = 'status' AND e.data->>'to' = 'resolved'
		AND e.data->>'reason' = 'agent')) AS agent_resolved,
	count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_events e
		WHERE e.ticket_id = t.id AND e.kind = 'handoff')) AS handoffs,
	count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_events e
		WHERE e.ticket_id = t.id AND e.kind = 'handoff' AND e.data->>'reason' = 'human'))
		AS human_requests,
	count(*) FILTER (WHERE t.rating > 0) AS rated_up,
	count(*) FILTER (WHERE t.rating < 0) AS rated_down,
	count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_events r
		JOIN support_events o ON o.ticket_id = r.ticket_id
		WHERE r.ticket_id = t.id AND r.kind = 'status' AND r.data->>'to' = 'resolved'
		AND o.kind = 'status' AND o.data->>'from' = 'resolved' AND o.data->>'to' = 'open'
		AND o.created_at > r.created_at
		AND o.created_at <= r.created_at + interval '7 days')) AS reopened_7d,
	count(*) FILTER (WHERE t.resolution = 'no_reply') AS no_reply,
	count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_events e
		WHERE e.ticket_id = t.id AND e.kind = 'flag')) AS flagged,
	percentile_cont(0.5) WITHIN GROUP (ORDER BY EXTRACT(EPOCH FROM
		t.first_response_at - t.created_at)::float8) AS first_reply_median
	FROM support_tickets t
	WHERE t.created_at >= $1 AND t.created_at < $2 AND t.persona IS NOT NULL
	@FILTER@
	GROUP BY t.persona ORDER BY t.persona";

const AGENT_TOTALS: &str = "WITH owned AS (SELECT t.*,
	EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = t.id AND e.kind = 'status'
		AND e.data->>'to' = 'resolved' AND e.data->>'reason' = 'agent') AS by_agent,
	EXISTS (SELECT 1 FROM support_events r
		JOIN support_events o ON o.ticket_id = r.ticket_id
		WHERE r.ticket_id = t.id AND r.kind = 'status' AND r.data->>'to' = 'resolved'
		AND r.data->>'reason' = 'agent'
		AND o.kind = 'status' AND o.data->>'from' = 'resolved' AND o.data->>'to' = 'open'
		AND o.created_at > r.created_at
		AND o.created_at <= r.created_at + interval '7 days') AS reopened
	FROM support_tickets t
	WHERE t.created_at >= $1 AND t.created_at < $2 AND t.persona IS NOT NULL @FILTER@)
	SELECT
	(SELECT count(*) FROM owned) AS tickets,
	(SELECT count(*) FROM owned WHERE by_agent) AS agent_resolved,
	(SELECT count(*) FROM owned WHERE by_agent AND reopened) AS reopened,
	(SELECT count(*) FROM owned WHERE by_agent AND rating IS NOT NULL) AS rated,
	(SELECT count(*) FROM owned WHERE by_agent AND rating < 0) AS rated_down,
	(SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY EXTRACT(EPOCH FROM
		first_response_at - created_at)::float8) FROM owned
		WHERE first_response_at IS NOT NULL) AS first_reply_median,
	(SELECT percentile_cont(0.9) WITHIN GROUP (ORDER BY EXTRACT(EPOCH FROM
		first_response_at - created_at)::float8) FROM owned
		WHERE first_response_at IS NOT NULL) AS first_reply_p90,
	(SELECT count(*) FROM support_reviews v JOIN support_tickets t ON t.id = v.ticket_id
		WHERE v.source = 'flag' AND v.created_at >= $1 AND v.created_at < $2 @FILTER@)
		AS flags,
	(SELECT count(*) FROM support_messages m JOIN support_tickets t ON t.id = m.ticket_id
		WHERE m.author_kind = 'agent' AND NOT m.internal
		AND (m.draft_state IS NULL OR m.draft_state = 'sent')
		AND m.created_at >= $1 AND m.created_at < $2 @FILTER@) AS replies,
	(SELECT count(*) FROM support_alerts a
		JOIN support_tickets t ON t.id::text = a.data->>'ticket_id'
		WHERE a.kind = 'kb_gap' AND a.created_at >= $1 AND a.created_at < $2 @FILTER@)
		AS kb_gaps";

const HANDOFFS: &str = "SELECT COALESCE(e.data->>'reason', 'unknown') AS reason,
	count(*) AS count
	FROM support_events e JOIN support_tickets t ON t.id = e.ticket_id
	WHERE e.kind = 'handoff' AND e.created_at >= $1 AND e.created_at < $2 @FILTER@
	GROUP BY 1 ORDER BY count DESC";

const BY_MODEL: &str = "SELECT COALESCE(a.model, 'unknown') AS model,
	COALESCE(a.prompt_version, 'unknown') AS prompt_version, count(*) AS turns,
	COALESCE(sum(a.cost_usd), 0)::float8 AS cost_usd
	FROM support_agent_turns a JOIN support_tickets t ON t.id = a.ticket_id
	WHERE a.started_at >= $1 AND a.started_at < $2 @FILTER@
	GROUP BY 1, 2 ORDER BY turns DESC";

const COST_PER_DAY: &str = "SELECT to_char(date_trunc('day', u.created_at AT TIME ZONE \
                            'UTC'),
	'YYYY-MM-DD') AS day, COALESCE(sum(u.cost_usd), 0)::float8 AS cost_usd,
	count(DISTINCT u.turn_id) AS turns
	FROM support_agent_usage u
	WHERE u.created_at >= $1 AND u.created_at < $2
	GROUP BY 1 ORDER BY 1";

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("supportStats")
		.summary("Support numbers for a time window")
		.description(
			"`from` and `to` default to the last 30 days. `project_id` and `category` \
			 take comma-separated lists and narrow every ticket number to tickets on \
			 one of those projects and in one of those categories. `open_count` is the \
			 tickets waiting on staff now, and `open_breakdown` adds the ones waiting \
			 on the player (`pending`) and on hold. `per_day` counts tickets created \
			 per UTC day. First reply time runs from ticket creation to the first \
			 public reply from the agent or staff, over tickets created in the window. \
			 The resolution median covers tickets resolved in the window. \
			 `our_bugs_by_project` counts tickets resolved as `bug_filed` per project. \
			 Rule hit counts are all-time. Appeals count only for callers with \
			 `VIEW_REPORTS`. `by_persona` splits tickets created in the window by \
			 persona and test arm (`f` or `s`), with each number a share of the \
			 persona's tickets, except `thumbs_down` (of rated tickets) and \
			 `reopened_7d` (of resolved ones). `agent` covers tickets the agent \
			 answered: the share it resolved, handoffs by reason, first reply time, \
			 reopens within 7 days and thumbs-downs as shares of its resolves, flags as \
			 a share of its replies, spend per UTC day (all of the agent's usage, not \
			 narrowed by the filters, so `cost_filtered` is `false`), spend per \
			 resolve, KB gaps and turns and spend per model and prompt version. \
			 `agent.reconciliation` compares the spend the agent and the backend \
			 reported with the spend pulled from each key pool organization's Usage and \
			 Cost API, per UTC day and organization, over the whole UTC days the window \
			 touches. A day is `complete` once the pulled data covers all of it, and \
			 `differs` marks complete days and organizations whose two numbers are more \
			 than 1 cent and 2% apart. Organization totals count complete days only. It \
			 is `null` when no organization has an admin key. `agent` is `null` while \
			 every mode is `off`. Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

#[derive(Clone)]
struct Window {
	from: DateTime<Utc>,
	to: DateTime<Utc>,
	appeals: bool,
	projects: Vec<Uuid>,
	categories: Vec<String>
}

fn statement(sql: &str, window: &Window) -> Statement {
	Statement::from_sql_and_values(
		DbBackend::Postgres,
		sql.replace(FILTER_MARK, FILTER),
		[
			window.from.fixed_offset().into(),
			window.to.fixed_offset().into(),
			window.appeals.into(),
			APPEAL.into(),
			window.projects.clone().into(),
			window.categories.clone().into()
		]
	)
}

fn window_only(sql: &str, window: &Window) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, [
		window.from.fixed_offset().into(),
		window.to.fixed_offset().into()
	])
}

async fn rows<T: FromQueryResult>(
	db: &impl ConnectionTrait,
	sql: &str,
	window: &Window
) -> Result<Vec<T>, DbErr> {
	T::find_by_statement(statement(sql, window)).all(db).await
}

fn list(raw: Option<&str>) -> Vec<String> {
	raw.unwrap_or_default()
		.split(',')
		.map(str::trim)
		.filter(|item| !item.is_empty())
		.map(str::to_owned)
		.collect()
}

fn projects(raw: Option<&str>) -> SupportResult<Vec<Uuid>> {
	list(raw)
		.iter()
		.map(|id| {
			Uuid::parse_str(id)
				.map_err(|_| SupportError::invalid("project_id must be project UUIDs"))
		})
		.collect()
}

async fn agent_stats(
	db: &impl ConnectionTrait,
	window: &Window,
	organizations: Vec<String>
) -> SupportResult<AgentStats> {
	let totals = AgentTotals::find_by_statement(statement(AGENT_TOTALS, window))
		.one(db)
		.await?
		.ok_or_else(|| SupportError::internal("agent stats returned no row"))?;
	let cost_per_day = DayCost::find_by_statement(window_only(COST_PER_DAY, window))
		.all(db)
		.await?;
	let total_cost: f64 = cost_per_day.iter().map(|day| day.cost_usd).sum();
	Ok(AgentStats {
		tickets: totals.tickets,
		resolved_share: share(totals.agent_resolved, totals.tickets),
		handoffs_by_reason: rows(db, HANDOFFS, window).await?,
		first_reply_secs: Percentiles {
			median: totals.first_reply_median,
			p90: totals.first_reply_p90
		},
		reopen_rate: share(totals.reopened, totals.agent_resolved),
		thumbs_down_rate: share(totals.rated_down, totals.rated),
		flag_rate: share(totals.flags, totals.replies),
		cost_per_resolved: (totals.agent_resolved > 0)
			.then(|| total_cost / totals.agent_resolved as f64),
		total_cost,
		cost_per_day,
		cost_filtered: false,
		kb_gaps: totals.kb_gaps,
		by_model: rows(db, BY_MODEL, window).await?,
		reconciliation: org_usage::reconcile(db, organizations, window.from, window.to)
			.await?
	})
}

pub(super) async fn stats(
	State(state): State<ApiState>,
	StaffGate(staff): StatsGate,
	Query(query): Query<StatsQuery>
) -> SupportResult<Json<SupportStats>> {
	let to = query.to.unwrap_or_else(Utc::now);
	let from = query.from.unwrap_or(to - TimeDelta::days(DEFAULT_DAYS));
	if from >= to {
		return Err(SupportError::invalid("from must be before to"));
	}
	let window = Window {
		from,
		to,
		appeals: staff.sees_appeals(),
		projects: projects(query.project_id.as_deref())?,
		categories: list(query.category.as_deref())
	};
	let settings = state.settings.get();
	let agent_on = settings.support_agent.any_on();
	let db = &state.database;
	let totals = Totals::find_by_statement(statement(TOTALS, &window))
		.one(db)
		.await?
		.ok_or_else(|| SupportError::internal("support stats returned no row"))?;
	let rules = SupportRules::find()
		.order_by_desc(support_rules::Column::Hits)
		.all(db)
		.await?
		.into_iter()
		.map(|rule| RuleHits {
			id: rule.id,
			name: rule.name,
			enabled: rule.enabled,
			hits: rule.hits,
			accepted: rule.accepted
		})
		.collect();
	let agent = if agent_on {
		let organizations = state
			.support_runtime
			.usage_puller()
			.organizations(&settings.support_agent);
		Some(agent_stats(db, &window, organizations).await?)
	} else {
		None
	};
	Ok(Json(SupportStats {
		from,
		to,
		open_count: totals.open_count,
		open_breakdown: OpenBreakdown {
			waiting_on_staff: totals.open_count,
			pending: totals.pending_count,
			on_hold: totals.on_hold_count
		},
		created: totals.created,
		per_day: rows(db, PER_DAY, &window).await?,
		first_reply_secs: Percentiles {
			median: totals.first_reply_median,
			p90: totals.first_reply_p90
		},
		resolution_median_secs: totals.resolution_median,
		by_category: rows(db, BY_CATEGORY, &window).await?,
		by_project: rows(db, BY_PROJECT, &window).await?,
		our_bugs_by_project: rows(db, OUR_BUGS, &window).await?,
		by_resolution: rows(db, BY_RESOLUTION, &window).await?,
		by_persona: rows::<PersonaRow>(db, BY_PERSONA, &window)
			.await?
			.into_iter()
			.map(PersonaStats::from)
			.collect(),
		rules,
		agent
	}))
}

#[cfg(test)]
mod tests {
	use super::{list, projects, share};

	#[test]
	fn filters_split_on_commas_and_shares_skip_empty_wholes() {
		assert_eq!(list(Some(" crash, ,bug ")), vec![
			"crash".to_owned(),
			"bug".to_owned()
		]);
		assert!(list(None).is_empty());
		assert!(projects(Some("not-a-uuid")).is_err());
		assert_eq!(share(1, 4), Some(0.25));
		assert_eq!(share(1, 0), None);
	}
}
