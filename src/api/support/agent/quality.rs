use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, FixedOffset, NaiveTime, TimeDelta, Utc};
use sea_orm::{ConnectionTrait, DbBackend, DbErr, FromQueryResult, Statement};
use serde_json::{Map, Value, json};
use tokio::time::sleep;

use crate::api::{
	ApiState,
	support::{
		SupportResult,
		agent::pacing,
		alerts,
		history,
		reviews,
		settings::AgentMode
	}
};

pub(in crate::api) const QUALITY_HOURS: i64 = 24;
const BASELINE_DAYS: i64 = 30;
const REOPEN_DAYS: i64 = 7;
const THUMBS_DOWN_LIMIT: f64 = 0.10;
const FLAG_LIMIT: f64 = 0.02;
const RUN_AT: NaiveTime = match NaiveTime::from_hms_opt(0, 5, 0) {
	Some(time) => time,
	None => NaiveTime::MIN
};

#[derive(Debug, Clone, Default, FromQueryResult)]
pub(in crate::api) struct Quality {
	pub(in crate::api) category: String,
	pub(in crate::api) resolved: i64,
	pub(in crate::api) thumbs_down: i64,
	pub(in crate::api) reopens: i64,
	pub(in crate::api) replies: i64,
	pub(in crate::api) flags: i64,
	pub(in crate::api) harmful: i64,
	pub(in crate::api) reopen_base: i64
}

pub(in crate::api) fn share(part: i64, whole: i64) -> f64 {
	if whole > 0 {
		part as f64 / whole as f64
	} else {
		0.0
	}
}

impl Quality {
	pub(in crate::api) fn active(&self) -> bool {
		self.resolved > 0 || self.replies > 0 || self.harmful > 0
	}

	pub(in crate::api) fn thumbs_down_rate(&self) -> f64 {
		share(self.thumbs_down, self.resolved)
	}

	pub(in crate::api) fn flag_rate(&self) -> f64 { share(self.flags, self.replies) }

	pub(in crate::api) fn reopen_rate(&self) -> f64 {
		share(self.reopens, self.reopen_base)
	}
}

const QUALITY: &str = "WITH resolved AS (
		SELECT DISTINCT ON (t.id) t.id, t.category, t.rating, e.created_at AS resolved_at
		FROM support_tickets t JOIN support_events e ON e.ticket_id = t.id
		WHERE e.kind = 'status' AND e.data->>'to' = 'resolved' AND e.data->>'reason' = 'agent'
		AND e.created_at >= $1 AND t.category IS NOT NULL
		ORDER BY t.id, e.created_at DESC
	), replies AS (
		SELECT t.category, m.id
		FROM support_messages m JOIN support_tickets t ON t.id = m.ticket_id
		WHERE m.author_kind = 'agent' AND NOT m.internal AND m.deleted_at IS NULL
		AND m.created_at >= $1 AND t.category IS NOT NULL
	), harmful AS (
		SELECT t.category, count(*) AS harmful
		FROM support_reviews v JOIN support_tickets t ON t.id = v.ticket_id
		WHERE t.category IS NOT NULL AND COALESCE(v.reviewed_at, v.created_at) >= $1
		AND (v.verdict = 'harmful' OR (v.flag_kind = 'unsafe' AND v.verdict IS NULL))
		GROUP BY t.category
	), reopen_cohort AS (
		SELECT t.category,
			EXISTS (SELECT 1 FROM support_events o WHERE o.ticket_id = t.id
				AND o.kind = 'status' AND o.data->>'from' = 'resolved'
				AND o.data->>'to' = 'open' AND o.created_at > e.created_at
				AND o.created_at <= e.created_at + interval '7 days') AS reopened
		FROM support_tickets t JOIN support_events e ON e.ticket_id = t.id
		WHERE e.kind = 'status' AND e.data->>'to' = 'resolved' AND e.data->>'reason' = 'agent'
		AND e.created_at >= $2 AND t.category IS NOT NULL
	), reopened AS (
		SELECT category, count(*) AS reopen_base,
			count(*) FILTER (WHERE reopened) AS reopens
		FROM reopen_cohort
		GROUP BY category
	), counted AS (
		SELECT category,
			count(*) FILTER (WHERE resolved_row) AS resolved,
			count(*) FILTER (WHERE resolved_row AND down) AS thumbs_down,
			count(*) FILTER (WHERE NOT resolved_row) AS replies,
			count(*) FILTER (WHERE NOT resolved_row AND flagged) AS flags
		FROM (
			SELECT r.category, true AS resolved_row, COALESCE(r.rating < 0, false) AS down,
				false AS flagged
			FROM resolved r
			UNION ALL
			SELECT p.category, false, false,
				EXISTS (SELECT 1 FROM support_reviews v WHERE v.message_id = p.id
					AND v.source = 'flag')
			FROM replies p
		) x
		GROUP BY category
	), categories AS (
		SELECT category FROM counted
		UNION SELECT category FROM harmful
		UNION SELECT category FROM reopened
	)
	SELECT k.category,
		COALESCE(c.resolved, 0) AS resolved, COALESCE(c.thumbs_down, 0) AS thumbs_down,
		COALESCE(o.reopens, 0) AS reopens, COALESCE(c.replies, 0) AS replies,
		COALESCE(c.flags, 0) AS flags, COALESCE(h.harmful, 0) AS harmful,
		COALESCE(o.reopen_base, 0) AS reopen_base
	FROM categories k
	LEFT JOIN counted c ON c.category = k.category
	LEFT JOIN harmful h ON h.category = k.category
	LEFT JOIN reopened o ON o.category = k.category";

#[derive(Debug, FromQueryResult)]
struct Handled {
	category: String,
	tickets: i64
}

const HANDLED: &str = "SELECT t.category, count(*) AS tickets FROM support_tickets t
	WHERE t.category IS NOT NULL AND (
		EXISTS (SELECT 1 FROM support_messages m WHERE m.ticket_id = t.id
			AND m.author_kind = 'agent' AND NOT m.internal AND m.deleted_at IS NULL
			AND m.created_at >= $1)
		OR EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = t.id
			AND e.kind = 'status' AND e.data->>'to' = 'resolved'
			AND e.data->>'reason' = 'agent' AND e.created_at >= $1)
	)
	GROUP BY t.category";

async fn handled(
	db: &impl ConnectionTrait,
	since: DateTime<FixedOffset>
) -> Result<HashMap<String, i64>, DbErr> {
	Ok(Handled::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		HANDLED,
		[since.into()]
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.category, row.tickets))
	.collect())
}

#[derive(Debug, FromQueryResult)]
struct Baseline {
	category: String,
	resolved: i64,
	reopens: i64
}

const BASELINE: &str = "WITH resolved AS (
		SELECT DISTINCT ON (t.id) t.id, t.category, e.created_at AS resolved_at
		FROM support_tickets t JOIN support_events e ON e.ticket_id = t.id
		WHERE e.kind = 'status' AND e.data->>'to' = 'resolved'
		AND e.data->>'reason' IS DISTINCT FROM 'agent'
		AND e.created_at >= $1 AND t.category IS NOT NULL
		ORDER BY t.id, e.created_at DESC
	)
	SELECT category, count(*) AS resolved,
		count(*) FILTER (WHERE EXISTS (SELECT 1 FROM support_events o WHERE o.ticket_id = r.id
			AND o.kind = 'status' AND o.data->>'from' = 'resolved' AND o.data->>'to' = 'open'
			AND o.created_at > r.resolved_at
			AND o.created_at <= r.resolved_at + interval '7 days')) AS reopens
	FROM resolved r GROUP BY category";

pub(in crate::api) async fn by_category(
	db: &impl ConnectionTrait,
	since: DateTime<FixedOffset>
) -> Result<HashMap<String, Quality>, DbErr> {
	by_category_from(db, since, since - TimeDelta::days(REOPEN_DAYS)).await
}

async fn by_category_from(
	db: &impl ConnectionTrait,
	since: DateTime<FixedOffset>,
	reopen_since: DateTime<FixedOffset>
) -> Result<HashMap<String, Quality>, DbErr> {
	Ok(Quality::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		QUALITY,
		[since.into(), reopen_since.into()]
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.category.clone(), row))
	.collect())
}

async fn staff_baseline(
	db: &impl ConnectionTrait,
	now: DateTime<Utc>
) -> Result<HashMap<String, f64>, DbErr> {
	let since = (now - TimeDelta::days(BASELINE_DAYS)).fixed_offset();
	Ok(Baseline::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		BASELINE,
		[since.into()]
	))
	.all(db)
	.await?
	.into_iter()
	.filter(|row| row.resolved > 0)
	.map(|row| (row.category, share(row.reopens, row.resolved)))
	.collect())
}

pub(in crate::api) fn crossed(
	quality: &Quality,
	baseline: Option<f64>
) -> Option<&'static str> {
	if quality.harmful > 0 {
		return Some("harmful");
	}
	if quality.resolved > 0 && quality.thumbs_down_rate() >= THUMBS_DOWN_LIMIT {
		return Some("thumbs_down");
	}
	if quality.replies > 0 && quality.flag_rate() >= FLAG_LIMIT {
		return Some("flags");
	}
	match baseline {
		Some(baseline) if quality.reopen_base > 0 && quality.reopen_rate() > baseline =>
			Some("reopens"),
		_ => None
	}
}

async fn check(state: &ApiState) -> SupportResult<()> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	if !agent.enabled {
		return Ok(());
	}
	let db = &state.database;
	let now = Utc::now();
	let window = (now - TimeDelta::hours(QUALITY_HOURS)).fixed_offset();
	let reopen_window = window - TimeDelta::days(REOPEN_DAYS);
	let all = by_category(db, window).await?;
	let all_handled = handled(db, window).await?;
	let baseline = staff_baseline(db, now).await?;
	let mut dropped = Map::new();
	let mut details = Vec::new();
	for category in &settings.support.categories {
		if agent.effective_mode(Some(category.as_str()), &[]) != AgentMode::Send {
			continue;
		}
		let since = reviews::last_send_at(db, category).await?;
		let quality = match since.filter(|since| *since > reopen_window) {
			Some(since) => by_category_from(db, since.max(window), since)
				.await?
				.remove(category),
			None => all.get(category).cloned()
		};
		let sample = match since.filter(|since| *since > window) {
			Some(since) => handled(db, since).await?.remove(category),
			None => all_handled.get(category).copied()
		};
		let Some(quality) = quality.filter(Quality::active) else {
			continue;
		};
		if quality.harmful == 0
			&& sample.unwrap_or_default() < i64::from(agent.downgrade_min_sample)
		{
			continue;
		}
		let staff = baseline.get(category).copied();
		if let Some(reason) = crossed(&quality, staff) {
			dropped.insert(category.clone(), json!(AgentMode::Draft));
			details.push(json!({
				"category": category,
				"reason": reason,
				"thumbs_down": quality.thumbs_down_rate(),
				"flags": quality.flag_rate(),
				"reopens": quality.reopen_rate(),
				"staff_reopens": staff,
				"harmful": quality.harmful,
			}));
		}
	}
	if dropped.is_empty() {
		return Ok(());
	}
	let mut extra = Map::new();
	extra.insert("categories".to_owned(), Value::Array(details.clone()));
	history::system_change(
		state,
		json!({ "support_agent": { "category_modes": Value::Object(dropped) } }),
		"auto_downgrade",
		extra
	)
	.await?;
	tracing::warn!(
		?details,
		"the agent quality check moved categories to draft"
	);
	pacing::raise(
		state,
		alerts::AGENT_AUTO_DOWNGRADE,
		json!({ "categories": details })
	)
	.await?;
	Ok(())
}

fn until_next_run(now: DateTime<Utc>) -> Duration {
	let today = now.date_naive().and_time(RUN_AT).and_utc();
	let next = if today > now {
		today
	} else {
		today + TimeDelta::days(1)
	};
	(next - now).to_std().unwrap_or(Duration::from_secs(60))
}

pub(in crate::api) fn spawn_quality_check(state: ApiState) {
	tokio::spawn(async move {
		loop {
			sleep(until_next_run(Utc::now())).await;
			if let Err(error) = check(&state).await {
				tracing::warn!(%error, "the daily agent quality check failed");
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use chrono::{TimeZone, Utc};

	use super::{Quality, crossed, until_next_run};

	fn quality(
		resolved: i64,
		thumbs_down: i64,
		reopens: i64,
		replies: i64,
		flags: i64
	) -> Quality {
		Quality {
			category: "crash".to_owned(),
			resolved,
			thumbs_down,
			reopens,
			replies,
			flags,
			harmful: 0,
			reopen_base: resolved
		}
	}

	#[test]
	fn limits_match_the_rollout_rules() {
		assert_eq!(crossed(&quality(20, 1, 0, 100, 1), Some(0.1)), None);
		assert_eq!(
			crossed(&quality(10, 1, 0, 100, 1), Some(0.1)),
			Some("thumbs_down")
		);
		assert_eq!(
			crossed(&quality(20, 0, 0, 100, 2), Some(0.1)),
			Some("flags")
		);
		assert_eq!(
			crossed(&quality(20, 0, 3, 100, 0), Some(0.1)),
			Some("reopens")
		);
		assert_eq!(crossed(&quality(20, 0, 3, 100, 0), None), None);
		let harmful = Quality {
			harmful: 1,
			..quality(20, 0, 0, 100, 0)
		};
		assert_eq!(crossed(&harmful, None), Some("harmful"));
	}

	#[test]
	fn the_check_runs_just_after_midnight() {
		let now = Utc.with_ymd_and_hms(2026, 12, 9, 23, 0, 0).single();
		assert_eq!(now.map(|now| until_next_run(now).as_secs()), Some(65 * 60));
	}
}
