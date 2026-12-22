use std::{
	collections::{BTreeMap, HashSet},
	sync::Arc
};

use aide::{
	generate::GenContext,
	openapi::Operation,
	operation::OperationInput,
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{FromRequestParts, State},
	http::{StatusCode, request::Parts}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{prelude::*, support_eval_runs};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	Set
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	api_tokens::ResolvedToken,
	support::{SupportError, SupportResult, agent::AgentCaller}
};

const PRE_LAUNCH: &str = "pre_launch";
const REGRESSION: &str = "regression";
const MAX_TEXT: usize = 100;
const MAX_URL: usize = 2_000;
const MAX_MODELS: usize = 10;
const MAX_ROWS: usize = 500;
const MAX_CRITERIA: usize = 20;
const MAX_CASE_IDS: usize = 10_000;

pub(in crate::api) struct EvalCaller {
	run_id: Uuid,
	token: Arc<ResolvedToken>
}

impl OperationInput for EvalCaller {
	fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
		AgentCaller::operation_input(ctx, operation);
	}
}

impl FromRequestParts<ApiState> for EvalCaller {
	type Rejection = SupportError;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState
	) -> Result<Self, SupportError> {
		let (caller, token) = AgentCaller::from_parts(parts, state, false).await?;
		Ok(Self {
			run_id: caller.run_id,
			token
		})
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum EvalKind {
	PreLaunch,
	Regression
}

impl EvalKind {
	fn as_str(self) -> &'static str {
		match self {
			Self::PreLaunch => PRE_LAUNCH,
			Self::Regression => REGRESSION
		}
	}
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub(in crate::api) struct CategoryScore {
	category: String,
	correct: Option<f64>,
	#[serde(default)]
	tickets: Option<u32>
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub(in crate::api) struct TierScore {
	model: String,
	category: String,
	correct: Option<f64>,
	#[serde(default)]
	tickets: Option<u32>
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Details {
	#[serde(default)]
	models: Vec<String>,
	#[serde(default)]
	main_model: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	baseline_model: Option<String>,
	#[serde(default)]
	dataset_tickets: Option<u32>,
	#[serde(default)]
	graded: Option<u32>,
	#[serde(default)]
	correct: Option<f64>,
	#[serde(default)]
	harmful: Option<u32>,
	#[serde(default)]
	dev_needed: Option<u32>,
	#[serde(default)]
	dev_covered: Option<u32>,
	#[serde(default)]
	cost_per_ticket_usd: Option<f64>,
	#[serde(default)]
	cost_per_resolution_usd: Option<f64>,
	#[serde(default)]
	by_category: Vec<CategoryScore>,
	#[serde(default)]
	by_tier: Vec<TierScore>,
	#[serde(default)]
	criteria: BTreeMap<String, Option<f64>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	regression_case_ids: Option<Vec<Uuid>>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct EvalRunBody {
	kind: EvalKind,
	prompt_version: String,
	#[serde(default)]
	models: Vec<String>,
	main_model: Option<String>,
	baseline_model: Option<String>,
	ran_by: Option<String>,
	dataset_tickets: Option<u32>,
	tickets: u32,
	score: f64,
	baseline_version: Option<String>,
	baseline_score: Option<f64>,
	passed: bool,
	results_url: Option<String>,
	graded: Option<u32>,
	correct: Option<f64>,
	harmful: Option<u32>,
	dev_needed: Option<u32>,
	dev_covered: Option<u32>,
	cost_per_ticket_usd: Option<f64>,
	cost_per_resolution_usd: Option<f64>,
	#[serde(default)]
	by_category: Vec<CategoryScore>,
	#[serde(default)]
	by_tier: Vec<TierScore>,
	#[serde(default)]
	criteria: BTreeMap<String, Option<f64>>,
	#[serde(default)]
	regression_case_ids: Option<Vec<Uuid>>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct EvalRunSaved {
	id: Uuid,
	created_at: DateTime<FixedOffset>
}

pub(super) fn record_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentEvalRun")
		.summary("Record a replay eval run")
		.description(
			"Stores the summary of one replay eval run: `pre_launch` for the run before \
			 launch, `regression` for a run that gates a prompt, model, tool or \
			 guardrail change. `passed` is false when the run scored lower than \
			 `baseline_version`. `main_model` is the model the replay ran as its main \
			 model; a canary only counts runs whose `main_model` matches its model. \
			 `baseline_model` is the main model the `baseline_version` run used; a \
			 canary only counts runs whose `baseline_model` matches the live model \
			 (Sonnet when none is set). \
			 `regression_case_ids` lists the regression set cases the run replayed (the \
			 `id`s from the export); a canary only counts a run that replayed every \
			 current case. \
			 Scores and shares are 0 to 1. Works while the agent is off, so the eval \
			 can run before launch. The latest runs show in the rollout view."
		)
		.tag("support-agent")
}

fn short_text(name: &str, value: &str, max: usize) -> SupportResult<()> {
	let count = value.trim().chars().count();
	if count == 0 || count > max {
		return Err(SupportError::invalid(format!(
			"{name} is 1 to {max} characters"
		)));
	}
	Ok(())
}

fn share(name: &str, value: Option<f64>) -> SupportResult<()> {
	match value {
		Some(value) if !value.is_finite() || !(0.0..=1.0).contains(&value) => Err(
			SupportError::invalid(format!("{name} is a share from 0 to 1"))
		),
		_ => Ok(())
	}
}

fn cost(name: &str, value: Option<f64>) -> SupportResult<()> {
	match value {
		Some(value) if !value.is_finite() || value < 0.0 => Err(SupportError::invalid(
			format!("{name} must be zero or more")
		)),
		_ => Ok(())
	}
}

fn validate(body: &EvalRunBody) -> SupportResult<()> {
	short_text("prompt_version", &body.prompt_version, MAX_TEXT)?;
	if let Some(version) = &body.baseline_version {
		short_text("baseline_version", version, MAX_TEXT)?;
	}
	if let Some(ran_by) = &body.ran_by {
		short_text("ran_by", ran_by, MAX_TEXT)?;
	}
	if body.models.len() > MAX_MODELS {
		return Err(SupportError::invalid("models has at most 10 entries"));
	}
	for model in &body.models {
		short_text("models", model, MAX_TEXT)?;
	}
	if let Some(model) = &body.main_model {
		short_text("main_model", model, MAX_TEXT)?;
	}
	if let Some(model) = &body.baseline_model {
		short_text("baseline_model", model, MAX_TEXT)?;
	}
	if let Some(url) = &body.results_url
		&& (url.chars().count() > MAX_URL
			|| !(url.starts_with("https://") || url.starts_with("http://")))
	{
		return Err(SupportError::invalid(
			"results_url must be an http or https link of at most 2,000 characters"
		));
	}
	share("score", Some(body.score))?;
	share("baseline_score", body.baseline_score)?;
	share("correct", body.correct)?;
	cost("cost_per_ticket_usd", body.cost_per_ticket_usd)?;
	cost("cost_per_resolution_usd", body.cost_per_resolution_usd)?;
	if body.by_category.len() > MAX_ROWS || body.by_tier.len() > MAX_ROWS {
		return Err(SupportError::invalid(
			"by_category and by_tier have at most 500 rows each"
		));
	}
	for row in &body.by_category {
		short_text("by_category.category", &row.category, MAX_TEXT)?;
		share("by_category.correct", row.correct)?;
	}
	for row in &body.by_tier {
		short_text("by_tier.model", &row.model, MAX_TEXT)?;
		short_text("by_tier.category", &row.category, MAX_TEXT)?;
		share("by_tier.correct", row.correct)?;
	}
	if body
		.regression_case_ids
		.as_ref()
		.is_some_and(|ids| ids.len() > MAX_CASE_IDS)
	{
		return Err(SupportError::invalid(
			"regression_case_ids has at most 10,000 entries"
		));
	}
	if body.criteria.len() > MAX_CRITERIA {
		return Err(SupportError::invalid("criteria has at most 20 entries"));
	}
	for (name, rate) in &body.criteria {
		short_text("criteria", name, MAX_TEXT)?;
		share("criteria", *rate)?;
	}
	Ok(())
}

fn trimmed(value: Option<String>) -> Option<String> {
	value
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty())
}

pub(super) async fn record(
	State(state): State<ApiState>,
	caller: EvalCaller,
	Json(body): Json<EvalRunBody>
) -> SupportResult<(StatusCode, Json<EvalRunSaved>)> {
	validate(&body)?;
	let details = Details {
		models: body
			.models
			.iter()
			.map(|model| model.trim().to_owned())
			.collect(),
		main_model: trimmed(body.main_model),
		baseline_model: trimmed(body.baseline_model),
		dataset_tickets: body.dataset_tickets,
		graded: body.graded,
		correct: body.correct,
		harmful: body.harmful,
		dev_needed: body.dev_needed,
		dev_covered: body.dev_covered,
		cost_per_ticket_usd: body.cost_per_ticket_usd,
		cost_per_resolution_usd: body.cost_per_resolution_usd,
		by_category: body.by_category,
		by_tier: body.by_tier,
		criteria: body.criteria,
		regression_case_ids: body.regression_case_ids
	};
	let summary = serde_json::to_value(&details)
		.map_err(|error| SupportError::internal(error.to_string()))?;
	let saved = support_eval_runs::ActiveModel {
		id: Set(Uuid::now_v7()),
		kind: Set(body.kind.as_str().to_owned()),
		run_id: Set(caller.run_id),
		token_id: Set(Some(caller.token.id)),
		token_label: Set(Some(caller.token.label.clone())),
		ran_by: Set(trimmed(body.ran_by)),
		prompt_version: Set(body.prompt_version.trim().to_owned()),
		tickets: Set(i32::try_from(body.tickets).unwrap_or(i32::MAX)),
		score: Set(body.score),
		baseline_version: Set(trimmed(body.baseline_version)),
		baseline_score: Set(body.baseline_score),
		passed: Set(body.passed),
		results_url: Set(trimmed(body.results_url)),
		summary: Set(summary),
		created_at: Set(Utc::now().fixed_offset())
	}
	.insert(&state.database)
	.await?;
	tracing::info!(
		kind = saved.kind,
		prompt_version = saved.prompt_version,
		score = saved.score,
		passed = saved.passed,
		"Recorded a replay eval run"
	);
	Ok((
		StatusCode::CREATED,
		Json(EvalRunSaved {
			id: saved.id,
			created_at: saved.created_at
		})
	))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct PreLaunchEval {
	ran_at: DateTime<FixedOffset>,
	prompt_version: String,
	models: Vec<String>,
	ran_by: Option<String>,
	tickets: i32,
	dataset_tickets: Option<u32>,
	score: f64,
	graded: Option<u32>,
	correct: Option<f64>,
	harmful: Option<u32>,
	dev_needed: Option<u32>,
	dev_covered: Option<u32>,
	cost_per_ticket_usd: Option<f64>,
	cost_per_resolution_usd: Option<f64>,
	by_category: Vec<CategoryScore>,
	by_tier: Vec<TierScore>,
	criteria: BTreeMap<String, Option<f64>>,
	results_url: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct BlockedRun {
	version: String,
	score: f64,
	ran_at: DateTime<FixedOffset>,
	live_version: Option<String>,
	live_score: Option<f64>,
	results_url: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct RegressionRuns {
	enabled: bool,
	runs: u64,
	last_run_at: DateTime<FixedOffset>,
	last_version: String,
	last_score: f64,
	last_passed: bool,
	live_version: Option<String>,
	live_score: Option<f64>,
	blocked: Option<BlockedRun>
}

fn details(run: &support_eval_runs::Model) -> Details {
	serde_json::from_value(run.summary.clone()).unwrap_or_default()
}

pub(super) fn missing_cases(run: &support_eval_runs::Model, current: &[Uuid]) -> usize {
	let replayed: HashSet<Uuid> = details(run)
		.regression_case_ids
		.unwrap_or_default()
		.into_iter()
		.collect();
	current.iter().filter(|id| !replayed.contains(id)).count()
}

fn pre_launch(run: support_eval_runs::Model) -> PreLaunchEval {
	let details = details(&run);
	PreLaunchEval {
		ran_at: run.created_at,
		prompt_version: run.prompt_version,
		models: details.models,
		ran_by: run.ran_by.or(run.token_label),
		tickets: run.tickets,
		dataset_tickets: details.dataset_tickets,
		score: run.score,
		graded: details.graded,
		correct: details.correct,
		harmful: details.harmful,
		dev_needed: details.dev_needed,
		dev_covered: details.dev_covered,
		cost_per_ticket_usd: details.cost_per_ticket_usd,
		cost_per_resolution_usd: details.cost_per_resolution_usd,
		by_category: details.by_category,
		by_tier: details.by_tier,
		criteria: details.criteria,
		results_url: run.results_url
	}
}

async fn latest(
	db: &impl ConnectionTrait,
	kind: &str,
	passed_only: bool
) -> Result<Option<support_eval_runs::Model>, DbErr> {
	let mut select = SupportEvalRuns::find()
		.filter(support_eval_runs::Column::Kind.eq(kind))
		.order_by_desc(support_eval_runs::Column::CreatedAt)
		.order_by_desc(support_eval_runs::Column::Id);
	if passed_only {
		select = select.filter(support_eval_runs::Column::Passed.eq(true));
	}
	select.one(db).await
}

pub(in crate::api) async fn rollout_runs(
	db: &impl ConnectionTrait
) -> Result<(Option<PreLaunchEval>, Option<RegressionRuns>), DbErr> {
	let before_launch = latest(db, PRE_LAUNCH, false).await?;
	let Some(last) = latest(db, REGRESSION, false).await? else {
		return Ok((before_launch.map(pre_launch), None));
	};
	let runs = SupportEvalRuns::find()
		.filter(support_eval_runs::Column::Kind.eq(REGRESSION))
		.count(db)
		.await?;
	let live = match latest(db, REGRESSION, true).await? {
		Some(run) => Some(run),
		None => before_launch.clone()
	};
	let live_version = live.as_ref().map(|run| run.prompt_version.clone());
	let live_score = live.as_ref().map(|run| run.score);
	let blocked = (!last.passed).then(|| BlockedRun {
		version: last.prompt_version.clone(),
		score: last.score,
		ran_at: last.created_at,
		live_version: last
			.baseline_version
			.clone()
			.or_else(|| live_version.clone()),
		live_score: last.baseline_score.or(live_score),
		results_url: last.results_url.clone()
	});
	Ok((
		before_launch.map(pre_launch),
		Some(RegressionRuns {
			enabled: true,
			runs,
			last_run_at: last.created_at,
			last_version: last.prompt_version,
			last_score: last.score,
			last_passed: last.passed,
			live_version,
			live_score,
			blocked
		})
	))
}
