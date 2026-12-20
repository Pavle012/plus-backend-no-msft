use std::{collections::BTreeMap, sync::LazyLock, time::Duration};

use aide::transform::TransformOperation;
use axum::{
	Json,
	body::Body,
	extract::{Path, Query, State},
	http::header,
	response::{IntoResponse as _, Response},
};
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use entities::{perf_daily, perf_profile, perf_regression, prelude::*};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, DatabaseConnection, DbBackend, DbErr, EntityTrait,
	FromQueryResult, QueryFilter as _, QueryOrder as _, QuerySelect as _, Statement,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
	AnalyticsError, AnalyticsPeriod, PrivateAnalyticsAuth, resolve_series_bounds,
};
use crate::api::{
	ApiState,
	state::{ALL_VERSIONS, RETENTION_DAYS, UNCAPPED},
};

static PERF: LazyLock<Cache<(), PerfResponse>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(1)
		.time_to_live(Duration::from_secs(60 * 60))
		.build()
});

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct PerfResponse {
	releases: Vec<ReleasePerf>,
	regressions: Vec<Regression>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ReleasePerf {
	minecraft_version: String,
	loader: String,
	client_version: String,
	players: i64,
	reports: i64,
	median_fps: f64,
	low1_fps: f64,
	low01_fps: f64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Regression {
	minecraft_version: String,
	loader: String,
	mod_id: String,
	from_version: String,
	to_version: String,
	metric: String,
	pairs: i32,
	ratio: f64,
	solo_pairs: i32,
	solo_ratio: Option<f64>,
	detected_at: DateTime<FixedOffset>,
	updated_at: DateTime<FixedOffset>,
	kind: String,
	bundle: Vec<String>,
	adjusted_ratio: Option<f64>,
}

pub(super) fn perf_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsPerf")
		.summary("Get in-game performance by release")
		.description(
			"FPS per PolyPlus release over the last 14 days, and the mod changes after \
			 which the same players on the same hardware, settings and server lost FPS \
			 compared with players whose pack did not change. Reports capped by vsync or \
			 a framerate limit are left out of `median_fps`; the lows include them.\n\n\
			 A regression row covers `mod_id` plus any `bundle` mods that always changed \
			 with it. `ratio` is the raw median after/before ratio, `adjusted_ratio` the \
			 same after dividing out the unchanged players. Rows with `kind` `update`, at \
			 least 20 `pairs` and 10 `solo_pairs` are posted to Discord.\n\nRegressions are \
			 checked every six hours, and results are cached for an hour.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn perf_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
) -> Result<Json<PerfResponse>, AnalyticsError> {
	Ok(Json(PERF.try_get_with((), load_perf(&state.database)).await?))
}

async fn load_perf(database: &DatabaseConnection) -> Result<PerfResponse, DbErr> {
	let releases = ReleasePerf::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		format!(
			"SELECT minecraft_version, loader, client_version, \
			        count(DISTINCT player_id) AS players, count(*) AS reports, \
			        percentile_cont(0.5) WITHIN GROUP (ORDER BY median_fps) \
			            FILTER (WHERE {UNCAPPED}) AS median_fps, \
			        percentile_cont(0.5) WITHIN GROUP (ORDER BY low1_fps) AS low1_fps, \
			        percentile_cont(0.5) WITHIN GROUP (ORDER BY low01_fps) AS low01_fps \
			 FROM perf_report WHERE reported_at > now() - make_interval(days => $1) \
			 GROUP BY 1, 2, 3 HAVING bool_or({UNCAPPED}) \
			 ORDER BY max(reported_at) DESC"
		),
		[RETENTION_DAYS.into()],
	))
	.all(database)
	.await?;

	let regressions = PerfRegression::find()
		.order_by_desc(perf_regression::Column::UpdatedAt)
		.all(database)
		.await?
		.into_iter()
		.map(|r| Regression {
			minecraft_version: r.minecraft_version,
			loader: r.loader,
			mod_id: r.mod_id,
			from_version: r.from_version,
			to_version: r.to_version,
			metric: r.metric,
			pairs: r.pairs,
			ratio: r.ratio,
			solo_pairs: r.solo_pairs,
			solo_ratio: r.solo_ratio,
			detected_at: r.detected_at,
			updated_at: r.updated_at,
			kind: r.kind,
			bundle: r.bundle,
			adjusted_ratio: r.adjusted_ratio,
		})
		.collect();

	Ok(PerfResponse { releases, regressions })
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PerfDailyResponse {
	start: NaiveDate,
	end: NaiveDate,
	all_versions: &'static str,
	releases: Vec<ReleaseDay>,
	days: Vec<PerfDay>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PerfDay {
	day: NaiveDate,
	minecraft_version: String,
	players: i32,
	median_fps: f64,
	low1_fps: f64,
	low01_fps: f64,
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ReleaseDay {
	client_version: String,
	day: NaiveDate,
}

pub(super) fn perf_daily_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsPerfDaily")
		.summary("Get the daily FPS series")
		.description(
			"One point per UTC day and Minecraft version, plus one covering every \
			 version, from a six-hourly rollup that is kept after raw reports expire. \
			 Reports capped by vsync or a framerate limit are left out of `median_fps`; \
			 the lows include them. `players` counts capped players too. `start` and \
			 `end` work as on `/analytics/daily`.\n\nThe series follows whoever played \
			 that day, so a shift in the player base moves it too; `/analytics/perf` \
			 compares the same players instead.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn perf_daily_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Query(period): Query<AnalyticsPeriod>,
) -> Result<Json<PerfDailyResponse>, AnalyticsError> {
	let (start, end) = resolve_series_bounds(period.validate()?, Utc::now().date_naive())?;

	let days = PerfDaily::find()
		.filter(perf_daily::Column::Day.between(start, end))
		.order_by_asc(perf_daily::Column::Day)
		.order_by_asc(perf_daily::Column::MinecraftVersion)
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| PerfDay {
			day: row.day,
			minecraft_version: row.minecraft_version,
			players: row.players,
			median_fps: row.median_fps,
			low1_fps: row.low1_fps,
			low01_fps: row.low01_fps,
		})
		.collect();

	let releases = ReleaseDay::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT client_version, (first_seen AT TIME ZONE 'UTC')::date AS day FROM perf_release \
		 WHERE (first_seen AT TIME ZONE 'UTC')::date BETWEEN $1 AND $2 \
		 ORDER BY day",
		[start.into(), end.into()],
	))
	.all(&state.database)
	.await?;

	Ok(Json(PerfDailyResponse {
		start,
		end,
		all_versions: ALL_VERSIONS,
		releases,
		days,
	}))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AfkResponse {
	reports: i64,
	totals: BTreeMap<String, i64>,
}

#[derive(Debug, FromQueryResult)]
struct AfkTotal {
	key: String,
	total: i64,
}

pub(super) fn afk_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsPerfAfk")
		.summary("Get AFK profiler diagnostics")
		.description(
			"Sum of each `afk` counter across reports from the last 14 UTC days, from a \
			 six-hourly rollup, and `reports`, how many of those reports carried an `afk` object. \
			 The `interrupted_*` totals show which condition resets idle streaks most; \
			 `max_idle_seconds` is summed like the rest, so divide by `reports` for a mean.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn afk_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
) -> Result<Json<AfkResponse>, AnalyticsError> {
	let rows = AfkTotal::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT key, sum(total)::bigint AS total FROM perf_afk_daily \
		 WHERE day > (now() AT TIME ZONE 'UTC')::date - $1 GROUP BY key",
		[RETENTION_DAYS.into()],
	))
	.all(&state.database)
	.await?;
	let mut response = AfkResponse { reports: 0, totals: BTreeMap::new() };
	for row in rows {
		if row.key.is_empty() {
			response.reports = row.total;
		} else {
			response.totals.insert(row.key, row.total);
		}
	}
	Ok(Json(response))
}

const DEFAULT_PROFILES: u64 = 50;
const MAX_PROFILES: u64 = 200;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ProfilesQuery {
	limit: Option<u64>,
	minecraft_version: Option<String>,
	pack_hash: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Profile {
	id: Uuid,
	created_at: DateTime<FixedOffset>,
	client_version: String,
	minecraft_version: String,
	loader: String,
	pack_hash: String,
	seconds: i32,
	size_bytes: i64,
}

pub(super) fn profiles_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsPerfProfiles")
		.summary("List uploaded spark profiles")
		.description(
			"Spark profiles uploaded by idle players over the last 30 days, newest first. \
			 `limit` defaults to 50 and is capped at 200.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn profiles_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Query(query): Query<ProfilesQuery>,
) -> Result<Json<Vec<Profile>>, AnalyticsError> {
	let mut select = PerfProfile::find();
	if let Some(version) = query.minecraft_version {
		select = select.filter(perf_profile::Column::MinecraftVersion.eq(version));
	}
	if let Some(hash) = query.pack_hash {
		select = select.filter(perf_profile::Column::PackHash.eq(hash));
	}
	let profiles = select
		.order_by_desc(perf_profile::Column::CreatedAt)
		.limit(query.limit.unwrap_or(DEFAULT_PROFILES).min(MAX_PROFILES))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|p| Profile {
			id: p.id,
			created_at: p.created_at,
			client_version: p.client_version,
			minecraft_version: p.minecraft_version,
			loader: p.loader,
			pack_hash: p.pack_hash,
			seconds: p.seconds,
			size_bytes: p.size_bytes,
		})
		.collect();
	Ok(Json(profiles))
}

pub(super) fn profile_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsPerfProfile")
		.summary("Download a spark profile")
		.description(
			"The raw `.sparkprofile`, which opens in spark's viewer or `/spark viewer`.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn profile_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Path(id): Path<Uuid>,
) -> Result<Response, AnalyticsError> {
	let profile = PerfProfile::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(AnalyticsError::NotFound)?;
	let storage = state.oneclient_sync.as_ref().ok_or(AnalyticsError::NotFound)?;
	let object = storage.bucket().get_object_stream(&profile.s3_key).await?;
	Ok((
		[
			(header::CONTENT_TYPE, "application/octet-stream".to_owned()),
			(
				header::CONTENT_DISPOSITION,
				format!("attachment; filename=\"{id}.sparkprofile\""),
			),
		],
		Body::from_stream(object.bytes),
	)
		.into_response())
}
