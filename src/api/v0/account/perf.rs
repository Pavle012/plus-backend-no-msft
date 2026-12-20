use aide::{
	OperationIo,
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	body::Bytes,
	extract::{DefaultBodyLimit, Query, State},
	http::StatusCode,
	response::{IntoResponse, NoContent},
};
use std::{collections::BTreeMap, sync::LazyLock};

use chrono::{Duration, Utc};
use regex::Regex;
use entities::{perf_pack, perf_profile, perf_report, prelude::*};
use s3::error::S3Error;
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, ConnectionTrait as _, EntityTrait, PaginatorTrait as _, QueryFilter as _,
	Set, Statement, TransactionTrait as _, sea_query::OnConflict,
};
use serde::Deserialize;
use tokio::task::JoinError;
use tracing::warn;
use uuid::Uuid;

use crate::api::{
	ApiState,
	state::ALL_VERSIONS,
	v0::account::{AuthenticatedPlayer, ClientKind, mods::valid_version},
};
use crate::utils::hash::sha256_hex;

const MAX_TEXT_LEN: usize = 128;
const MAX_DIMENSION: i32 = 16384;
const MAX_GPUS: usize = 8;
const MAX_AFK_KEYS: usize = 16;
const MAX_AFK_KEY_LEN: usize = 32;
const MAX_AFK_VALUE: u64 = 1_000_000;
const MAX_SPIKES_BYTES: usize = 32 * 1024;
const MAX_MODS: usize = 1000;
const MAX_MOD_FIELD_LEN: usize = 128;
const MAX_FPS: f64 = 10_000.0;
const MIN_SECONDS: f64 = 30.0;
const MAX_SECONDS: f64 = 3600.0;
const MIN_REPORT_INTERVAL: Duration = Duration::minutes(4);
const MAX_PROFILE_BYTES: usize = 8 * 1024 * 1024;
const MIN_PROFILE_INTERVAL: Duration = Duration::hours(24);

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum PerfError {
	#[error("Unable to record performance report: {0}")]
	Database(#[from] sea_orm::error::DbErr),
	#[error("Invalid performance report: {0}")]
	Invalid(&'static str),
	#[error("Unable to store profile: {0}")]
	Storage(#[from] S3Error),
	#[error("Unable to store profile: {0}")]
	Upload(#[from] JoinError),
	#[error("A profile was already uploaded in the last 24 hours")]
	TooSoon,
	#[error("Profile storage is not configured")]
	Unavailable,
}

impl IntoResponse for PerfError {
	fn into_response(self) -> axum::response::Response {
		let status = match self {
			Self::Database(_) | Self::Storage(_) | Self::Upload(_) => StatusCode::INTERNAL_SERVER_ERROR,
			Self::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
			Self::TooSoon => StatusCode::TOO_MANY_REQUESTS,
			Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
		};
		crate::api::error_response(status, self)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RequestBody {
	client_version: String,
	minecraft_version: String,
	loader: String,
	os: String,
	os_version: Option<String>,
	java_version: Option<String>,
	cpu: Option<String>,
	cpu_cores: i32,
	ram_mb: Option<i64>,
	heap_mb: i64,
	gpu: Option<String>,
	render_distance: Option<i32>,
	max_fps: Option<i32>,
	vsync: Option<bool>,
	shaders: Option<bool>,
	mod_count: i32,
	pack_hash: String,
	mods: Option<BTreeMap<String, String>>,
	seconds: f64,
	frames: i32,
	avg_fps: f64,
	median_fps: f64,
	low1_fps: f64,
	low01_fps: f64,
	server: Option<String>,
	width: Option<i32>,
	height: Option<i32>,
	fullscreen: Option<bool>,
	gpu_driver: Option<String>,
	gpus: Option<Vec<String>>,
	gc_count: Option<i64>,
	gc_millis: Option<i64>,
	afk: Option<serde_json::Value>,
	spikes: Option<serde_json::Value>,
}

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("postPlayerPerf")
		.summary("Report in-game performance")
		.description(
			"Records a summary of the authorized player's recent frame times along with \
			 their hardware. Reports arriving within four minutes of the last one are \
			 dropped.",
		)
		.tag("account")
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ProfileQuery {
	pack_hash: String,
	client_version: String,
	minecraft_version: String,
	loader: String,
	seconds: i32,
}

fn profile_doc(op: TransformOperation) -> TransformOperation {
	op.id("postPlayerPerfProfile")
		.summary("Upload a spark profile")
		.description(
			"Stores a raw `.sparkprofile` (spark sampler protobuf, at most 8 MiB) taken while \
			 the authorized player was idle. Only one profile per player is kept per 24 \
			 hours; later uploads get 429.",
		)
		.tag("account")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/perf", post_with(self::endpoint, self::endpoint_doc))
		.merge(
			ApiRouter::new()
				.api_route("/perf/profile", post_with(self::profile_endpoint, self::profile_doc))
				.layer(DefaultBodyLimit::max(MAX_PROFILE_BYTES)),
		)
}

fn valid_pack_hash(hash: &str) -> bool {
	hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn text(value: String) -> Option<String> {
	let value = value.trim();
	(!value.is_empty() && value.len() <= MAX_TEXT_LEN && !value.chars().any(char::is_control))
		.then(|| value.to_owned())
}

fn gpu(value: String) -> Option<String> {
	static GL_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
		Regex::new(r"(/(PCIe|PCI|AGP))?/(SSE2|SSE|3DNOW!)$").expect("valid GL suffix pattern")
	});
	text(GL_SUFFIX.replace(value.trim(), "").into_owned())
}

fn valid_spikes(spikes: &serde_json::Value) -> bool {
	spikes.is_object()
		&& serde_json::to_vec(spikes).is_ok_and(|bytes| {
			// Postgres JSONB rejects NUL; serde_json always escapes it as \u0000.
			bytes.len() <= MAX_SPIKES_BYTES && !bytes.windows(6).any(|w| w == b"\\u0000")
		})
}

fn valid_afk(afk: &serde_json::Value) -> bool {
	let Some(afk) = afk.as_object() else {
		return false;
	};
	afk.len() <= MAX_AFK_KEYS
		&& afk.iter().all(|(key, value)| {
			(1..=MAX_AFK_KEY_LEN).contains(&key.len())
				&& key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
				&& value.as_u64().is_some_and(|n| n <= MAX_AFK_VALUE)
		})
}

fn pack_hash(mods: &BTreeMap<String, String>) -> String {
	let canonical = mods
		.iter()
		.map(|(id, version)| format!("{id}@{version}"))
		.collect::<Vec<_>>()
		.join("\n");
	sha256_hex(canonical.as_bytes())
}

fn valid_mods(mods: &BTreeMap<String, String>) -> bool {
	let field = |value: &str| {
		!value.is_empty()
			&& value.len() <= MAX_MOD_FIELD_LEN
			&& !value.chars().any(char::is_control)
	};
	mods.len() <= MAX_MODS && mods.iter().all(|(id, version)| field(id) && field(version))
}

fn fps(value: f64) -> bool {
	value.is_finite() && value > 0.0 && value <= MAX_FPS
}

fn validate(
	mut body: RequestBody,
	player_id: i32,
) -> Result<(perf_report::ActiveModel, Option<perf_pack::ActiveModel>), PerfError> {
	if !valid_pack_hash(&body.pack_hash) {
		return Err(PerfError::Invalid("pack_hash"));
	}
	let pack = match body.mods.take() {
		Some(mods) if !valid_mods(&mods) => return Err(PerfError::Invalid("mods")),
		Some(mods) if pack_hash(&mods) != body.pack_hash => {
			return Err(PerfError::Invalid("pack_hash does not match mods"));
		}
		Some(mods) => Some(perf_pack::ActiveModel {
			pack_hash: Set(body.pack_hash.clone()),
			mods: Set(serde_json::to_value(mods).unwrap_or_default()),
			..Default::default()
		}),
		None => None,
	};
	if !valid_version(&body.client_version)
		|| !valid_version(&body.minecraft_version)
		|| body.minecraft_version == ALL_VERSIONS
	{
		return Err(PerfError::Invalid("version"));
	}
	if !(body.seconds.is_finite() && (MIN_SECONDS..=MAX_SECONDS).contains(&body.seconds)) {
		return Err(PerfError::Invalid("seconds"));
	}
	if body.frames <= 0 || f64::from(body.frames) > body.seconds * MAX_FPS {
		return Err(PerfError::Invalid("frames"));
	}
	if ![body.avg_fps, body.median_fps, body.low1_fps, body.low01_fps]
		.into_iter()
		.all(fps)
	{
		return Err(PerfError::Invalid("fps"));
	}
	if !(1..=1024).contains(&body.cpu_cores) || body.heap_mb <= 0 || body.mod_count < 0 {
		return Err(PerfError::Invalid("hardware"));
	}

	Ok((perf_report::ActiveModel {
		player_id: Set(player_id),
		client_version: Set(body.client_version),
		minecraft_version: Set(body.minecraft_version),
		loader: Set(text(body.loader).ok_or(PerfError::Invalid("loader"))?),
		os: Set(text(body.os).ok_or(PerfError::Invalid("os"))?),
		os_version: Set(body.os_version.and_then(text)),
		java_version: Set(body.java_version.and_then(text)),
		cpu: Set(body.cpu.and_then(text)),
		cpu_cores: Set(body.cpu_cores),
		ram_mb: Set(body.ram_mb.filter(|mb| *mb > 0)),
		heap_mb: Set(body.heap_mb),
		gpu: Set(body.gpu.and_then(gpu)),
		render_distance: Set(body.render_distance.filter(|d| (0..=256).contains(d))),
		max_fps: Set(body.max_fps.filter(|f| *f > 0)),
		vsync: Set(body.vsync),
		shaders: Set(body.shaders),
		mod_count: Set(body.mod_count),
		pack_hash: Set(body.pack_hash),
		seconds: Set(body.seconds),
		frames: Set(body.frames),
		avg_fps: Set(body.avg_fps),
		median_fps: Set(body.median_fps),
		low1_fps: Set(body.low1_fps),
		low01_fps: Set(body.low01_fps),
		server: Set(body.server.and_then(text).map(|s| s.to_lowercase())),
		width: Set(body.width.filter(|w| (1..=MAX_DIMENSION).contains(w))),
		height: Set(body.height.filter(|h| (1..=MAX_DIMENSION).contains(h))),
		fullscreen: Set(body.fullscreen),
		gpu_driver: Set(body.gpu_driver.and_then(text)),
		gpus: Set(body
			.gpus
			.filter(|gpus| gpus.len() <= MAX_GPUS)
			.and_then(|gpus| gpus.into_iter().map(text).collect())),
		gc_count: Set(body.gc_count.filter(|n| *n >= 0)),
		gc_millis: Set(body.gc_millis.filter(|ms| *ms >= 0)),
		afk: Set(body.afk.filter(valid_afk)),
		spikes: Set(body.spikes.filter(valid_spikes)),
		..Default::default()
	}, pack))
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn endpoint(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	client: ClientKind,
	Json(body): Json<RequestBody>,
) -> Result<NoContent, PerfError> {
	if client != ClientKind::Game {
		return Ok(NoContent);
	}
	let (report, pack) = validate(body, player.id)?;
	if let Some(pack) = pack {
		PerfPack::insert(pack)
			.on_conflict(OnConflict::column(perf_pack::Column::PackHash).do_nothing().to_owned())
			.do_nothing()
			.exec_without_returning(&state.database)
			.await?;
	}

	let recent = PerfReport::find()
		.filter(perf_report::Column::PlayerId.eq(player.id))
		.filter(perf_report::Column::ReportedAt.gt(Utc::now() - MIN_REPORT_INTERVAL))
		.count(&state.database)
		.await?;
	if recent > 0 {
		return Ok(NoContent);
	}

	PerfReport::insert(report).exec_without_returning(&state.database).await?;

	Ok(NoContent)
}

fn validate_profile(
	query: ProfileQuery,
	player_id: i32,
	id: Uuid,
	size: usize,
) -> Result<perf_profile::ActiveModel, PerfError> {
	if size == 0 {
		return Err(PerfError::Invalid("empty profile"));
	}
	if !valid_pack_hash(&query.pack_hash) {
		return Err(PerfError::Invalid("pack_hash"));
	}
	if !valid_version(&query.client_version)
		|| !valid_version(&query.minecraft_version)
		|| query.minecraft_version == ALL_VERSIONS
	{
		return Err(PerfError::Invalid("version"));
	}
	if !(1..=MAX_SECONDS as i32).contains(&query.seconds) {
		return Err(PerfError::Invalid("seconds"));
	}
	Ok(perf_profile::ActiveModel {
		id: Set(id),
		player_id: Set(Some(player_id)),
		pack_hash: Set(query.pack_hash),
		client_version: Set(query.client_version),
		minecraft_version: Set(query.minecraft_version),
		loader: Set(text(query.loader).ok_or(PerfError::Invalid("loader"))?),
		seconds: Set(query.seconds),
		size_bytes: Set(size as i64),
		s3_key: Set(format!("perf-profiles/{id}.sparkprofile")),
		..Default::default()
	})
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn profile_endpoint(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	client: ClientKind,
	Query(query): Query<ProfileQuery>,
	body: Bytes,
) -> Result<NoContent, PerfError> {
	if client != ClientKind::Game || !state.settings.get().perf.profiles_enabled {
		return Ok(NoContent);
	}
	let storage = state.oneclient_sync.clone().ok_or(PerfError::Unavailable)?;
	let id = Uuid::now_v7();
	let profile = validate_profile(query, player.id, id, body.len())?;
	let key = profile.s3_key.as_ref().clone();

	let txn = state.database.begin().await?;
	txn.execute(Statement::from_sql_and_values(
		txn.get_database_backend(),
		"SELECT pg_advisory_xact_lock(hashtext('perf_profile'), $1)",
		[player.id.into()],
	))
	.await?;

	let recent = PerfProfile::find()
		.filter(perf_profile::Column::PlayerId.eq(player.id))
		.filter(perf_profile::Column::CreatedAt.gt(Utc::now() - MIN_PROFILE_INTERVAL))
		.count(&txn)
		.await?;
	if recent > 0 {
		return Err(PerfError::TooSoon);
	}

	PerfProfile::insert(profile).exec_without_returning(&txn).await?;
	txn.commit().await?;

	// Spawned so a client hanging up mid-upload can't leave the row behind.
	tokio::spawn(async move {
		let uploaded = storage
			.bucket()
			.put_object_with_content_type(&key, &body, "application/octet-stream")
			.await;
		if uploaded.is_err()
			&& let Err(error) = PerfProfile::delete_by_id(id).exec(&state.database).await
		{
			warn!(%id, "Unable to delete the row of a failed profile upload: {error}");
		}
		uploaded
	})
	.await??;

	Ok(NoContent)
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;

	use uuid::Uuid;

	use super::{PerfError, ProfileQuery, RequestBody, pack_hash, validate, validate_profile};

	fn report(extra: serde_json::Value) -> RequestBody {
		let mut body = serde_json::json!({
			"client_version": "2.4.1",
			"minecraft_version": "1.21.11",
			"loader": "fabric",
			"os": "Windows 11",
			"cpu_cores": 8,
			"heap_mb": 4096,
			"mod_count": 10,
			"pack_hash": "a".repeat(64),
			"seconds": 300.0,
			"frames": 30000,
			"avg_fps": 100.0,
			"median_fps": 100.0,
			"low1_fps": 50.0,
			"low01_fps": 30.0,
		});
		body.as_object_mut().expect("object").extend(extra.as_object().expect("object").clone());
		serde_json::from_value(body).expect("valid body")
	}

	#[test]
	fn old_clients_still_validate() {
		let (row, _) = validate(report(serde_json::json!({})), 1).expect("valid report");
		assert_eq!(*row.server.as_ref(), None);
		assert_eq!(*row.gpus.as_ref(), None);
	}

	#[test]
	fn gpu_drops_gl_bus_suffix() {
		let gpu = |raw: &str| {
			let (row, _) = validate(report(serde_json::json!({ "gpu": raw })), 1).expect("valid report");
			row.gpu.as_ref().clone()
		};
		assert_eq!(gpu("NVIDIA GeForce RTX 3060/PCIe/SSE2").as_deref(), Some("NVIDIA GeForce RTX 3060"));
		assert_eq!(gpu("GeForce GT 710/PCI/SSE2 ").as_deref(), Some("GeForce GT 710"));
		assert_eq!(gpu("GeForce 6200/AGP/SSE/3DNOW!").as_deref(), Some("GeForce 6200/AGP/SSE"));
		assert_eq!(gpu("Radeon RX550/550 Series").as_deref(), Some("Radeon RX550/550 Series"));
		assert_eq!(gpu("/PCIe/SSE2"), None);
	}

	#[test]
	fn server_is_lowercased_text() {
		let server = |raw: serde_json::Value| {
			let (row, _) = validate(report(serde_json::json!({ "server": raw })), 1).expect("valid report");
			row.server.as_ref().clone()
		};
		assert_eq!(server(" Hypixel.NET ".into()).as_deref(), Some("hypixel.net"));
		assert_eq!(server("singleplayer".into()).as_deref(), Some("singleplayer"));
		assert_eq!(server("".into()), None);
		assert_eq!(server("a\nb".into()), None);
		assert_eq!(server("x".repeat(129).into()), None);
		assert_eq!(server(serde_json::Value::Null), None);
	}

	#[test]
	fn afk_is_kept_only_when_valid() {
		let afk = |raw: serde_json::Value| {
			let (row, _) = validate(report(serde_json::json!({ "afk": raw })), 1).expect("valid report");
			row.afk.as_ref().clone()
		};
		let ok = serde_json::json!({ "interrupted_moved": 3, "max_idle_seconds": 1_000_000, "uploaded": 0 });
		assert_eq!(afk(ok.clone()), Some(ok));
		let many: serde_json::Map<_, _> = (0..17).map(|i| (format!("k_{}", "a".repeat(i)), 1.into())).collect();
		assert_eq!(afk(many.into()), None);
		for bad in [
			serde_json::json!({ "x": -1 }),
			serde_json::json!({ "x": 1_000_001 }),
			serde_json::json!({ "x": 1.5 }),
			serde_json::json!({ "x": "1" }),
			serde_json::json!({ "Moved": 1 }),
			serde_json::json!({ "a1": 1 }),
			serde_json::json!({ "": 1 }),
			serde_json::json!({ "a".repeat(33): 1 }),
			serde_json::json!([1]),
			serde_json::json!(5),
		] {
			assert_eq!(afk(bad.clone()), None, "{bad}");
		}
		assert!(afk(serde_json::json!({ "a".repeat(32): 1 })).is_some());
		assert_eq!(afk(serde_json::Value::Null), None);
	}

	#[test]
	fn spikes_are_kept_only_when_small_objects() {
		let spikes = |raw: serde_json::Value| {
			let (row, _) = validate(report(serde_json::json!({ "spikes": raw })), 1).expect("valid report");
			row.spikes.as_ref().clone()
		};
		let ok = serde_json::json!({ "slow_frames": 3, "causes": [{ "mod": "sodium", "samples": 4, "stack": ["a.B.c:1"] }] });
		assert_eq!(spikes(ok.clone()), Some(ok));
		assert_eq!(spikes(serde_json::json!({ "stack": "x".repeat(super::MAX_SPIKES_BYTES) })), None);
		assert_eq!(spikes(serde_json::json!([1])), None);
		assert_eq!(spikes(serde_json::json!({ "causes": [{ "stack": ["a\0b"] }] })), None);
		assert_eq!(spikes(serde_json::Value::Null), None);
	}

	#[test]
	fn optional_hardware_out_of_range_is_dropped() {
		let (row, _) = validate(
			report(serde_json::json!({
				"width": 0, "height": 16385, "gc_count": -1, "gc_millis": 5,
				"gpus": vec!["a"; 9], "gpu_driver": "4.6.0 NVIDIA 560.94",
			})),
			1,
		)
		.expect("valid report");
		assert_eq!(*row.width.as_ref(), None);
		assert_eq!(*row.height.as_ref(), None);
		assert_eq!(*row.gc_count.as_ref(), None);
		assert_eq!(*row.gc_millis.as_ref(), Some(5));
		assert_eq!(*row.gpus.as_ref(), None);
		assert_eq!(row.gpu_driver.as_ref().as_deref(), Some("4.6.0 NVIDIA 560.94"));

		let (row, _) = validate(
			report(serde_json::json!({ "width": 1920, "height": 1080, "gpus": [" Intel UHD 630 ", "NVIDIA RTX 3060"] })),
			1,
		)
		.expect("valid report");
		assert_eq!(*row.width.as_ref(), Some(1920));
		assert_eq!(*row.height.as_ref(), Some(1080));
		assert_eq!(*row.gpus.as_ref(), Some(vec!["Intel UHD 630".to_owned(), "NVIDIA RTX 3060".to_owned()]));

		let (row, _) = validate(report(serde_json::json!({ "gpus": ["ok", ""] })), 1).expect("valid report");
		assert_eq!(*row.gpus.as_ref(), None);
	}

	#[test]
	fn profile_validation() {
		let query = |hash: &str, seconds| ProfileQuery {
			pack_hash: hash.to_owned(),
			client_version: "2.4.1".to_owned(),
			minecraft_version: "1.21.11".to_owned(),
			loader: "fabric".to_owned(),
			seconds,
		};
		let hash = "a".repeat(64);
		let id = Uuid::now_v7();
		let profile = validate_profile(query(&hash, 60), 1, id, 10).expect("valid profile");
		assert_eq!(*profile.s3_key.as_ref(), format!("perf-profiles/{id}.sparkprofile"));
		assert!(matches!(validate_profile(query(&hash, 60), 1, id, 0), Err(PerfError::Invalid(_))));
		assert!(validate_profile(query("A".repeat(64).as_str(), 60), 1, id, 10).is_err());
		assert!(validate_profile(query(&hash, 0), 1, id, 10).is_err());
	}

	#[test]
	fn pack_hash_matches_client_format() {
		let mods = BTreeMap::from([
			("a-b".to_owned(), "1".to_owned()),
			("a".to_owned(), "2.0+mc1.21".to_owned()),
		]);
		assert_eq!(
			pack_hash(&mods),
			"fcf4abafd64ad5196c140f3f56261f73d1c4f3eea0e259c46ab5841f42d0374d"
		);
	}
}
