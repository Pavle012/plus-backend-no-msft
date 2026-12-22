use std::{collections::BTreeMap, sync::Arc};

use aide::transform::TransformOperation;
use axum::{Json, extract::State};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportTicketStatus},
	support_alerts,
	support_settings_history,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	Statement,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{
	ApiState,
	permissions::perm,
	settings::{Settings, merge},
	support::{
		SupportError,
		SupportResult,
		agent::{
			evals::{self, PreLaunchEval, RegressionRuns},
			fanout,
			pacing::{self, PoolUsage},
			quality::{QUALITY_HOURS, by_category}
		},
		alerts,
		history,
		persona::{self, Arm},
		settings::{PersonaArm, SupportAgentSettings},
		staff::access::StaffGate
	}
};

const TEST_DAYS: i64 = 14;
const CAP_DAYS: i64 = 7;

type SettingsReadGate = StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;
type AdminGate = StaffGate<{ perm::ADMINISTRATOR }>;

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CategoryQuality {
	thumbs_down: f64,
	flags: f64,
	reopens: f64,
	harmful: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PoolAlerts {
	switched_at: Option<DateTime<FixedOffset>>,
	switched_from: Option<String>,
	switched_to: Option<String>,
	reserve_at: Option<DateTime<FixedOffset>>,
	exhausted_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentStatus {
	turns_this_hour: u64,
	spend_today_usd: f64,
	budget_today_usd: f64,
	pacing_step: u8,
	tickets_owned: u64,
	waiting_on_support: u64,
	other_owned: u64,
	at_reply_cap_this_week: i64,
	quality: BTreeMap<String, Option<CategoryQuality>>,
	key_pool: Vec<PoolUsage>,
	pool_alerts: PoolAlerts,
	legal_check_confirmed: bool
}

#[derive(Debug, FromQueryResult)]
struct Count {
	count: i64
}

const AT_CAP: &str = "SELECT count(DISTINCT ticket_id) AS count FROM support_events
	WHERE kind = 'handoff' AND data->>'reason' = 'cap' AND created_at >= $1";

fn share_or_none(part: i64, whole: i64) -> Option<f64> {
	(whole > 0).then(|| part as f64 / whole as f64)
}

async fn quality(
	db: &impl ConnectionTrait,
	categories: &[String],
	now: DateTime<Utc>
) -> Result<BTreeMap<String, Option<CategoryQuality>>, DbErr> {
	let since = (now - TimeDelta::hours(QUALITY_HOURS)).fixed_offset();
	let rows = by_category(db, since).await?;
	Ok(categories
		.iter()
		.map(|category| {
			let quality = rows.get(category).filter(|row| row.active()).map(|row| {
				CategoryQuality {
					thumbs_down: row.thumbs_down_rate(),
					flags: row.flag_rate(),
					reopens: row.reopen_rate(),
					harmful: row.harmful
				}
			});
			(category.clone(), quality)
		})
		.collect())
}

async fn latest_alert(
	db: &impl ConnectionTrait,
	kind: &str,
	open_only: bool,
	to: Option<&str>
) -> Result<Option<support_alerts::Model>, DbErr> {
	let mut select = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(kind))
		.order_by_desc(support_alerts::Column::CreatedAt);
	if open_only {
		select = select.filter(support_alerts::Column::ResolvedAt.is_null());
	}
	if let Some(to) = to {
		select = select
			.filter(Expr::cust_with_values("support_alerts.data->>'to' = $1", [
				to.to_owned()
			]));
	}
	select.one(db).await
}

fn text(data: &Value, field: &str) -> Option<String> {
	data.get(field).and_then(Value::as_str).map(str::to_owned)
}

async fn pool_alerts(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings
) -> Result<PoolAlerts, DbErr> {
	let switch = latest_alert(db, alerts::AGENT_KEY_SWITCH, false, None).await?;
	let reserve = match pacing::overflow_key(agent) {
		Some(key) =>
			latest_alert(db, alerts::AGENT_KEY_SWITCH, false, Some(&key.organization))
				.await?,
		None => None
	};
	let exhausted = latest_alert(db, alerts::AGENT_POOL_EXHAUSTED, true, None).await?;
	Ok(PoolAlerts {
		switched_at: switch.as_ref().map(|alert| alert.created_at),
		switched_from: switch.as_ref().and_then(|alert| text(&alert.data, "from")),
		switched_to: switch.as_ref().and_then(|alert| text(&alert.data, "to")),
		reserve_at: reserve.map(|alert| alert.created_at),
		exhausted_at: exhausted.map(|alert| alert.created_at)
	})
}

pub(super) fn status_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAgentStatus")
		.summary("What the support agent is doing right now")
		.description(
			"Turns in the last hour, today's spend against today's budget and the \
			 pacing step, the tickets the agent owns, tickets handed off at a cap in \
			 the last 7 days, quality per category over the last 24 hours as shares \
			 (`null` where the agent had no replies or resolutions), key pool usage, \
			 the latest pool alerts and whether the legal check is confirmed. Requires \
			 `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn status(
	State(state): State<ApiState>,
	_staff: SettingsReadGate
) -> SupportResult<Json<AgentStatus>> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let db = &state.database;
	let now = Utc::now();
	let (spent, budget) = match pacing::day(db, agent, now).await? {
		Some(day) => (day.spent, day.budget),
		None => (
			pacing::spent(db, None, pacing::midnight(now.date_naive()), None).await?,
			0.0
		)
	};
	let owned = SupportTickets::find()
		.filter(support_tickets::Column::Assignment.eq(SupportAssignment::Agent))
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed));
	let tickets_owned = owned.clone().count(db).await?;
	let waiting_on_support = owned
		.filter(support_tickets::Column::Status.eq(SupportTicketStatus::Open))
		.count(db)
		.await?;
	let at_cap = Count::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		AT_CAP,
		[(now - TimeDelta::days(CAP_DAYS)).fixed_offset().into()]
	))
	.one(db)
	.await?
	.map_or(0, |row| row.count);
	Ok(Json(AgentStatus {
		turns_this_hour: pacing::turns_last_hour(db, now).await?,
		spend_today_usd: spent,
		budget_today_usd: budget,
		pacing_step: pacing::step(),
		tickets_owned,
		waiting_on_support,
		other_owned: tickets_owned.saturating_sub(waiting_on_support),
		at_reply_cap_this_week: at_cap,
		quality: quality(db, &settings.support.categories, now).await?,
		key_pool: pacing::pool_usage(db, agent, now).await?,
		pool_alerts: pool_alerts(db, agent).await?,
		legal_check_confirmed: agent.legal_check_confirmed
	}))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LegalCheck {
	legal_check_confirmed: bool
}

pub(super) fn legal_check_doc(op: TransformOperation) -> TransformOperation {
	op.id("confirmSupportAgentLegalCheck")
		.summary("Record that the key pool's legal check is done")
		.description(
			"Sets `support_agent.legal_check_confirmed` and writes a settings history \
			 row. Calling it again changes nothing. Requires `ADMINISTRATOR`."
		)
		.tag("support")
}

async fn change_agent(
	state: &ApiState,
	actor: i32,
	patch: Value,
	reason: &str
) -> SupportResult<(Arc<Settings>, Arc<Settings>)> {
	let (before, after) = state.settings.update_with(
		|value| {
			if let Some(section) = value.get_mut("support_agent") {
				merge(section, patch);
			}
		},
		|_, _| Ok::<(), SupportError>(())
	)?;
	history::record_or_log(
		state,
		&before,
		&after,
		Some(actor),
		json!({ "via": "panel", "reason": reason })
	)
	.await;
	Ok((before, after))
}

pub(super) async fn legal_check(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate
) -> SupportResult<Json<LegalCheck>> {
	change_agent(
		&state,
		staff.user.id,
		json!({ "legal_check_confirmed": true }),
		"legal_check"
	)
	.await?;
	tracing::info!(
		by = staff.user.id,
		"Confirmed the agent key pool's legal check"
	);
	Ok(Json(LegalCheck {
		legal_check_confirmed: true
	}))
}

#[derive(Debug, FromQueryResult)]
struct ArmRow {
	persona: String,
	tickets: i64,
	resolved: i64,
	human_requests: i64,
	rated: i64,
	thumbs_down: i64,
	reopened: i64,
	stopped: i64,
	flagged: i64
}

const BY_PERSONA: &str = "SELECT t.persona AS persona, count(*) AS tickets,
	count(*) FILTER (WHERE t.resolution IS NOT NULL) AS resolved,
	count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_events e
		WHERE e.ticket_id = t.id AND e.kind = 'handoff' AND e.data->>'reason' = 'human'))
		AS human_requests,
	count(*) FILTER (WHERE t.rating IS NOT NULL) AS rated,
	count(*) FILTER (WHERE t.rating < 0) AS thumbs_down,
	count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_events r
		JOIN support_events o ON o.ticket_id = r.ticket_id
		WHERE r.ticket_id = t.id AND r.kind = 'status' AND r.data->>'to' = 'resolved'
		AND o.kind = 'status' AND o.data->>'from' = 'resolved' AND o.data->>'to' = 'open'
		AND o.created_at > r.created_at
		AND o.created_at <= r.created_at + interval '7 days')) AS reopened,
	count(*) FILTER (WHERE t.resolution = 'no_reply') AS stopped,
	count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_reviews v
		WHERE v.ticket_id = t.id AND v.source = 'flag')) AS flagged
	FROM support_tickets t
	WHERE t.persona IS NOT NULL
	AND ($1::timestamptz IS NULL OR t.created_at >= $1)
	AND ($2::timestamptz IS NULL OR t.created_at < $2)
	GROUP BY t.persona";

#[derive(Debug, Default)]
struct Totals {
	tickets: i64,
	resolved: i64,
	human_requests: i64,
	rated: i64,
	thumbs_down: i64,
	reopened: i64,
	stopped: i64,
	flagged: i64
}

impl Totals {
	fn add(&mut self, row: &ArmRow) {
		self.tickets += row.tickets;
		self.resolved += row.resolved;
		self.human_requests += row.human_requests;
		self.rated += row.rated;
		self.thumbs_down += row.thumbs_down;
		self.reopened += row.reopened;
		self.stopped += row.stopped;
		self.flagged += row.flagged;
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ArmResults {
	arm: &'static str,
	personas: Vec<&'static str>,
	tickets: i64,
	human_requests: Option<f64>,
	thumbs_down: Option<f64>,
	reopened: Option<f64>,
	stopped_before_fix: Option<f64>,
	resolved: Option<f64>,
	flagged: Option<f64>
}

impl ArmResults {
	fn new(arm: Arm, totals: &Totals) -> Self {
		Self {
			arm: label(arm),
			personas: persona::personas(arm),
			tickets: totals.tickets,
			human_requests: share_or_none(totals.human_requests, totals.tickets),
			thumbs_down: share_or_none(totals.thumbs_down, totals.rated),
			reopened: share_or_none(totals.reopened, totals.resolved),
			stopped_before_fix: share_or_none(totals.stopped, totals.tickets),
			resolved: share_or_none(totals.resolved, totals.tickets),
			flagged: share_or_none(totals.flagged, totals.tickets)
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PersonaResults {
	started_at: Option<DateTime<FixedOffset>>,
	ends_at: Option<DateTime<FixedOffset>>,
	day: Option<i64>,
	days: i64,
	picked: Option<&'static str>,
	arms: Vec<ArmResults>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Rollout {
	launched_at: Option<DateTime<FixedOffset>>,
	window_ends_at: Option<DateTime<FixedOffset>>,
	pre_launch_eval: Option<PreLaunchEval>,
	persona_test: PersonaResults,
	regression: Option<RegressionRuns>
}

fn label(arm: Arm) -> &'static str {
	match arm {
		Arm::F => "F",
		Arm::S => "S"
	}
}

fn picked(arm: PersonaArm) -> &'static str {
	match arm {
		PersonaArm::F => "F",
		PersonaArm::S => "S"
	}
}

async fn launched_at(
	db: &impl ConnectionTrait
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	Ok(SupportSettingsHistory::find()
		.filter(Expr::cust(
			"(support_settings_history.key = 'support_agent.mode' OR \
			 starts_with(support_settings_history.key, \
			 'support_agent.category_modes.')) AND support_settings_history.after = \
			 '\"send\"'::jsonb"
		))
		.order_by_asc(support_settings_history::Column::Id)
		.one(db)
		.await?
		.map(|row| row.created_at))
}

async fn persona_test(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	launched: Option<DateTime<FixedOffset>>,
	now: DateTime<Utc>
) -> Result<PersonaResults, DbErr> {
	let ends = launched.map(|start| start + TimeDelta::days(TEST_DAYS));
	let rows = ArmRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		BY_PERSONA,
		[launched.into(), ends.into()]
	))
	.all(db)
	.await?;
	let mut f = Totals::default();
	let mut s = Totals::default();
	for row in &rows {
		match persona::arm_of(&row.persona) {
			Some(Arm::F) => f.add(row),
			Some(Arm::S) => s.add(row),
			None => {}
		}
	}
	let day = launched
		.map(|start| ((now.fixed_offset() - start).num_days() + 1).clamp(1, TEST_DAYS));
	Ok(PersonaResults {
		started_at: launched,
		ends_at: ends,
		day,
		days: TEST_DAYS,
		picked: agent.persona_arm.map(picked),
		arms: vec![ArmResults::new(Arm::F, &f), ArmResults::new(Arm::S, &s)]
	})
}

pub(super) fn rollout_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAgentRollout")
		.summary("Launch and persona test results")
		.description(
			"`launched_at` is when the agent first went to `send`, and `window_ends_at` \
			 is 14 days after it (`null` before launch). The persona test covers \
			 tickets created in that window, per arm, with rates as shares (`null` \
			 where there's nothing to divide by). Thumbs-downs are a share of rated \
			 tickets and reopens a share of resolved ones. `picked` is the arm chosen \
			 after the test. `pre_launch_eval` is the latest replay eval run recorded \
			 as `pre_launch`. `regression` sums up the runs recorded as `regression`: \
			 the live version is the latest one that passed (else the pre-launch \
			 run's), and `blocked` is set while the latest run scored lower than its \
			 baseline. Both are `null` until a run is recorded. Requires `VIEW_SUPPORT` \
			 or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn rollout(
	State(state): State<ApiState>,
	_staff: SettingsReadGate
) -> SupportResult<Json<Rollout>> {
	let settings = state.settings.get();
	let db = &state.database;
	let launched = launched_at(db).await?;
	let (pre_launch_eval, regression) = evals::rollout_runs(db).await?;
	Ok(Json(Rollout {
		launched_at: launched,
		window_ends_at: launched.map(|start| start + TimeDelta::days(TEST_DAYS)),
		pre_launch_eval,
		persona_test: persona_test(db, &settings.support_agent, launched, Utc::now())
			.await?,
		regression
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PickBody {
	arm: String
}

fn parse_arm(arm: &str) -> Option<PersonaArm> {
	match arm.trim() {
		"F" | "f" => Some(PersonaArm::F),
		"S" | "s" => Some(PersonaArm::S),
		_ => None
	}
}

pub(super) fn pick_doc(op: TransformOperation) -> TransformOperation {
	op.id("pickSupportPersonaArm")
		.summary("Pick the persona test's winning arm")
		.description(
			"Takes `arm` (`F` or `S`). Every new ticket then gets a persona from that \
			 arm, the test is turned off, and each changed key writes a settings \
			 history row. Returns the agent settings now in force. Requires \
			 `ADMINISTRATOR`."
		)
		.tag("support")
}

pub(super) async fn pick(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate,
	Json(body): Json<PickBody>
) -> SupportResult<Json<SupportAgentSettings>> {
	let arm = parse_arm(&body.arm)
		.ok_or_else(|| SupportError::invalid("arm must be F or S"))?;
	let (before, after) = change_agent(
		&state,
		staff.user.id,
		json!({ "persona_arm": arm, "persona_test": false }),
		"persona_test_pick"
	)
	.await?;
	tracing::info!(
		by = staff.user.id,
		arm = picked(arm),
		"Picked the persona test arm"
	);
	fanout::after_settings_change(&state, &before, &after, Some(staff.user.id)).await;
	Ok(Json(after.support_agent.clone()))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn arms_parse_in_either_case() {
		assert_eq!(parse_arm("F"), Some(PersonaArm::F));
		assert_eq!(parse_arm(" s "), Some(PersonaArm::S));
		assert_eq!(parse_arm("x"), None);
	}

	#[test]
	fn shares_need_a_whole() {
		assert_eq!(share_or_none(1, 0), None);
		assert_eq!(share_or_none(1, 4), Some(0.25));
	}
}
