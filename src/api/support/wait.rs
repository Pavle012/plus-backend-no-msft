use std::{
	sync::{LazyLock, RwLock},
	time::Duration
};

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation
};
use axum::{Json, extract::State};
use chrono::{DateTime, TimeDelta, Timelike, Utc};
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, DbBackend, DbErr, FromQueryResult, Statement};
use serde::Serialize;
use tokio::time::MissedTickBehavior;

use crate::api::{
	ApiState,
	support::{
		SupportResult,
		staff::access::StatsGate
	}
};

pub(super) const MIN_SAMPLE: i64 = 20;
const WINDOW: TimeDelta = TimeDelta::days(14);
const REFRESH_EVERY: Duration = Duration::from_secs(5 * 60);
const RECOMPUTE_AFTER: TimeDelta = TimeDelta::hours(1);
const HOUR_SECS: f64 = 3600.0;

const WAITS_SQL: &str = "WITH starts AS (
		SELECT e.ticket_id, (e.data->>'up_since')::timestamptz AS up_at
		FROM support_events e
		WHERE e.created_at >= $1 AND e.data ? 'up_since'
		UNION ALL
		SELECT t.id, t.up_for_grabs_since
		FROM support_tickets t
		WHERE t.up_for_grabs_since >= $1
	),
	first_starts AS (
		SELECT ticket_id, min(up_at) AS up_at
		FROM starts
		WHERE up_at >= $1
		GROUP BY ticket_id
	),
	waits AS (
		SELECT s.up_at, (
			SELECT min(m.created_at) FROM support_messages m
			WHERE m.ticket_id = s.ticket_id AND m.author_kind = 'staff'
			AND NOT m.internal AND m.created_at >= s.up_at
		) AS replied_at
		FROM first_starts s
		WHERE (EXTRACT(HOUR FROM s.up_at AT TIME ZONE 'UTC')::int - $2 + 24) % 24 IN (0, 1, 23)
	)
	SELECT count(*) AS sample,
	percentile_cont(0.5) WITHIN GROUP (ORDER BY EXTRACT(EPOCH FROM replied_at - up_at)::float8)
		AS median_secs
	FROM waits WHERE replied_at IS NOT NULL";

static CURRENT: LazyLock<RwLock<Estimate>> =
	LazyLock::new(|| RwLock::new(Estimate::default()));

#[derive(Debug, Clone, Copy)]
struct Estimate {
	median_secs: Option<f64>,
	sample: i64,
	hour_utc: Option<u32>,
	computed_at: Option<DateTime<Utc>>,
	cover: [u8; 2]
}

impl Default for Estimate {
	fn default() -> Self {
		Self {
			median_secs: None,
			sample: 0,
			hour_utc: None,
			computed_at: None,
			cover: [14, 3]
		}
	}
}

impl Estimate {
	fn hours(&self) -> Option<i64> {
		if self.sample < MIN_SAMPLE {
			return None;
		}
		let secs = self.median_secs?.max(0.0);
		Some(((secs / HOUR_SECS).ceil() as i64).max(1))
	}
}

#[derive(Debug, FromQueryResult)]
struct Waits {
	sample: i64,
	median_secs: Option<f64>
}

fn in_cover(cover: [u8; 2], hour: u32) -> bool {
	let [start, end] = cover.map(u32::from);
	if start == end {
		return true;
	}
	if start < end {
		(start..end).contains(&hour)
	} else {
		hour >= start || hour < end
	}
}

struct Lines {
	hour: &'static str,
	hours: &'static str,
	day: &'static str,
	quiet: &'static str
}

const EN: Lines = Lines {
	hour: "People usually reply within an hour.",
	hours: "People usually reply within about {n} hours.",
	day: "People usually reply within about a day.",
	quiet: "Fewer people are on right now, so it may take longer."
};

const DE: Lines = Lines {
	hour: "Meist antwortet jemand innerhalb einer Stunde.",
	hours: "Meist antwortet jemand innerhalb von etwa {n} Stunden.",
	day: "Meist antwortet jemand innerhalb von etwa einem Tag.",
	quiet: "Gerade sind weniger Leute da, daher kann es länger dauern."
};

const ES: Lines = Lines {
	hour: "Normalmente alguien responde en menos de una hora.",
	hours: "Normalmente alguien responde en unas {n} horas.",
	day: "Normalmente alguien responde en más o menos un día.",
	quiet: "Ahora hay menos gente conectada, así que puede tardar más."
};

const FR: Lines = Lines {
	hour: "En général, quelqu'un répond en moins d'une heure.",
	hours: "En général, quelqu'un répond en environ {n} heures.",
	day: "En général, quelqu'un répond en environ un jour.",
	quiet: "Il y a moins de monde en ce moment, donc ça peut prendre plus de temps."
};

const PL: Lines = Lines {
	hour: "Zwykle ktoś odpowiada w ciągu godziny.",
	hours: "Zwykle ktoś odpowiada w ciągu około {n} godzin.",
	day: "Zwykle ktoś odpowiada w ciągu około doby.",
	quiet: "Teraz jest mniej osób, więc może to potrwać dłużej."
};

const PT: Lines = Lines {
	hour: "Normalmente alguém responde em até uma hora.",
	hours: "Normalmente alguém responde em cerca de {n} horas.",
	day: "Normalmente alguém responde em cerca de um dia.",
	quiet: "Há menos pessoas online agora, então pode demorar mais."
};

const TR: Lines = Lines {
	hour: "Genellikle bir saat içinde yanıt veriliyor.",
	hours: "Genellikle yaklaşık {n} saat içinde yanıt veriliyor.",
	day: "Genellikle yaklaşık bir gün içinde yanıt veriliyor.",
	quiet: "Şu anda daha az kişi var, bu yüzden biraz daha uzun sürebilir."
};

const RU: Lines = Lines {
	hour: "Обычно отвечают в течение часа.",
	hours: "Обычно отвечают примерно в течение {n} {hours}.",
	day: "Обычно отвечают примерно в течение суток.",
	quiet: "Сейчас на связи меньше людей, поэтому ответ может занять больше времени."
};

fn lines(language: Option<&str>) -> &'static Lines {
	match language {
		Some("de") => &DE,
		Some("es") => &ES,
		Some("fr") => &FR,
		Some("pl") => &PL,
		Some("pt") => &PT,
		Some("tr") => &TR,
		Some("ru") => &RU,
		_ => &EN
	}
}

fn russian_hours(hours: i64) -> &'static str {
	if hours % 10 == 1 && hours % 100 != 11 {
		"часа"
	} else {
		"часов"
	}
}

fn sentence_for(
	language: Option<&str>,
	estimate: &Estimate,
	now: DateTime<Utc>
) -> Option<String> {
	let hours = estimate.hours()?;
	let lines = lines(language);
	let mut text = match hours {
		..=1 => lines.hour.to_owned(),
		2..=24 => lines
			.hours
			.replace("{n}", &hours.to_string())
			.replace("{hours}", russian_hours(hours)),
		_ => lines.day.to_owned()
	};
	if !in_cover(estimate.cover, now.hour()) {
		text.push(' ');
		text.push_str(lines.quiet);
	}
	Some(text)
}

pub(in crate::api) fn sentence(language: Option<&str>) -> Option<String> {
	let estimate = *CURRENT.read().ok()?;
	sentence_for(language, &estimate, Utc::now())
}

pub(in crate::api) fn with_wait(text: &str, language: Option<&str>) -> String {
	match sentence(language) {
		Some(wait) => format!("{text}\n{wait}"),
		None => text.to_owned()
	}
}

async fn measure(db: &impl ConnectionTrait, now: DateTime<Utc>) -> Result<Waits, DbErr> {
	let since = (now - WINDOW).fixed_offset();
	let hour = i32::try_from(now.hour()).unwrap_or_default();
	Waits::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		WAITS_SQL,
		[since.into(), hour.into()]
	))
	.one(db)
	.await
	.map(|row| {
		row.unwrap_or(Waits {
			sample: 0,
			median_secs: None
		})
	})
}

async fn refresh(state: &ApiState) -> Result<(), DbErr> {
	let cover = state.settings.get().support.cover_hours_utc;
	let now = Utc::now();
	let stale = CURRENT.read().map_or(true, |estimate| {
		estimate.hour_utc != Some(now.hour())
			|| estimate
				.computed_at
				.is_none_or(|at| now - at >= RECOMPUTE_AFTER)
	});
	if !stale {
		if let Ok(mut estimate) = CURRENT.write() {
			estimate.cover = cover;
		}
		return Ok(());
	}
	let waits = measure(&state.database, now).await?;
	if let Ok(mut estimate) = CURRENT.write() {
		*estimate = Estimate {
			median_secs: waits.median_secs,
			sample: waits.sample,
			hour_utc: Some(now.hour()),
			computed_at: Some(now),
			cover
		};
	}
	Ok(())
}

pub(in crate::api) fn spawn_wait_estimator(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(REFRESH_EVERY);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			if let Err(error) = refresh(&state).await {
				tracing::warn!(%error, "couldn't measure the support wait");
			}
		}
	});
}

#[derive(Debug, Serialize, JsonSchema)]
struct WaitEstimate {
	hours: Option<i64>,
	median_minutes: Option<i64>,
	sample: i64,
	min_sample: i64,
	hour_utc: Option<u32>,
	cover_hours_utc: [u8; 2],
	in_cover: bool,
	line: Option<String>,
	computed_at: Option<DateTime<Utc>>
}

fn estimate_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportWaitEstimate")
		.summary("The expected wait players see after a handoff")
		.description(
			"The median time from a ticket going up for grabs to the first public \
			 staff reply, over the last 14 days, for tickets that went up for grabs \
			 within an hour of the current UTC hour (`hour_utc`). Each ticket counts \
			 once, from the first time it went up for grabs. Recomputed hourly. \
			 `hours` is that median in whole hours, rounded up, and stays null while \
			 `sample` is under `min_sample` (20); players then see no number. \
			 `in_cover` is false outside `cover_hours_utc` (start and end hour, UTC), \
			 when the line adds that fewer people are on. `line` is the English \
			 sentence players get now. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

async fn estimate(
	State(state): State<ApiState>,
	_staff: StatsGate
) -> SupportResult<Json<WaitEstimate>> {
	let mut current = CURRENT.read().map(|estimate| *estimate).unwrap_or_default();
	current.cover = state.settings.get().support.cover_hours_utc;
	let now = Utc::now();
	Ok(Json(WaitEstimate {
		hours: current.hours(),
		median_minutes: current
			.median_secs
			.map(|secs| (secs.max(0.0) / 60.0).round() as i64),
		sample: current.sample,
		min_sample: MIN_SAMPLE,
		hour_utc: current.hour_utc,
		cover_hours_utc: current.cover,
		in_cover: in_cover(current.cover, now.hour()),
		line: sentence_for(None, &current, now),
		computed_at: current.computed_at
	}))
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/admin/support/wait-estimate",
		get_with(estimate, estimate_doc)
	)
}
