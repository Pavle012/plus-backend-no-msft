use std::{
	collections::{HashMap, HashSet},
	sync::Arc,
};

use chrono::{DateTime, Utc};
use entities::sea_orm_active_enums::{BodySlot, PlayerStatus};
use schemars::JsonSchema;
use serde::Serialize;
use tokio::sync::{RwLock, mpsc};
use uuid::Uuid;

use crate::api::v0::{account::ClientKind, websocket::structs::ClientBoundPacket};

pub type ConnectionId = Uuid;

/// Everything the websocket layer keeps in memory, shared across connections.
#[derive(Debug, Clone, Default)]
pub struct RealtimeState {
	pub connections: Arc<RwLock<HashMap<ConnectionId, RealtimeConnection>>>,
	pub connections_by_owner: Arc<RwLock<HashMap<Uuid, HashSet<ConnectionId>>>>,
	pub player_runtime: Arc<RwLock<HashMap<Uuid, PlayerRuntimeState>>>,
	pub watchers: Arc<RwLock<HashMap<Uuid, HashSet<ConnectionId>>>>,
	/// Delegates' sockets, keyed by the player they act as. They get that
	/// player's packets but are not their connection: no presence, no session.
	pub delegate_listeners: Arc<
		RwLock<HashMap<Uuid, HashMap<ConnectionId, mpsc::UnboundedSender<ClientBoundPacket>>>>,
	>,
	pub playtime: PlaytimeSessions,
}

impl RealtimeState {
	pub async fn connection_counts(&self) -> ConnectionCounts {
		let connections = self.connections.read().await;
		let total = connections.len();
		let game = connections
			.values()
			.filter(|connection| connection.kind == ClientKind::Game)
			.count();

		ConnectionCounts {
			total,
			game,
			other: total - game,
		}
	}

	pub async fn in_game(&self, owner: &Uuid) -> bool {
		let connections_by_owner = self.connections_by_owner.read().await;
		let connections = self.connections.read().await;
		holds_game_connection(&connections, connections_by_owner.get(owner))
	}
}

pub fn holds_game_connection(
	connections: &HashMap<ConnectionId, RealtimeConnection>,
	owner_connections: Option<&HashSet<ConnectionId>>,
) -> bool {
	owner_connections.is_some_and(|ids| {
		ids.iter().any(|id| {
			connections
				.get(id)
				.is_some_and(|connection| connection.kind == ClientKind::Game)
		})
	})
}

/// Live websocket connections, split by what kind of client holds them.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ConnectionCounts {
	pub total: usize,
	pub game: usize,
	pub other: usize,
}

/// A single live websocket connection.
#[derive(Debug, Clone)]
pub struct RealtimeConnection {
	pub owner: Uuid,
	pub tx: mpsc::UnboundedSender<ClientBoundPacket>,
	pub subscriptions: HashSet<Uuid>,
	pub kind: ClientKind,
}

/// Cosmetic state a player is currently broadcasting to watchers.
#[derive(Debug, Clone, Default)]
pub struct PlayerRuntimeState {
	pub equipped: HashMap<BodySlot, i32>,
	pub active_emote: Option<ActiveEmote>,
	pub particle_color: Option<i32>,
	/// The status the player picked, `None` meaning derive it from their connection.
	pub status_override: Option<PlayerStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveEmote {
	pub emote_id: i32,
	pub started_at: i64,
}

/// The status other players see: offline while disconnected, otherwise the
/// player's pick, defaulting to online.
pub fn effective_status(
	connected: bool,
	status_override: Option<PlayerStatus>,
) -> PlayerStatus {
	if !connected {
		return PlayerStatus::Offline;
	}
	status_override.unwrap_or(PlayerStatus::Online)
}

pub fn shows_badge(in_game: bool, status_override: Option<PlayerStatus>) -> bool {
	in_game || status_override == Some(PlayerStatus::Offline)
}

#[cfg(test)]
mod status_tests {
	use super::*;

	#[test]
	fn effective_status_respects_connection_then_override() {
		use PlayerStatus::*;
		assert_eq!(effective_status(false, None), Offline);
		assert_eq!(effective_status(false, Some(Online)), Offline);
		assert_eq!(effective_status(true, None), Online);
		assert_eq!(effective_status(true, Some(Offline)), Offline);
		assert_eq!(effective_status(true, Some(Online)), Online);
	}

	#[test]
	fn appear_offline_badge_ignores_connection() {
		use PlayerStatus::*;
		assert_eq!(shows_badge(true, Some(Offline)), shows_badge(false, Some(Offline)));
		assert!(shows_badge(false, Some(Offline)));
		assert!(shows_badge(true, None));
		assert!(!shows_badge(false, None));
	}

	#[test]
	fn launcher_only_connection_shows_no_badge() {
		let (tx, _rx) = mpsc::unbounded_channel();
		let owner = Uuid::new_v4();
		let launcher = Uuid::new_v4();
		let game = Uuid::new_v4();
		let mut connections = HashMap::from([(
			launcher,
			RealtimeConnection {
				owner,
				tx: tx.clone(),
				subscriptions: HashSet::new(),
				kind: ClientKind::Other,
			},
		)]);
		let mut owner_connections = HashSet::from([launcher]);
		assert!(!holds_game_connection(&connections, Some(&owner_connections)));
		assert!(!holds_game_connection(&connections, None));

		connections.insert(
			game,
			RealtimeConnection {
				owner,
				tx,
				subscriptions: HashSet::new(),
				kind: ClientKind::Game,
			},
		);
		owner_connections.insert(game);
		assert!(holds_game_connection(&connections, Some(&owner_connections)));
	}
}

pub type PlaytimeSessions = Arc<RwLock<HashMap<Uuid, PlaytimeSession>>>;

#[derive(Debug, Clone)]
pub struct PlaytimeSession {
	pub player_id: i32,
	/// Row in `play_session` to heartbeat and close.
	pub session_row_id: i64,
	pub last_accounted_at: DateTime<Utc>,
}
