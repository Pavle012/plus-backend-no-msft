use std::{collections::HashSet, iter, sync::Arc, time::Duration};

use aide::transform::TransformOperation;
use axum::{Json, extract::State};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{prelude::*, support_eval_runs, support_settings_history};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Statement
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::time::{MissedTickBehavior, interval};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	settings::{Settings, merge},
	support::{
		SupportError,
		SupportResult,
		agent::{
			evals,
			pacing,
			quality::{self, Quality},
			regression
		},
		alerts,
		history,
		persona,
		settings::{AgentCanary, SupportAgentSettings},
		staff::{access::StaffGate, views::user_names}
	}
};

const SALT: &[u8] = b"support-agent-canary";
const DEFAULT_SHARE: u32 = 10;
const MIN_RESOLVED: i64 = 30;
const PROMOTE_DAYS: i64 = 3;
const PROMOTE_RESOLVED: i64 = 100;
const MAX_DAYS: i64 = 14;
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
const PROMPT_VERSION_KEY: &str = "support_agent.canary.prompt_version";
const DEFAULT_PROMPT_VERSION: &str = "agent-v4-2026-12-17";
const DEFAULT_MODEL: &str = "sonnet";
const REGRESSION: &str = "regression";
const MAX_OPTIONS: i64 = 100;
const MAX_GATE_RUNS: u64 = 1_000;
const VERSIONS_SQL: &str = "SELECT v.version, v.first_seen_at, v.last_seen_at, g.passed AS gate_passed
	FROM (
		SELECT version, min(at) AS first_seen_at, max(at) AS last_seen_at
		FROM (
			SELECT prompt_version AS version, started_at AS at FROM support_agent_turns
			WHERE prompt_version IS NOT NULL
			UNION ALL
			SELECT prompt_version, created_at FROM support_eval_runs
		) seen
		GROUP BY version
	) v
	LEFT JOIN LATERAL (
		SELECT r.passed FROM support_eval_runs r
		WHERE r.kind = 'regression' AND r.prompt_version = v.version
		ORDER BY r.created_at DESC, r.id DESC LIMIT 1
	) g ON true
	ORDER BY v.last_seen_at DESC, v.version
	LIMIT $1";

type ReadGate = StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;
type AdminGate = StaffGate<{ perm::ADMINISTRATOR }>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Assigned {
	pub(super) canary_id: Option<Uuid>,
	pub(super) prompt_version: Option<String>,
	pub(super) model: Option<String>
}

fn in_canary(canary: &AgentCanary, contact_id: Uuid) -> bool {
	let mut salt = SALT.to_vec();
	salt.extend_from_slice(canary.id.as_bytes());
	persona::percentile(contact_id, &salt) < canary.share
}

pub(super) fn assign(agent: &SupportAgentSettings, contact_id: Uuid) -> Assigned {
	match &agent.canary {
		Some(canary) if in_canary(canary, contact_id) => Assigned {
			canary_id: Some(canary.id),
			prompt_version: Some(canary.prompt_version.clone()),
			model: canary.model.clone().or_else(|| agent.live_model.clone())
		},
		_ => Assigned {
			canary_id: None,
			prompt_version: agent.live_prompt_version.clone(),
			model: agent.live_model.clone()
		}
	}
}

#[derive(Debug, FromQueryResult)]
struct CohortRow {
	canary: bool,
	resolved: i64,
	thumbs_down: i64,
	reopens: i64,
	replies: i64,
	flags: i64,
	harmful: i64
}

impl CohortRow {
	fn quality(&self) -> Quality {
		Quality {
			category: String::new(),
			resolved: self.resolved,
			thumbs_down: self.thumbs_down,
			reopens: self.reopens,
			replies: self.replies,
			flags: self.flags,
			harmful: self.harmful,
			reopen_base: self.resolved
		}
	}
}

const COHORTS: &str = "WITH turns AS (
		SELECT a.ticket_id, a.started_at, COALESCE(a.canary_id = $2, false) AS canary,
			(a.canary_id IS DISTINCT FROM $2 OR a.main_model IS NULL
				OR a.main_model = $3::text
				OR ($4 AND $3::text = ANY(string_to_array(a.main_model, '-')))) AS counted
		FROM support_agent_turns a
		WHERE a.started_at >= $1
	), resolved AS (
		SELECT r.ticket_id, w.canary, r.rating, r.resolved_at
		FROM (
			SELECT DISTINCT ON (e.ticket_id) e.ticket_id, t.rating,
				e.created_at AS resolved_at
			FROM support_events e
			JOIN support_tickets t ON t.id = e.ticket_id
			WHERE e.kind = 'status' AND e.data->>'to' = 'resolved'
			AND e.data->>'reason' = 'agent' AND e.created_at >= $1
			AND e.ticket_id IN (SELECT ticket_id FROM turns)
			ORDER BY e.ticket_id, e.created_at
		) r
		JOIN LATERAL (
			SELECT u.canary, u.counted FROM turns u
			WHERE u.ticket_id = r.ticket_id AND u.started_at <= r.resolved_at
			ORDER BY u.started_at DESC LIMIT 1
		) w ON w.counted
	), replies AS (
		SELECT w.canary,
			EXISTS (SELECT 1 FROM support_reviews v WHERE v.message_id = m.id
				AND v.source = 'flag') AS flagged
		FROM support_messages m
		JOIN LATERAL (
			SELECT u.canary, u.counted FROM turns u
			WHERE u.ticket_id = m.ticket_id AND u.started_at <= m.created_at
			ORDER BY u.started_at DESC LIMIT 1
		) w ON w.counted
		WHERE m.author_kind = 'agent' AND NOT m.internal AND m.delivery = 'sent'
		AND m.created_at >= $1 AND m.ticket_id IN (SELECT ticket_id FROM turns)
	), harmful AS (
		SELECT w.canary
		FROM support_reviews v
		LEFT JOIN support_messages m ON m.id = v.message_id
		JOIN LATERAL (
			SELECT u.canary, u.counted FROM turns u
			WHERE u.ticket_id = v.ticket_id
			AND u.started_at <= COALESCE(m.created_at, v.created_at)
			ORDER BY u.started_at DESC LIMIT 1
		) w ON w.counted
		WHERE COALESCE(v.reviewed_at, v.created_at) >= $1
		AND v.ticket_id IN (SELECT ticket_id FROM turns)
		AND (v.verdict = 'harmful' OR (v.flag_kind = 'unsafe' AND v.verdict IS NULL))
	)
	SELECT k.canary,
		(SELECT count(*) FROM resolved r WHERE r.canary = k.canary) AS resolved,
		(SELECT count(*) FROM resolved r WHERE r.canary = k.canary AND r.rating < 0)
			AS thumbs_down,
		(SELECT count(*) FROM resolved r WHERE r.canary = k.canary AND EXISTS (
			SELECT 1 FROM support_events o WHERE o.ticket_id = r.ticket_id
			AND o.kind = 'status' AND o.data->>'from' = 'resolved'
			AND o.data->>'to' = 'open' AND o.created_at > r.resolved_at
			AND o.created_at <= r.resolved_at + interval '7 days')) AS reopens,
		(SELECT count(*) FROM replies p WHERE p.canary = k.canary) AS replies,
		(SELECT count(*) FROM replies p WHERE p.canary = k.canary AND p.flagged) AS flags,
		(SELECT count(*) FROM harmful h WHERE h.canary = k.canary) AS harmful
	FROM (VALUES (true), (false)) AS k(canary)";

const QUEUE_REVIEWS: &str = "INSERT INTO support_reviews (id, ticket_id, source, created_at)
	SELECT gen_random_uuid(), c.ticket_id, 'canary', now()
	FROM (
		SELECT DISTINCT ON (a.ticket_id) a.ticket_id
		FROM (
			SELECT ticket_id, min(started_at) AS since
			FROM support_agent_turns
			WHERE canary_id IS NOT NULL AND started_at >= now() - interval '30 days'
			GROUP BY ticket_id, canary_id
		) a
		WHERE EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = a.ticket_id
			AND e.kind = 'status' AND e.data->>'to' = 'resolved'
			AND e.created_at >= a.since)
		AND NOT EXISTS (SELECT 1 FROM support_reviews r WHERE r.ticket_id = a.ticket_id
			AND r.source = 'canary' AND r.created_at >= a.since)
		ORDER BY a.ticket_id, a.since DESC
	) c";

#[derive(Debug, Clone)]
struct Cohorts {
	canary: Quality,
	live: Quality
}

async fn cohorts(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	canary: &AgentCanary
) -> Result<Cohorts, DbErr> {
	let model = gate_model(agent, canary.model.as_deref());
	let tier = pacing::models_for(0).contains(&model);
	let rows = CohortRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		COHORTS,
		[
			canary.started_at.fixed_offset().into(),
			canary.id.into(),
			model.into(),
			tier.into()
		]
	))
	.all(db)
	.await?;
	let pick = |wanted: bool| {
		rows.iter()
			.find(|row| row.canary == wanted)
			.map(CohortRow::quality)
			.unwrap_or_default()
	};
	Ok(Cohorts {
		canary: pick(true),
		live: pick(false)
	})
}

fn crossed(cohorts: &Cohorts) -> Option<&'static str> {
	if cohorts.canary.harmful > 0 {
		return Some("harmful");
	}
	if cohorts.canary.resolved < MIN_RESOLVED {
		return None;
	}
	let live = &cohorts.live;
	let baseline = (live.reopen_base > 0).then(|| live.reopen_rate());
	quality::crossed(&cohorts.canary, baseline)
}

fn promotable(canary: &AgentCanary, cohorts: &Cohorts, now: DateTime<Utc>) -> bool {
	now - canary.started_at >= TimeDelta::days(PROMOTE_DAYS)
		&& cohorts.canary.resolved >= PROMOTE_RESOLVED
		&& crossed(cohorts).is_none()
}

pub(in crate::api) async fn queue_reviews(
	db: &impl ConnectionTrait
) -> Result<(), DbErr> {
	db.execute_unprepared(QUEUE_REVIEWS).await?;
	Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
	Start,
	Stop,
	Promote,
	Rollback,
	Expired
}

impl End {
	fn reason(self) -> &'static str {
		match self {
			Self::Start => "canary_start",
			Self::Stop => "canary_stop",
			Self::Promote => "canary_promote",
			Self::Rollback => "canary_rollback",
			Self::Expired => "canary_expired"
		}
	}
}

async fn change(
	state: &ApiState,
	actor: Option<i32>,
	patch: Value,
	why: End,
	extra: Map<String, Value>,
	guard: impl FnOnce(&SupportAgentSettings) -> SupportResult<()>
) -> SupportResult<(Arc<Settings>, Arc<Settings>)> {
	let (before, after) = state.settings.update_with(
		|value| {
			if let Some(section) = value.get_mut("support_agent") {
				merge(section, patch);
			}
		},
		|before, _| guard(&before.support_agent)
	)?;
	let mut data = extra;
	data.insert(
		"via".to_owned(),
		json!(if actor.is_some() { "panel" } else { "system" })
	);
	data.insert("reason".to_owned(), json!(why.reason()));
	history::record_or_log(state, &before, &after, actor, Value::Object(data)).await;
	Ok((before, after))
}

fn same_canary(id: Uuid) -> impl FnOnce(&SupportAgentSettings) -> SupportResult<()> {
	move |agent| match &agent.canary {
		Some(canary) if canary.id == id => Ok(()),
		_ => Err(no_canary())
	}
}

fn no_canary() -> SupportError {
	SupportError::conflict("no_canary", "No canary is running")
}

fn numbers(cohorts: &Cohorts) -> Value {
	json!(CanaryNumbers {
		canary: CohortView::new(&cohorts.canary),
		live: CohortView::new(&cohorts.live)
	})
}

fn day_of(canary: &AgentCanary, now: DateTime<Utc>) -> i64 {
	((now - canary.started_at).num_days() + 1).clamp(1, MAX_DAYS)
}

fn ended_data(
	canary: &AgentCanary,
	cohorts: &Cohorts,
	limit: Option<&'static str>
) -> Map<String, Value> {
	let mut extra = Map::new();
	extra.insert("canary_id".to_owned(), json!(canary.id));
	extra.insert("prompt_version".to_owned(), json!(canary.prompt_version));
	extra.insert("model".to_owned(), json!(canary.model));
	extra.insert("day".to_owned(), json!(day_of(canary, Utc::now())));
	extra.insert("resolved".to_owned(), json!(cohorts.canary.resolved));
	extra.insert("limit".to_owned(), json!(limit));
	extra.insert("numbers".to_owned(), numbers(cohorts));
	extra
}

async fn end_on_its_own(
	state: &ApiState,
	canary: &AgentCanary,
	why: End,
	limit: Option<&'static str>,
	cohorts: &Cohorts
) -> SupportResult<()> {
	change(
		state,
		None,
		json!({ "canary": null }),
		why,
		ended_data(canary, cohorts, limit),
		same_canary(canary.id)
	)
	.await?;
	let kind = match why {
		End::Rollback => alerts::AGENT_CANARY_ROLLBACK,
		_ => alerts::AGENT_CANARY_EXPIRED
	};
	tracing::warn!(
		prompt_version = canary.prompt_version,
		model = canary.model,
		limit,
		reason = why.reason(),
		"the agent canary ended on its own"
	);
	pacing::raise(
		state,
		kind,
		json!({
			"canary_id": canary.id,
			"prompt_version": canary.prompt_version,
			"model": canary.model,
			"limit": limit,
			"numbers": numbers(cohorts),
		})
	)
	.await?;
	Ok(())
}

pub(in crate::api) async fn check(state: &ApiState) -> SupportResult<()> {
	let db = &state.database;
	queue_reviews(db).await?;
	let settings = state.settings.get();
	let Some(canary) = settings.support_agent.canary.clone() else {
		return Ok(());
	};
	let cohorts = cohorts(db, &settings.support_agent, &canary).await?;
	if let Some(limit) = crossed(&cohorts) {
		return end_on_its_own(state, &canary, End::Rollback, Some(limit), &cohorts)
			.await;
	}
	if Utc::now() - canary.started_at >= TimeDelta::days(MAX_DAYS) {
		return end_on_its_own(state, &canary, End::Expired, None, &cohorts).await;
	}
	Ok(())
}

pub(in crate::api) async fn check_now(state: &ApiState) {
	if let Err(error) = check(state).await {
		tracing::warn!(%error, "the agent canary check failed");
	}
}

pub(in crate::api) fn spawn_canary_check(state: ApiState) {
	tokio::spawn(async move {
		let mut every = interval(CHECK_EVERY);
		every.set_missed_tick_behavior(MissedTickBehavior::Delay);
		every.tick().await;
		loop {
			every.tick().await;
			check_now(&state).await;
		}
	});
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub(super) struct CohortView {
	resolved: i64,
	thumbs_down: Option<f64>,
	flags: Option<f64>,
	reopens: Option<f64>,
	harmful: i64
}

impl CohortView {
	fn new(quality: &Quality) -> Self {
		let share =
			|part: i64, whole: i64| (whole > 0).then(|| quality::share(part, whole));
		Self {
			resolved: quality.resolved,
			thumbs_down: share(quality.thumbs_down, quality.resolved),
			flags: share(quality.flags, quality.replies),
			reopens: share(quality.reopens, quality.reopen_base),
			harmful: quality.harmful
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RunningCanary {
	id: Uuid,
	prompt_version: String,
	model: Option<String>,
	share: u32,
	started_at: DateTime<Utc>,
	started_by: Option<i32>,
	started_by_name: Option<String>,
	day: i64,
	max_days: i64,
	canary: CohortView,
	live: CohortView,
	judged: bool,
	crossed: Option<&'static str>,
	promote_from: DateTime<Utc>,
	promote_resolved: i64,
	can_promote: bool,
	gate_passed: Option<bool>
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub(super) struct CanaryNumbers {
	canary: CohortView,
	live: CohortView
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct EndedCanary {
	prompt_version: Option<String>,
	model: Option<String>,
	ended_at: DateTime<FixedOffset>,
	reason: Option<String>,
	ended_by: Option<i32>,
	ended_by_name: Option<String>,
	day: Option<i64>,
	resolved: Option<i64>,
	limit: Option<String>,
	numbers: Option<CanaryNumbers>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CanaryState {
	live_prompt_version: Option<String>,
	live_model: Option<String>,
	running: Option<RunningCanary>,
	last_ended: Option<EndedCanary>
}

async fn gate_passed(
	db: &impl ConnectionTrait,
	prompt_version: &str
) -> Result<Option<bool>, DbErr> {
	Ok(SupportEvalRuns::find()
		.filter(support_eval_runs::Column::Kind.eq(REGRESSION))
		.filter(support_eval_runs::Column::PromptVersion.eq(prompt_version))
		.order_by_desc(support_eval_runs::Column::CreatedAt)
		.order_by_desc(support_eval_runs::Column::Id)
		.one(db)
		.await?
		.map(|run| run.passed))
}

fn live_version(agent: &SupportAgentSettings) -> &str {
	agent
		.live_prompt_version
		.as_deref()
		.unwrap_or(DEFAULT_PROMPT_VERSION)
}

fn model_matches(ran: &str, model: &str) -> bool {
	ran == model
		|| (pacing::models_for(0).contains(&model)
			&& ran.split('-').any(|part| part == model))
}

fn gate_model<'a>(agent: &'a SupportAgentSettings, model: Option<&'a str>) -> &'a str {
	model
		.or(agent.live_model.as_deref())
		.unwrap_or(DEFAULT_MODEL)
}

fn live_model(agent: &SupportAgentSettings) -> &str {
	agent.live_model.as_deref().unwrap_or(DEFAULT_MODEL)
}

fn summary_model(run: &support_eval_runs::Model, key: &str, model: &str) -> bool {
	run.summary
		.get(key)
		.and_then(Value::as_str)
		.is_some_and(|ran| model_matches(ran, model))
}

fn ran_model(run: &support_eval_runs::Model, model: &str) -> bool {
	summary_model(run, "main_model", model)
}

fn against_live(run: &support_eval_runs::Model, live_model: &str) -> bool {
	summary_model(run, "baseline_model", live_model)
}

enum Gate {
	Passed,
	Failed,
	NotRun,
	Stale(usize)
}

impl Gate {
	fn passed(&self) -> Option<bool> {
		match self {
			Self::NotRun => None,
			Self::Passed => Some(true),
			Self::Failed | Self::Stale(_) => Some(false)
		}
	}

	fn require(self) -> SupportResult<()> {
		match self {
			Self::Passed => Ok(()),
			Self::Failed => Err(SupportError::conflict(
				"gate_failed",
				"The latest regression run for this version scored lower than the live one"
			)),
			Self::NotRun => Err(SupportError::conflict(
				"gate_not_run",
				"Run the regression set for this version and model against the live one \
				 first"
			)),
			Self::Stale(missing) => Err(SupportError::conflict(
				"gate_stale",
				format!(
					"The latest regression run for this version didn't replay {missing} \
					 of the current regression cases. Run it again first."
				)
			))
		}
	}
}

async fn gate_for(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	prompt_version: &str,
	model: Option<&str>
) -> Result<Gate, DbErr> {
	let model = gate_model(agent, model);
	let live_model = live_model(agent);
	let runs = SupportEvalRuns::find()
		.filter(support_eval_runs::Column::Kind.eq(REGRESSION))
		.filter(support_eval_runs::Column::PromptVersion.eq(prompt_version))
		.filter(support_eval_runs::Column::BaselineVersion.eq(live_version(agent)))
		.order_by_desc(support_eval_runs::Column::CreatedAt)
		.order_by_desc(support_eval_runs::Column::Id)
		.limit(MAX_OPTIONS as u64)
		.all(db)
		.await?;
	let Some(run) = runs
		.iter()
		.find(|run| ran_model(run, model) && against_live(run, live_model))
	else {
		return Ok(Gate::NotRun);
	};
	if !run.passed {
		return Ok(Gate::Failed);
	}
	let missing = evals::missing_cases(run, &regression::current_ids(db).await?);
	Ok(if missing > 0 {
		Gate::Stale(missing)
	} else {
		Gate::Passed
	})
}

async fn last_ended(db: &impl ConnectionTrait) -> Result<Option<EndedCanary>, DbErr> {
	let Some(row) = SupportSettingsHistory::find()
		.filter(support_settings_history::Column::Key.eq(PROMPT_VERSION_KEY))
		.filter(support_settings_history::Column::After.is_null())
		.order_by_desc(support_settings_history::Column::Id)
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let names = user_names(db, row.actor_user_id).await?;
	let field = |key: &str| row.data.as_ref().and_then(|data| data.get(key));
	let text = |key: &str| field(key).and_then(Value::as_str).map(str::to_owned);
	Ok(Some(EndedCanary {
		prompt_version: row
			.before
			.as_ref()
			.and_then(Value::as_str)
			.map(str::to_owned),
		model: text("model"),
		ended_at: row.created_at,
		reason: text("reason"),
		ended_by: row.actor_user_id,
		ended_by_name: row.actor_user_id.and_then(|id| names.get(&id)).cloned(),
		day: field("day").and_then(Value::as_i64),
		resolved: field("resolved").and_then(Value::as_i64),
		limit: text("limit"),
		numbers: field("numbers").and_then(|numbers| {
			serde_json::from_value(numbers.clone()).ok()
		})
	}))
}

async fn state_of(
	state: &ApiState,
	agent: &SupportAgentSettings
) -> SupportResult<CanaryState> {
	let db = &state.database;
	let running = match &agent.canary {
		Some(canary) => {
			let cohorts = cohorts(db, agent, canary).await?;
			let now = Utc::now();
			let names = user_names(db, canary.started_by).await?;
			Some(RunningCanary {
				id: canary.id,
				prompt_version: canary.prompt_version.clone(),
				model: canary.model.clone(),
				share: canary.share,
				started_at: canary.started_at,
				started_by: canary.started_by,
				started_by_name: canary.started_by.and_then(|id| names.get(&id)).cloned(),
				day: day_of(canary, now),
				max_days: MAX_DAYS,
				canary: CohortView::new(&cohorts.canary),
				live: CohortView::new(&cohorts.live),
				judged: cohorts.canary.resolved >= MIN_RESOLVED,
				crossed: crossed(&cohorts),
				promote_from: canary.started_at + TimeDelta::days(PROMOTE_DAYS),
				promote_resolved: PROMOTE_RESOLVED,
				can_promote: promotable(canary, &cohorts, now),
				gate_passed: gate_for(
					db,
					agent,
					&canary.prompt_version,
					canary.model.as_deref()
				)
				.await?
				.passed()
			})
		}
		None => None
	};
	Ok(CanaryState {
		live_prompt_version: agent.live_prompt_version.clone(),
		live_model: agent.live_model.clone(),
		running,
		last_ended: last_ended(db).await?
	})
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAgentCanary")
		.summary("The prompt or model canary")
		.description(
			"`running` is the canary in force, or `null`. Its `canary` and `live` \
			 numbers cover tickets the agent worked since it started, split by whether \
			 the contact is in the canary. Canary turns the worker reports as run on \
			 another main model than the canary's (the live model when it sets none, \
			 Sonnet when neither is set) don't count. Each agent reply, flag and \
			 harmful flag or verdict counts for the turn that sent the reply (the \
			 ticket's latest turn before it), and each agent resolution for the \
			 ticket's latest turn before it. The numbers are agent \
			 resolutions, thumbs-downs as a share \
			 of them, flagged replies as a share of agent replies, reopens within 7 \
			 days as a share of resolutions (`null` where there's nothing to divide by) \
			 and harmful flags or verdicts. `judged` turns on at 30 canary resolutions; \
			 from then on the hourly check rolls the canary back when `crossed` names a \
			 limit (`harmful` rolls back at any count). `can_promote` needs \
			 `promote_from` passed, `promote_resolved` resolutions and no limit \
			 crossed. `gate_passed` is the latest regression run for the canary's \
			 `prompt_version` against the live version, run with the canary's model as \
			 its main model (the live model when the canary sets none, Sonnet when \
			 neither is set) and with the live model as its `baseline_model` (Sonnet \
			 when none is set; `null` without such a run, `false` when it failed or \
			 didn't replay every current regression case). `last_ended` is the \
			 most recent canary that ended, with the settings history `reason` \
			 (`canary_promote`, `canary_stop`, `canary_rollback` or `canary_expired`), \
			 who ended it, the `day` it ended on, its `resolved` count, the `limit` it \
			 crossed and its `numbers` at that moment. `live_prompt_version` and \
			 `live_model` are what every other turn runs (`null` is the agent's own \
			 default). Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	_staff: ReadGate
) -> SupportResult<Json<CanaryState>> {
	let settings = state.settings.get();
	Ok(Json(state_of(&state, &settings.support_agent).await?))
}

#[derive(Debug, Serialize, FromQueryResult, JsonSchema)]
pub(super) struct VersionOption {
	version: String,
	first_seen_at: Option<DateTime<FixedOffset>>,
	last_seen_at: Option<DateTime<FixedOffset>>,
	gate_passed: Option<bool>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GateResult {
	prompt_version: String,
	model: Option<String>,
	passed: bool,
	stale: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CanaryOptions {
	live_prompt_version: Option<String>,
	live_model: Option<String>,
	prompt_versions: Vec<VersionOption>,
	models: Vec<String>,
	baseline_version: String,
	gates: Vec<GateResult>
}

async fn gates(
	db: &impl ConnectionTrait,
	baseline_version: &str,
	live_model: &str,
	models: &[String]
) -> Result<Vec<GateResult>, DbErr> {
	let runs = SupportEvalRuns::find()
		.filter(support_eval_runs::Column::Kind.eq(REGRESSION))
		.filter(support_eval_runs::Column::BaselineVersion.eq(baseline_version))
		.order_by_desc(support_eval_runs::Column::CreatedAt)
		.order_by_desc(support_eval_runs::Column::Id)
		.limit(MAX_GATE_RUNS)
		.all(db)
		.await?;
	let current = regression::current_ids(db).await?;
	let mut seen = HashSet::new();
	let mut gates = Vec::new();
	for run in runs.iter().filter(|run| against_live(run, live_model)) {
		let stale = run.passed && evals::missing_cases(run, &current) > 0;
		let ran = models
			.iter()
			.filter(|model| ran_model(run, model))
			.map(|model| Some(model.as_str()));
		for model in iter::once(None).chain(ran) {
			if seen.insert((run.prompt_version.as_str(), model)) {
				gates.push(GateResult {
					prompt_version: run.prompt_version.clone(),
					model: model.map(str::to_owned),
					passed: run.passed,
					stale
				});
			}
		}
	}
	Ok(gates)
}

pub(super) fn options_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportAgentCanaryOptions")
		.summary("Prompt versions and models a canary can start with")
		.description(
			"`prompt_versions` holds every version agent turns or eval runs have used, \
			 most recently seen first (at most 100), with when it was first and last \
			 seen and its latest regression run (`gate_passed`, `null` without one). \
			 The live version is always listed, first with `null` dates when nothing \
			 has used it yet. `models` are the agent's model tiers, \
			 plus the live model when it's something else. `baseline_version` is the \
			 live version a canary is gated against (`agent-v4-2026-12-17` while none \
			 is set). `gates` holds the latest regression run against it per prompt \
			 version and model: `model: null` is the latest run with any main model, \
			 the others the latest run whose `main_model` matches that entry of \
			 `models`. Only runs whose `baseline_model` matches the live model (Sonnet \
			 when none is set) are listed. `stale` is true when a passing run didn't \
			 replay every current regression case, so it no longer clears the gate. A \
			 pair that isn't listed hasn't been run. Requires `VIEW_SUPPORT` or \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn options(
	State(state): State<ApiState>,
	_staff: ReadGate
) -> SupportResult<Json<CanaryOptions>> {
	let db = &state.database;
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let mut prompt_versions = VersionOption::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		VERSIONS_SQL,
		[MAX_OPTIONS.into()]
	))
	.all(db)
	.await?;
	if let Some(live) = &agent.live_prompt_version
		&& !prompt_versions.iter().any(|option| option.version == *live)
	{
		prompt_versions.insert(0, VersionOption {
			version: live.clone(),
			first_seen_at: None,
			last_seen_at: None,
			gate_passed: gate_passed(db, live).await?
		});
	}
	let mut models: Vec<String> = pacing::models_for(0)
		.into_iter()
		.map(str::to_owned)
		.collect();
	if let Some(live) = &agent.live_model
		&& !models.contains(live)
	{
		models.push(live.clone());
	}
	let baseline_version = live_version(agent).to_owned();
	let gates = gates(db, &baseline_version, live_model(agent), &models).await?;
	Ok(Json(CanaryOptions {
		live_prompt_version: agent.live_prompt_version.clone(),
		live_model: agent.live_model.clone(),
		prompt_versions,
		models,
		baseline_version,
		gates
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct StartBody {
	prompt_version: String,
	model: Option<String>,
	share: Option<u32>
}

fn label(field: &str, value: &str) -> SupportResult<String> {
	let value = value.trim();
	if value.is_empty() || value.chars().count() > AgentCanary::MAX_LABEL {
		return Err(SupportError::invalid(format!(
			"{field} needs 1 to 100 characters"
		)));
	}
	Ok(value.to_owned())
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("startSupportAgentCanary")
		.summary("Start a prompt or model canary")
		.description(
			"Runs `prompt_version`, and `model` when given, on `share` percent of \
			 contacts (default 10, at most 50), picked by a hash of the contact ID with \
			 the canary's own salt. A contact stays in or out for the whole canary. \
			 Turn starts tell the agent which version to run. Every resolved ticket a \
			 canary turn worked goes to the review queue with source `canary`. Writes \
			 `support_agent.canary` with a settings history row (`reason: \
			 canary_start`). `409 canary_running` while one runs, `409 already_live` \
			 when the version is the live one, `409 gate_failed` when the latest \
			 regression run for this prompt version and model against the live version \
			 (`agent-v4-2026-12-17` while no live version is set) failed, `409 \
			 gate_not_run` when there is no such run, `409 gate_stale` when that run \
			 didn't replay every current regression case. Only runs whose `main_model` \
			 matches the model count: `model`, else the live model, else Sonnet. Their \
			 `baseline_model` must match the live model (Sonnet when none is set). Runs \
			 without a `main_model` or `baseline_model` never count. Requires \
			 `ADMINISTRATOR`."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate,
	Json(body): Json<StartBody>
) -> SupportResult<Json<CanaryState>> {
	let prompt_version = label("prompt_version", &body.prompt_version)?;
	let model = match body.model.as_deref().map(str::trim) {
		Some("") | None => None,
		Some(model) => Some(label("model", model)?)
	};
	let share = body.share.unwrap_or(DEFAULT_SHARE);
	if !(1..=50).contains(&share) {
		return Err(SupportError::invalid("share must be between 1 and 50"));
	}
	let agent = state.settings.get().support_agent.clone();
	gate_for(&state.database, &agent, &prompt_version, model.as_deref())
	.await?
	.require()?;
	let canary = AgentCanary {
		id: Uuid::now_v7(),
		prompt_version: prompt_version.clone(),
		model: model.clone(),
		share,
		started_at: Utc::now(),
		started_by: Some(staff.user.id)
	};
	let patch = json!({ "canary": canary });
	let (_, after) = change(
		&state,
		Some(staff.user.id),
		patch,
		End::Start,
		Map::new(),
		|agent| {
			if agent.canary.is_some() {
				return Err(SupportError::conflict(
					"canary_running",
					"A canary is already running. Stop or promote it first."
				));
			}
			let same_model = model.is_none() || model == agent.live_model;
			if live_version(agent) == prompt_version && same_model
			{
				return Err(SupportError::conflict(
					"already_live",
					"That version is already live"
				));
			}
			Ok(())
		}
	)
	.await?;
	tracing::info!(
		by = staff.user.id,
		prompt_version = canary.prompt_version,
		model = canary.model,
		share,
		"Started an agent canary"
	);
	Ok(Json(state_of(&state, &after.support_agent).await?))
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("stopSupportAgentCanary")
		.summary("Stop the canary")
		.description(
			"Ends the canary without promoting it. Every contact is back on the live \
			 version from their next turn. Writes a settings history row (`reason: \
			 canary_stop`). `409 no_canary` when none runs. Requires `ADMINISTRATOR`."
		)
		.tag("support")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate
) -> SupportResult<Json<CanaryState>> {
	let settings = state.settings.get();
	let canary = settings
		.support_agent
		.canary
		.clone()
		.ok_or_else(no_canary)?;
	let cohorts = cohorts(&state.database, &settings.support_agent, &canary).await?;
	let (_, after) = change(
		&state,
		Some(staff.user.id),
		json!({ "canary": null }),
		End::Stop,
		ended_data(&canary, &cohorts, None),
		same_canary(canary.id)
	)
	.await?;
	tracing::info!(
		by = staff.user.id,
		prompt_version = canary.prompt_version,
		"Stopped the agent canary"
	);
	Ok(Json(state_of(&state, &after.support_agent).await?))
}

pub(super) fn promote_doc(op: TransformOperation) -> TransformOperation {
	op.id("promoteSupportAgentCanary")
		.summary("Make the canary live for everyone")
		.description(
			"Once the canary has run 3 days and has 100 resolved tickets with no limit \
			 crossed, its `prompt_version` (and `model`, when it set one) becomes \
			 `live_prompt_version` (and `live_model`) and the canary ends. Writes \
			 settings history rows (`reason: canary_promote`). `409 no_canary` when \
			 none runs, `409 not_ready` before it qualifies, and `409 gate_failed`, \
			 `gate_not_run` or `gate_stale` like the start route when its regression \
			 run no longer clears the gate. Requires `ADMINISTRATOR`."
		)
		.tag("support")
}

pub(super) async fn promote(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate
) -> SupportResult<Json<CanaryState>> {
	let settings = state.settings.get();
	let canary = settings
		.support_agent
		.canary
		.clone()
		.ok_or_else(no_canary)?;
	let cohorts = cohorts(&state.database, &settings.support_agent, &canary).await?;
	if !promotable(&canary, &cohorts, Utc::now()) {
		return Err(SupportError::conflict(
			"not_ready",
			"A canary can be promoted after 3 days and 100 resolved tickets with no \
			 limit crossed"
		));
	}
	gate_for(
		&state.database,
		&settings.support_agent,
		&canary.prompt_version,
		canary.model.as_deref()
	)
	.await?
	.require()?;
	let mut patch = json!({
		"canary": null,
		"live_prompt_version": canary.prompt_version,
	});
	if let (Some(model), Value::Object(fields)) = (&canary.model, &mut patch) {
		fields.insert("live_model".to_owned(), json!(model));
	}
	let (_, after) = change(
		&state,
		Some(staff.user.id),
		patch,
		End::Promote,
		ended_data(&canary, &cohorts, None),
		same_canary(canary.id)
	)
	.await?;
	tracing::info!(
		by = staff.user.id,
		prompt_version = canary.prompt_version,
		model = canary.model,
		"Promoted the agent canary"
	);
	Ok(Json(state_of(&state, &after.support_agent).await?))
}
