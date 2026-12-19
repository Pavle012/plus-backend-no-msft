use std::{
	collections::{HashMap, HashSet},
	sync::atomic::{AtomicBool, AtomicU8, Ordering}
};

use chrono::{
	DateTime,
	Datelike,
	FixedOffset,
	Months,
	NaiveDate,
	NaiveTime,
	TimeDelta,
	Utc
};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportIncidentStatus,
	support_agent_keys,
	support_agent_turns,
	support_agent_usage,
	support_alerts,
	support_incidents,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QuerySelect,
	Set,
	Statement,
	sea_query::{Expr, OnConflict}
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::api::{
	ApiState,
	support::{
		SupportResult,
		alerts,
		settings::{AgentKey, AgentPacing, SupportAgentSettings}
	}
};

pub(in crate::api) const PACED_CATEGORIES: [&str; 3] = ["crash", "bug", "performance"];
const OVERFLOW_HOURS: i64 = 24;
const RECONFIRM_AHEAD_HOURS: i64 = 1;
const OVERFLOW_EMPTY_HOURS: i64 = 24;

static STEP: AtomicU8 = AtomicU8::new(0);
static EXHAUSTED: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);

pub(in crate::api) fn step() -> u8 { STEP.load(Ordering::Relaxed) }

pub(in crate::api) fn exhausted() -> bool { EXHAUSTED.load(Ordering::Relaxed) }

fn grant_on(first: NaiveDate, day: u8) -> Option<NaiveDate> {
	let last = first.checked_add_months(Months::new(1))?.pred_opt()?;
	first.with_day(u32::from(day).clamp(1, last.day()))
}

pub(in crate::api) fn grants_around(
	today: NaiveDate,
	day: u8
) -> Option<(NaiveDate, NaiveDate)> {
	let first = today.with_day(1)?;
	let this = grant_on(first, day)?;
	if this <= today {
		Some((
			this,
			grant_on(first.checked_add_months(Months::new(1))?, day)?
		))
	} else {
		Some((
			grant_on(first.checked_sub_months(Months::new(1))?, day)?,
			this
		))
	}
}

pub(in crate::api) fn midnight(date: NaiveDate) -> DateTime<FixedOffset> {
	date.and_time(NaiveTime::MIN).and_utc().fixed_offset()
}

pub(super) fn step_for(spent: f64, budget: f64, pacing: &AgentPacing) -> u8 {
	if spent <= 0.0 {
		return 0;
	}
	if budget <= 0.0 {
		return 3;
	}
	let percent = spent / budget * 100.0;
	if percent >= f64::from(pacing.hard_stop_percent) {
		3
	} else if percent >= f64::from(pacing.new_tickets_off_percent) {
		2
	} else if percent >= f64::from(pacing.opus_off_percent) {
		1
	} else {
		0
	}
}

pub(super) fn models_for(step: u8) -> Vec<&'static str> {
	if step >= 1 {
		vec!["haiku", "sonnet"]
	} else {
		vec!["haiku", "sonnet", "opus"]
	}
}

pub(in crate::api) async fn spent(
	db: &impl ConnectionTrait,
	organization: Option<&str>,
	from: DateTime<FixedOffset>,
	to: Option<DateTime<FixedOffset>>
) -> Result<f64, DbErr> {
	let mut select = SupportAgentUsage::find()
		.select_only()
		.column_as(Expr::cust("COALESCE(SUM(cost_usd), 0)::float8"), "spent")
		.filter(support_agent_usage::Column::CreatedAt.gte(from));
	if let Some(to) = to {
		select = select.filter(support_agent_usage::Column::CreatedAt.lt(to));
	}
	if let Some(organization) = organization {
		select =
			select.filter(support_agent_usage::Column::Organization.eq(organization));
	}
	let spent: Option<f64> = select.into_tuple().one(db).await?;
	Ok(spent.unwrap_or(0.0))
}

async fn empty_now(
	db: &impl ConnectionTrait,
	now: DateTime<Utc>
) -> Result<HashSet<String>, DbErr> {
	Ok(SupportAgentKeys::find()
		.filter(support_agent_keys::Column::EmptyUntil.gt(now.fixed_offset()))
		.all(db)
		.await?
		.into_iter()
		.map(|row| row.organization)
		.collect())
}

fn credit_keys(agent: &SupportAgentSettings) -> impl Iterator<Item = &AgentKey> {
	agent.key_pool.iter().filter(|key| key.grant_day.is_some())
}

pub(in crate::api) fn overflow_key(agent: &SupportAgentSettings) -> Option<&AgentKey> {
	agent.key_pool.last().filter(|key| key.grant_day.is_none())
}

fn weekday_weight(date: NaiveDate, weights: &[f64; 7]) -> f64 {
	weights[date.weekday().num_days_from_monday() as usize]
}

fn weekday_share(today: NaiveDate, next: NaiveDate, weights: &[f64; 7]) -> f64 {
	let total: f64 = today
		.iter_days()
		.take_while(|date| *date < next)
		.map(|date| weekday_weight(date, weights))
		.sum();
	if total > 0.0 {
		weekday_weight(today, weights) / total
	} else {
		1.0
	}
}

pub(in crate::api) struct Day {
	pub(in crate::api) budget: f64,
	pub(in crate::api) spent: f64,
	pub(in crate::api) step: u8
}

pub(in crate::api) async fn day(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	now: DateTime<Utc>
) -> Result<Option<Day>, DbErr> {
	if credit_keys(agent).next().is_none() {
		return Ok(None);
	}
	let today = now.date_naive();
	let start = midnight(today);
	let empty = empty_now(db, now).await?;
	let mut budget = 0.0;
	for key in credit_keys(agent) {
		let Some(day) = key.grant_day else {
			continue;
		};
		if empty.contains(&key.organization) {
			continue;
		}
		let Some((last, next)) = grants_around(today, day) else {
			continue;
		};
		let used =
			spent(db, Some(&key.organization), midnight(last), Some(start)).await?;
		let left = (f64::from(key.monthly_credit_usd) - used).max(0.0);
		budget += left * weekday_share(today, next, &agent.pacing.weekday_weights);
	}
	let spent = spent(db, None, start, None).await?;
	Ok(Some(Day {
		budget,
		spent,
		step: step_for(spent, budget, &agent.pacing)
	}))
}

pub(in crate::api) enum Pick {
	Unconfigured,
	Key {
		organization: String,
		key_ref: String
	},
	Exhausted
}

impl Pick {
	pub(super) fn key_ref(&self) -> Option<String> {
		match self {
			Self::Key { key_ref, .. } => Some(key_ref.clone()),
			_ => None
		}
	}
}

fn key_pick(key: &AgentKey) -> Pick {
	Pick::Key {
		organization: key.organization.clone(),
		key_ref: key.key_ref.clone()
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum PoolState {
	InUse,
	Empty,
	Waiting,
	Reserve
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct PoolUsage {
	organization: String,
	used_usd: f64,
	credit_usd: f64,
	next_grant: Option<DateTime<FixedOffset>>,
	state: PoolState,
	empty_until: Option<DateTime<FixedOffset>>
}

pub(in crate::api) async fn pool_usage(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	now: DateTime<Utc>
) -> Result<Vec<PoolUsage>, DbErr> {
	let empty: HashMap<String, DateTime<FixedOffset>> = SupportAgentKeys::find()
		.filter(support_agent_keys::Column::EmptyUntil.gt(now.fixed_offset()))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|row| row.empty_until.map(|until| (row.organization, until)))
		.collect();
	let in_use = match pick(db, agent, None, now).await? {
		Pick::Key { organization, .. } => Some(organization),
		_ => None
	};
	let today = now.date_naive();
	let mut usage = Vec::with_capacity(agent.key_pool.len());
	for key in &agent.key_pool {
		let window = key.grant_day.and_then(|day| grants_around(today, day));
		let (from, next_grant) = match window {
			Some((last, next)) => (midnight(last), Some(midnight(next))),
			None => (midnight(today.with_day(1).unwrap_or(today)), None)
		};
		let empty_until = empty.get(&key.organization).copied();
		let state = if empty_until.is_some() {
			PoolState::Empty
		} else if in_use.as_deref() == Some(key.organization.as_str()) {
			PoolState::InUse
		} else if key.grant_day.is_none() {
			PoolState::Reserve
		} else {
			PoolState::Waiting
		};
		usage.push(PoolUsage {
			organization: key.organization.clone(),
			used_usd: spent(db, Some(&key.organization), from, None).await?,
			credit_usd: f64::from(key.monthly_credit_usd),
			next_grant,
			state,
			empty_until
		});
	}
	Ok(usage)
}

async fn incident_overflow(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	now: DateTime<Utc>
) -> Result<bool, DbErr> {
	let Some(incident_id) = ticket.incident_id else {
		return Ok(false);
	};
	let Some(incident) = SupportIncidents::find_by_id(incident_id).one(db).await? else {
		return Ok(false);
	};
	if incident.status != SupportIncidentStatus::Active {
		return Ok(false);
	}
	match incident.overflow_until {
		Some(until) => Ok(until > now),
		None => {
			let mut active: support_incidents::ActiveModel = incident.into();
			active.overflow_until = Set(Some(
				(now + TimeDelta::hours(OVERFLOW_HOURS)).fixed_offset()
			));
			active.update(db).await?;
			Ok(true)
		}
	}
}

pub(in crate::api) async fn pick(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: Option<&support_tickets::Model>,
	now: DateTime<Utc>
) -> Result<Pick, DbErr> {
	if agent.key_pool.is_empty() {
		return Ok(Pick::Unconfigured);
	}
	let empty = empty_now(db, now).await?;
	if let Some(key) = credit_keys(agent).find(|key| !empty.contains(&key.organization)) {
		return Ok(key_pick(key));
	}
	let Some(overflow) =
		overflow_key(agent).filter(|key| !empty.contains(&key.organization))
	else {
		return Ok(Pick::Exhausted);
	};
	if agent.overflow {
		return Ok(key_pick(overflow));
	}
	if let Some(ticket) = ticket
		&& incident_overflow(db, ticket, now).await?
	{
		return Ok(key_pick(overflow));
	}
	Ok(Pick::Exhausted)
}

pub(in crate::api) fn organization_of<'a>(
	agent: &'a SupportAgentSettings,
	key_ref: &str
) -> Option<&'a AgentKey> {
	agent.key_pool.iter().find(|key| key.key_ref == key_ref)
}

pub(in crate::api) async fn mark_empty(
	db: &impl ConnectionTrait,
	key: &AgentKey,
	now: DateTime<Utc>
) -> Result<DateTime<FixedOffset>, DbErr> {
	let until = match key
		.grant_day
		.and_then(|day| grants_around(now.date_naive(), day))
	{
		Some((_, next)) => midnight(next),
		None => (now + TimeDelta::hours(OVERFLOW_EMPTY_HOURS)).fixed_offset()
	};
	SupportAgentKeys::insert(support_agent_keys::ActiveModel {
		organization: Set(key.organization.clone()),
		empty_until: Set(Some(until)),
		updated_at: Set(now.fixed_offset())
	})
	.on_conflict(
		OnConflict::column(support_agent_keys::Column::Organization)
			.update_columns([
				support_agent_keys::Column::EmptyUntil,
				support_agent_keys::Column::UpdatedAt
			])
			.to_owned()
	)
	.exec_without_returning(db)
	.await?;
	Ok(until)
}

pub(in crate::api) async fn turns_last_hour(
	db: &impl ConnectionTrait,
	now: DateTime<Utc>
) -> Result<u64, DbErr> {
	SupportAgentTurns::find()
		.filter(
			support_agent_turns::Column::StartedAt
				.gt((now - TimeDelta::hours(1)).fixed_offset())
		)
		.count(db)
		.await
}

const COUNT_HANDOFF: &str = "UPDATE support_alerts SET data = jsonb_set(data, \
                             '{handed_off}', \
                             to_jsonb(COALESCE((data->>'handed_off')::bigint, 0) + 1)) \
                             WHERE kind = $1 AND resolved_at IS NULL";

pub(in crate::api) async fn count_paused(
	db: &impl ConnectionTrait,
	reason: &str
) -> Result<(), DbErr> {
	if reason != "hourly_cap" {
		return Ok(());
	}
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		COUNT_HANDOFF,
		[alerts::AGENT_CAP_PAUSED.into()]
	))
	.await?;
	Ok(())
}

pub(super) fn paces(category: Option<&str>) -> bool {
	step() >= 2 && category.is_some_and(|name| PACED_CATEGORIES.contains(&name))
}

pub(in crate::api) async fn new_ticket_pause(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	category: Option<&str>
) -> Result<Option<&'static str>, DbErr> {
	if exhausted() {
		return Ok(Some("pool_exhausted"));
	}
	if step() >= 3 || paces(category) {
		return Ok(Some("pacing"));
	}
	if turns_last_hour(db, Utc::now()).await? >= u64::from(agent.caps.turns_per_hour) {
		return Ok(Some("hourly_cap"));
	}
	Ok(None)
}

pub(super) async fn open_alert(
	db: &impl ConnectionTrait,
	kind: &str,
	key: Option<(&str, &Value)>
) -> Result<Option<support_alerts::Model>, DbErr> {
	let mut select = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(kind))
		.filter(support_alerts::Column::ResolvedAt.is_null());
	if let Some((field, value)) = key {
		select = select.filter(Expr::cust_with_values(
			format!("support_alerts.data->>'{field}' = $1"),
			[value
				.as_str()
				.map_or_else(|| value.to_string(), str::to_owned)]
		));
	}
	select.one(db).await
}

pub(super) async fn raise_once(
	state: &ApiState,
	kind: &str,
	data: Value
) -> Result<(), DbErr> {
	if open_alert(&state.database, kind, None).await?.is_some() {
		return Ok(());
	}
	let alert = alerts::raise(&state.database, kind, data).await?;
	alerts::announce(&state.support_runtime, &alert);
	Ok(())
}

pub(in crate::api) async fn raise(
	state: &ApiState,
	kind: &str,
	data: Value
) -> Result<(), DbErr> {
	let alert = alerts::raise(&state.database, kind, data).await?;
	alerts::announce(&state.support_runtime, &alert);
	Ok(())
}

pub(super) async fn settle(state: &ApiState, kind: &str) -> Result<(), DbErr> {
	while let Some(alert) = open_alert(&state.database, kind, None).await? {
		let resolved = alerts::resolve(&state.database, alert).await?;
		alerts::announce(&state.support_runtime, &resolved);
	}
	Ok(())
}

pub(in crate::api) async fn refresh(state: &ApiState) -> SupportResult<()> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let db = &state.database;
	let now = Utc::now();
	let day = day(db, agent, now).await?;
	let next = day.as_ref().map_or(0, |day| day.step);
	let previous = STEP.swap(next, Ordering::Relaxed);
	let ready = READY.swap(true, Ordering::Relaxed);
	if ready && previous != next {
		raise(
			state,
			alerts::AGENT_PACING_STEP,
			json!({
				"from": previous,
				"to": next,
				"budget_usd": day.as_ref().map(|day| day.budget),
				"spent_usd": day.as_ref().map(|day| day.spent),
			})
		)
		.await?;
	}
	let exhausted = matches!(pick(db, agent, None, now).await?, Pick::Exhausted);
	let was = EXHAUSTED.swap(exhausted, Ordering::Relaxed);
	if exhausted {
		raise_once(state, alerts::AGENT_POOL_EXHAUSTED, json!({ "since": now })).await?;
	} else if was || !ready {
		settle(state, alerts::AGENT_POOL_EXHAUSTED).await?;
	}
	let hourly = turns_last_hour(db, now).await?;
	if agent.enabled && hourly >= u64::from(agent.caps.turns_per_hour) {
		raise_once(
			state,
			alerts::AGENT_CAP_PAUSED,
			json!({
				"turns_last_hour": hourly,
				"cap": agent.caps.turns_per_hour,
				"handed_off": 0,
			})
		)
		.await?;
	} else {
		settle(state, alerts::AGENT_CAP_PAUSED).await?;
	}
	reconfirm_overflow(state, now).await?;
	Ok(())
}

async fn reconfirm_overflow(state: &ApiState, now: DateTime<Utc>) -> Result<(), DbErr> {
	let db = &state.database;
	let soon = (now + TimeDelta::hours(RECONFIRM_AHEAD_HOURS)).fixed_offset();
	let due = SupportIncidents::find()
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Active))
		.filter(support_incidents::Column::OverflowUntil.is_not_null())
		.filter(support_incidents::Column::OverflowUntil.lte(soon))
		.filter(
			support_incidents::Column::OverflowUntil
				.gt((now - TimeDelta::hours(OVERFLOW_HOURS)).fixed_offset())
		)
		.all(db)
		.await?;
	let mut wanted = HashSet::new();
	for incident in due {
		let id = json!(incident.id.to_string());
		wanted.insert(incident.id.to_string());
		if open_alert(db, alerts::OVERFLOW_RECONFIRM, Some(("incident_id", &id)))
			.await?
			.is_none()
		{
			raise(
				state,
				alerts::OVERFLOW_RECONFIRM,
				json!({
					"incident_id": incident.id,
					"title": incident.title,
					"overflow_until": incident.overflow_until,
				})
			)
			.await?;
		}
	}
	let open = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(alerts::OVERFLOW_RECONFIRM))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.all(db)
		.await?;
	for alert in open {
		let incident = alert
			.data
			.get("incident_id")
			.and_then(Value::as_str)
			.map(str::to_owned)
			.unwrap_or_default();
		if !wanted.contains(&incident) {
			let resolved = alerts::resolve(db, alert).await?;
			alerts::announce(&state.support_runtime, &resolved);
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use chrono::NaiveDate;

	use super::{grants_around, models_for, step_for};
	use crate::api::support::settings::AgentPacing;

	fn date(year: i32, month: u32, day: u32) -> NaiveDate {
		NaiveDate::from_ymd_opt(year, month, day).unwrap_or_default()
	}

	#[test]
	fn grant_dates_wrap_months_and_clamp_short_ones() {
		assert_eq!(
			grants_around(date(2026, 12, 9), 3),
			Some((date(2026, 12, 3), date(2027, 1, 3)))
		);
		assert_eq!(
			grants_around(date(2026, 12, 2), 3),
			Some((date(2026, 11, 3), date(2026, 12, 3)))
		);
		assert_eq!(
			grants_around(date(2027, 2, 15), 31),
			Some((date(2027, 1, 31), date(2027, 2, 28)))
		);
		assert_eq!(
			grants_around(date(2026, 12, 3), 3),
			Some((date(2026, 12, 3), date(2027, 1, 3)))
		);
	}

	#[test]
	fn pacing_steps_follow_the_percentages() {
		let pacing = AgentPacing::default();
		assert_eq!(step_for(0.0, 0.0, &pacing), 0);
		assert_eq!(step_for(5.0, 0.0, &pacing), 3);
		assert_eq!(step_for(9.9, 10.0, &pacing), 0);
		assert_eq!(step_for(10.0, 10.0, &pacing), 1);
		assert_eq!(step_for(12.0, 10.0, &pacing), 2);
		assert_eq!(step_for(15.0, 10.0, &pacing), 3);
		assert!(!models_for(1).contains(&"opus"));
		assert!(models_for(0).contains(&"opus"));
	}
}
