use std::collections::{HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use chrono::{NaiveDate, Utc};
use entities::{
	cosmetic_ownership_event,
	daily_login,
	daily_playtime,
	event_claim,
	perf_report,
	play_session,
	player_client_daily,
	prelude::*,
	sea_orm_active_enums::{OwnershipEventKind, SessionEndReason, TransactionProvider},
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
	prelude::DateTimeWithTimeZone,
};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::{AdminPlayerError, ViewPlayers, find_player};
use crate::api::v1::analytics::{AnalyticsPeriod, resolve_series_bounds};
use crate::api::ApiState;

const RECENT_SESSIONS: u64 = 50;
const RECENT_PERF_REPORTS: u64 = 5;
const RECENT_OWNERSHIP_EVENTS: u64 = 100;

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerActivity")
		.summary("Show a player's activity")
		.description(
			"The player's daily playtime and logins between the inclusive `start` and \
			 `end` (`YYYY-MM-DD`, default the last 90 days, at most 1000), the client \
			 they ran each day in that period, their latest sessions, performance \
			 reports, event claims and cosmetic ownership changes. Requires `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("The period is reversed or too long")
		})
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PlayerActivity {
	start: NaiveDate,
	end: NaiveDate,
	/// One point per day in the period, oldest first.
	daily: Vec<DailyActivity>,
	/// Days in the period they reported a client, newest first.
	clients: Vec<ClientDay>,
	/// Newest first, at most 50.
	sessions: Vec<Session>,
	perf: PerfSummary,
	/// Newest first.
	event_claims: Vec<Claim>,
	/// Newest first, at most 100.
	ownership_events: Vec<OwnershipEvent>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct DailyActivity {
	day: NaiveDate,
	logged_in: bool,
	playtime_seconds: i64,
	sessions: i32,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ClientDay {
	day: NaiveDate,
	client_version: Option<String>,
	minecraft_version: Option<String>,
	loader: Option<String>,
	os: Option<String>,
	country: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Session {
	id: i64,
	started_at: DateTimeWithTimeZone,
	last_heartbeat_at: DateTimeWithTimeZone,
	ended_at: Option<DateTimeWithTimeZone>,
	end_reason: Option<SessionEndReason>,
	/// Up to the end, or the last heartbeat while open.
	duration_seconds: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PerfSummary {
	total_reports: u64,
	/// Newest first, at most 5.
	latest: Vec<PerfRun>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PerfRun {
	id: i64,
	reported_at: DateTimeWithTimeZone,
	client_version: String,
	minecraft_version: String,
	loader: String,
	os: String,
	cpu: Option<String>,
	gpu: Option<String>,
	shaders: Option<bool>,
	mod_count: i32,
	avg_fps: f64,
	median_fps: f64,
	low1_fps: f64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Claim {
	event_id: i32,
	event_name: Option<String>,
	slot: String,
	granted: Value,
	claimed_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct OwnershipEvent {
	id: i64,
	cosmetic_id: i32,
	kind: OwnershipEventKind,
	provider: TransactionProvider,
	transaction_id: Option<i32>,
	transaction_line_id: Option<i64>,
	occurred_at: DateTimeWithTimeZone,
	expires_at: Option<DateTimeWithTimeZone>,
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Path(uuid): Path<Uuid>,
	Query(period): Query<AnalyticsPeriod>,
) -> Result<Json<PlayerActivity>, AdminPlayerError> {
	let (start, end) = resolve_series_bounds(period, Utc::now().date_naive())?;
	let db = &state.database;
	let id = find_player(db, uuid).await?.id;

	let playtime = DailyPlaytime::find()
		.filter(daily_playtime::Column::PlayerId.eq(id))
		.filter(daily_playtime::Column::Day.between(start, end))
		.all(db)
		.await?;
	let logins: HashSet<NaiveDate> = DailyLogin::find()
		.filter(daily_login::Column::PlayerId.eq(id))
		.filter(daily_login::Column::Day.between(start, end))
		.all(db)
		.await?
		.into_iter()
		.map(|row| row.day)
		.collect();

	let clients = PlayerClientDaily::find()
		.filter(player_client_daily::Column::PlayerId.eq(id))
		.filter(player_client_daily::Column::Day.between(start, end))
		.order_by_desc(player_client_daily::Column::Day)
		.all(db)
		.await?
		.into_iter()
		.map(|row| ClientDay {
			day: row.day,
			client_version: row.client_version,
			minecraft_version: row.minecraft_version,
			loader: row.loader,
			os: row.os,
			country: row.country,
		})
		.collect();

	let sessions = PlaySession::find()
		.filter(play_session::Column::PlayerId.eq(id))
		.order_by_desc(play_session::Column::StartedAt)
		.limit(RECENT_SESSIONS)
		.all(db)
		.await?
		.into_iter()
		.map(|row| Session {
			duration_seconds: (row.ended_at.unwrap_or(row.last_heartbeat_at) - row.started_at)
				.num_seconds()
				.max(0),
			id: row.id,
			started_at: row.started_at,
			last_heartbeat_at: row.last_heartbeat_at,
			ended_at: row.ended_at,
			end_reason: row.end_reason,
		})
		.collect();

	let perf_reports = PerfReport::find().filter(perf_report::Column::PlayerId.eq(id));
	let perf = PerfSummary {
		total_reports: perf_reports.clone().count(db).await?,
		latest: perf_reports
			.order_by_desc(perf_report::Column::ReportedAt)
			.limit(RECENT_PERF_REPORTS)
			.all(db)
			.await?
			.into_iter()
			.map(|row| PerfRun {
				id: row.id,
				reported_at: row.reported_at,
				client_version: row.client_version,
				minecraft_version: row.minecraft_version,
				loader: row.loader,
				os: row.os,
				cpu: row.cpu,
				gpu: row.gpu,
				shaders: row.shaders,
				mod_count: row.mod_count,
				avg_fps: row.avg_fps,
				median_fps: row.median_fps,
				low1_fps: row.low1_fps,
			})
			.collect(),
	};

	let event_claims = EventClaim::find()
		.filter(event_claim::Column::UserId.eq(id))
		.find_also_related(Event)
		.order_by_desc(event_claim::Column::ClaimedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|(row, event)| Claim {
			event_id: row.event_id,
			event_name: event.map(|event| event.name),
			slot: row.slot,
			granted: row.granted,
			claimed_at: row.claimed_at,
		})
		.collect();

	let ownership_events = CosmeticOwnershipEvent::find()
		.filter(cosmetic_ownership_event::Column::PlayerId.eq(id))
		.order_by_desc(cosmetic_ownership_event::Column::OccurredAt)
		.order_by_desc(cosmetic_ownership_event::Column::Id)
		.limit(RECENT_OWNERSHIP_EVENTS)
		.all(db)
		.await?
		.into_iter()
		.map(|row| OwnershipEvent {
			id: row.id,
			cosmetic_id: row.cosmetic_id,
			kind: row.kind,
			provider: row.provider,
			transaction_id: row.transaction_id,
			transaction_line_id: row.transaction_line_id,
			occurred_at: row.occurred_at,
			expires_at: row.expires_at,
		})
		.collect();

	Ok(Json(PlayerActivity {
		start,
		end,
		daily: daily_series(start, end, playtime, &logins),
		clients,
		sessions,
		perf,
		event_claims,
		ownership_events,
	}))
}

/// Every day from `start` to `end`, zero where nothing was recorded.
fn daily_series(
	start: NaiveDate,
	end: NaiveDate,
	playtime: Vec<daily_playtime::Model>,
	logins: &HashSet<NaiveDate>,
) -> Vec<DailyActivity> {
	let playtime: HashMap<NaiveDate, daily_playtime::Model> =
		playtime.into_iter().map(|row| (row.day, row)).collect();
	start
		.iter_days()
		.take_while(|day| *day <= end)
		.map(|day| {
			let row = playtime.get(&day);
			DailyActivity {
				day,
				logged_in: logins.contains(&day),
				playtime_seconds: row.map_or(0, |row| row.total_seconds),
				sessions: row.map_or(0, |row| row.session_count),
			}
		})
		.collect()
}
