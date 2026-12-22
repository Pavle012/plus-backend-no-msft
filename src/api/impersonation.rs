use std::{
	collections::HashMap,
	fmt,
	sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError},
	time::Duration,
};

use axum::{
	Json,
	http::{Method, StatusCode},
	response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{ImpersonationMode, ImpersonationVia},
};
use moka::future::Cache;
use pasetors::claims::Claims;
use sea_orm::{DatabaseConnection, DbErr, EntityTrait};
use serde_json::json;
use tokio::sync::watch;
use uuid::Uuid;

use crate::api::admin_audit::Via;

const ID_CLAIM: &str = "impersonation";
const STAFF_CLAIM: &str = "impersonator";
const MODE_CLAIM: &str = "impersonation_mode";
const RECHECK_AFTER: Duration = Duration::from_secs(5);
const MAX_TRACKED: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Impersonation {
	pub(crate) id: Uuid,
	pub(crate) staff_id: i32,
	pub(crate) mode: ImpersonationMode,
}

impl Impersonation {
	pub(crate) fn add_claims(&self, claims: &mut Claims) -> Result<(), pasetors::errors::Error> {
		claims.add_additional(ID_CLAIM, self.id.as_hyphenated().to_string())?;
		claims.add_additional(STAFF_CLAIM, self.staff_id)?;
		claims.add_additional(MODE_CLAIM, mode_name(self.mode))
	}

	pub(crate) fn from_claims(claims: &Claims) -> Option<Result<Self, ()>> {
		let id = claims.get_claim(ID_CLAIM)?;
		Some(
			(|| {
				let id = Uuid::parse_str(id.as_str()?).ok()?;
				let staff_id = i32::try_from(claims.get_claim(STAFF_CLAIM)?.as_i64()?).ok()?;
				let mode = match claims.get_claim(MODE_CLAIM)?.as_str()? {
					"full" => ImpersonationMode::Full,
					"read_only" => ImpersonationMode::ReadOnly,
					_ => return None,
				};
				Some(Self { id, staff_id, mode })
			})()
			.ok_or(()),
		)
	}
}

fn mode_name(mode: ImpersonationMode) -> &'static str {
	match mode {
		ImpersonationMode::ReadOnly => "read_only",
		ImpersonationMode::Full => "full",
	}
}

pub(crate) fn audit_via(via: ImpersonationVia) -> Via {
	match via {
		ImpersonationVia::Panel => Via::Panel,
		ImpersonationVia::Mcp => Via::Mcp,
	}
}

#[derive(Debug, Clone, Copy)]
struct Live {
	via: ImpersonationVia,
	expires_at: DateTime<Utc>,
}

#[derive(Clone)]
pub(crate) struct Impersonations {
	live: Cache<Uuid, Option<Live>>,
	ends: Arc<StdMutex<HashMap<Uuid, watch::Sender<bool>>>>,
}

impl fmt::Debug for Impersonations {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Impersonations").finish_non_exhaustive()
	}
}

impl Default for Impersonations {
	fn default() -> Self {
		Self {
			live: Cache::builder()
				.time_to_live(RECHECK_AFTER)
				.max_capacity(MAX_TRACKED)
				.build(),
			ends: Arc::default(),
		}
	}
}

impl Impersonations {
	fn ends(&self) -> MutexGuard<'_, HashMap<Uuid, watch::Sender<bool>>> {
		self.ends.lock().unwrap_or_else(PoisonError::into_inner)
	}

	async fn live(&self, db: &DatabaseConnection, id: Uuid) -> Result<Option<Live>, DbErr> {
		if let Some(hit) = self.live.get(&id).await {
			return Ok(hit.filter(|live| live.expires_at > Utc::now()));
		}
		let live = StaffImpersonations::find_by_id(id)
			.one(db)
			.await?
			.filter(|row| row.ended_at.is_none())
			.map(|row| Live {
				via: row.via,
				expires_at: row.expires_at.with_timezone(&Utc),
			});
		self.live.insert(id, live).await;
		Ok(live.filter(|live| live.expires_at > Utc::now()))
	}

	pub(crate) async fn via_if_live(
		&self,
		db: &DatabaseConnection,
		id: Uuid,
	) -> Result<Option<ImpersonationVia>, DbErr> {
		Ok(self.live(db, id).await?.map(|live| live.via))
	}

	pub(crate) async fn live_until(
		&self,
		db: &DatabaseConnection,
		id: Uuid,
	) -> Result<Option<DateTime<Utc>>, DbErr> {
		Ok(self.live(db, id).await?.map(|live| live.expires_at))
	}

	pub(crate) fn ended_signal(&self, id: Uuid) -> watch::Receiver<bool> {
		self.ends()
			.entry(id)
			.or_insert_with(|| watch::channel(false).0)
			.subscribe()
	}

	pub(crate) fn forget_signal(&self, id: Uuid) {
		let mut ends = self.ends();
		if ends.get(&id).is_some_and(|sender| sender.receiver_count() == 0) {
			ends.remove(&id);
		}
	}

	pub(crate) async fn end(&self, id: Uuid) {
		self.live.insert(id, None).await;
		if let Some(sender) = self.ends().remove(&id) {
			sender.send_replace(true);
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
	Ended,
	ReadOnly,
	Blocked,
	Hidden,
}

impl IntoResponse for Refusal {
	fn into_response(self) -> Response {
		let (status, code, message) = match self {
			Self::Ended => (
				StatusCode::UNAUTHORIZED,
				"impersonation_ended",
				"This sign-in has ended. Start a new one to keep going.",
			),
			Self::ReadOnly => (
				StatusCode::FORBIDDEN,
				"impersonation_read_only",
				"You're signed in as this player to look only. Start again with changes \
				 allowed to do this.",
			),
			Self::Blocked => (
				StatusCode::FORBIDDEN,
				"impersonation_blocked",
				"Staff can't do this while signed in as a player.",
			),
			Self::Hidden => (
				StatusCode::FORBIDDEN,
				"impersonation_blocked",
				"Status changes are off while you're signed in as a player, so their friends \
				 don't see you.",
			),
		};
		(status, Json(json!({ "error": code, "message": message }))).into_response()
	}
}

fn segments(path: &str) -> Vec<&str> {
	let segments: Vec<&str> = path.trim_end_matches('/').split('/').skip(1).collect();
	match segments.split_first() {
		Some((&"v1", rest)) => rest.to_vec(),
		_ => segments,
	}
}

pub(crate) fn is_write(method: &Method, path: &str) -> bool {
	!matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
		&& !matches!(
			segments(path).as_slice(),
			["players", "resolve"] | ["support", "tickets", _, "read", ..]
		)
}

fn blocked(method: &Method, path: &str) -> bool {
	let segments = segments(path);
	match segments.as_slice() {
		["account"] => *method == Method::DELETE,
		["account", "links"] => false,
		["support", "tickets", _, "read", ..] => false,
		["support", "tickets" | "queued" | "attachments" | "test-builds", ..] => {
			is_write(method, path)
		}
		["account", "links", ..] => true,
		["account", "refresh" | "link-puid" | "delete" | "deletion", ..]
		| ["checkout", ..]
		| ["gift-codes", "redeem"]
		| ["subscriptions", _, "manage"]
		| ["support", "link", ..]
		| ["oidc", ..]
		| ["oauth", ..]
		| ["tokens", ..]
		| ["party", "voice", "token" | "pass"]
		| ["party", "pass"]
		| ["voice", _, "credentials"]
		| ["admin", "special-chat", "token"]
		| ["admin", "players", _, "impersonate"] => true,
		_ => false,
	}
}

pub(crate) fn refusal(mode: ImpersonationMode, method: &Method, path: &str) -> Option<Refusal> {
	if blocked(method, path) {
		return Some(Refusal::Blocked);
	}
	if !is_write(method, path) {
		return None;
	}
	match mode {
		ImpersonationMode::ReadOnly => Some(Refusal::ReadOnly),
		ImpersonationMode::Full => {
			matches!(segments(path).as_slice(), ["account", "status" | "custom-status"])
				.then_some(Refusal::Hidden)
		}
	}
}
