use std::{
	collections::{BTreeMap, HashMap, HashSet},
	sync::{
		Arc, Mutex as StdMutex, MutexGuard, PoisonError, Weak,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use entities::sea_orm_active_enums::{BodySlot, PlayerStatus};
use moka::future::Cache;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value};
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, RwLock};
use uuid::Uuid;

use crate::api::v0::{
	account::{ClientKind, TokenAccess},
	bonuses::{BonusRef, BonusRetries, DiscoveryWrites},
	cosmetics::EmoteInfo,
	websocket::{
		SharedEmoteRequests,
		colors::SlotColors,
		outbound::{PacketSender, Subscriptions},
		structs::{EmoteAnchor, PetPlay, SharedEmote},
	},
};

pub type ConnectionId = Uuid;

const MAX_STRANGERS: u64 = 150_000;
const STRANGER_TTL: Duration = Duration::from_secs(10 * 60);

/// Everything the websocket layer keeps in memory, shared across connections.
#[derive(Debug, Clone, Default)]
pub struct RealtimeState {
	pub connections: Arc<RwLock<HashMap<ConnectionId, RealtimeConnection>>>,
	pub connections_by_owner: Arc<RwLock<HashMap<Uuid, HashSet<ConnectionId>>>>,
	/// Boxed, so growing the map moves pointers and not every player's state.
	pub player_runtime: Arc<RwLock<HashMap<Uuid, Box<PlayerRuntimeState>>>>,
	pub strangers: Strangers,
	pub watchers: Arc<RwLock<HashMap<Uuid, HashSet<ConnectionId>>>>,
	/// Delegates' sockets, keyed by the player they act as. They get that
	/// player's packets but are not their connection: no presence, no session.
	pub delegate_listeners: Arc<RwLock<HashMap<Uuid, HashMap<ConnectionId, PacketSender>>>>,
	pub impersonation_listeners: Arc<RwLock<HashMap<Uuid, HashMap<ConnectionId, PacketSender>>>>,
	pub playtime: PlaytimeSessions,
	/// Held while a player's play session opens or ends, so the shared map is
	/// never locked across a query.
	pub playtime_updates: PlayerLocks,
	pub shared_emotes: Arc<RwLock<SharedEmoteRequests>>,
	pub emote_transitions: Arc<Mutex<()>>,
	pub emote_generations: Arc<AtomicU64>,
	pub emote_definitions: Arc<RwLock<HashMap<i32, EmoteInfo>>>,
	pub bonus_updates: PlayerLocks,
	pub discovery_deliveries: PlayerLocks,
	pub discovery_writes: Arc<StdMutex<DiscoveryWrites>>,
	pub bonus_retries: BonusRetries,
	pub socket_retirements: SocketRetirements,
	pub player_updates: PlayerLocks,
	pub unread_pushes: PlayerLocks,
	pub slot_rules: Arc<RwLock<()>>,
	pub friend_presence: FriendPresence,
	pub encounters: Arc<StdMutex<EncounterTracker>>,
}

/// Players looked up lately who have never used PolyPlus.
#[derive(Debug, Clone)]
pub struct Strangers(Cache<Uuid, ()>);

impl Default for Strangers {
	fn default() -> Self {
		Self(
			Cache::builder()
				.max_capacity(MAX_STRANGERS)
				.time_to_live(STRANGER_TTL)
				.build(),
		)
	}
}

impl Strangers {
	pub fn contains(&self, player: &Uuid) -> bool {
		self.0.contains_key(player)
	}

	pub async fn add(&self, player: Uuid) {
		self.0.insert(player, ()).await;
	}

	pub async fn remove(&self, player: &Uuid) {
		self.0.invalidate(player).await;
	}
}

impl RealtimeState {
	/// Whoever already watches them has to hear about what they put on next.
	pub async fn welcome_stranger(&self, player: Uuid) {
		if !self.strangers.contains(&player) {
			return;
		}
		if self.watchers.read().await.contains_key(&player) {
			self.player_runtime.write().await.entry(player).or_default();
		}
		self.strangers.remove(&player).await;
	}

	pub fn next_emote_generation(&self) -> u64 {
		self.emote_generations.fetch_add(1, Ordering::Relaxed) + 1
	}

	/// Drops the players `send_to_owner` would reach nobody for.
	pub async fn retain_listening(&self, players: &mut Vec<Uuid>) {
		let connected = self.connections_by_owner.read().await;
		let delegates = self.delegate_listeners.read().await;
		let impersonations = self.impersonation_listeners.read().await;
		players.retain(|player| {
			connected.contains_key(player)
				|| delegates.contains_key(player)
				|| impersonations.contains_key(player)
		});
	}

	pub async fn connection_counts(&self) -> ConnectionCounts {
		let connections = self.connections.read().await;
		let total = connections.len();
		let game = connections
			.values()
			.filter(|connection| connection.kind == ClientKind::Game)
			.count();

		let mut features = BTreeMap::new();
		for feature in connections
			.values()
			.flat_map(|connection| &connection.features)
		{
			*features.entry(*feature).or_insert(0) += 1;
		}

		ConnectionCounts {
			total,
			game,
			other: total - game,
			features,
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

const MIN_LOCK_PRUNE: usize = 1024;

#[derive(Debug, Clone, Default)]
pub struct PlayerLocks(Arc<StdMutex<LockMap>>);

#[derive(Debug, Default)]
struct LockMap {
	locks: HashMap<Uuid, Weak<Mutex<()>>>,
	prune_at: usize,
}

impl LockMap {
	/// Amortized: the map has to double before it is scanned again.
	fn prune(&mut self) {
		if self.locks.len() >= self.prune_at.max(MIN_LOCK_PRUNE) {
			self.locks.retain(|_, lock| lock.strong_count() > 0);
			self.prune_at = self.locks.len() * 2;
		}
	}
}

impl PlayerLocks {
	pub async fn lock(&self, player: Uuid) -> OwnedMutexGuard<()> {
		let lock = {
			let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
			match map.locks.get(&player).and_then(Weak::upgrade) {
				Some(lock) => lock,
				None => {
					map.prune();
					let lock = Arc::new(Mutex::new(()));
					map.locks.insert(player, Arc::downgrade(&lock));
					lock
				}
			}
		};
		lock.lock_owned().await
	}
}

#[derive(Debug, Clone, Default)]
pub struct SocketRetirements(Arc<StdMutex<HashMap<ConnectionId, Arc<Notify>>>>);

impl SocketRetirements {
	fn signals(&self) -> MutexGuard<'_, HashMap<ConnectionId, Arc<Notify>>> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	pub fn watch(&self, connection_id: ConnectionId) -> Arc<Notify> {
		self.signals().entry(connection_id).or_default().clone()
	}

	pub fn forget(&self, connection_id: ConnectionId) {
		self.signals().remove(&connection_id);
	}

	pub fn retire(&self, connection_id: ConnectionId) -> bool {
		let signal = self.signals().get(&connection_id).cloned();
		signal.inspect(|signal| signal.notify_one()).is_some()
	}
}

/// Live websocket connections, split by what kind of client holds them.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ConnectionCounts {
	pub total: usize,
	pub game: usize,
	pub other: usize,
	pub features: BTreeMap<ClientFeature, usize>,
}

/// A single live websocket connection.
#[derive(Debug, Clone)]
pub struct RealtimeConnection {
	pub owner: Uuid,
	pub tx: PacketSender,
	pub subscriptions: Subscriptions,
	pub kind: ClientKind,
	pub access: TokenAccess,
	pub features: HashSet<ClientFeature>,
}

impl RealtimeConnection {
	pub fn acts_as_owner(&self) -> bool {
		self.access != TokenAccess::SpecialChat
	}

	pub fn supports(&self, feature: ClientFeature) -> bool {
		self.features.contains(&feature)
	}
}

#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	Eq,
	Hash,
	PartialOrd,
	Ord,
	Serialize,
	Deserialize,
	JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ClientFeature {
	FriendPresence,
	VoiceProvider,
}

impl ClientFeature {
	pub const ALL: [Self; 2] = [Self::FriendPresence, Self::VoiceProvider];

	pub fn name(self) -> &'static str {
		match self {
			Self::FriendPresence => "friend_presence",
			Self::VoiceProvider => "voice_provider",
		}
	}

	pub fn parse_list(list: &str) -> HashSet<Self> {
		list.split(',')
			.filter_map(|name| from_value(Value::String(name.trim().to_owned())).ok())
			.collect()
	}
}

#[derive(Debug, Default)]
pub struct EncounterTracker {
	pub pairs: HashMap<(Uuid, Uuid), PairAccrual>,
	pub last_tick: Option<Instant>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PairAccrual {
	pub together: Duration,
	pub recorded: bool,
}

#[derive(Debug, Clone)]
pub struct FriendPresence(Arc<StdMutex<FriendPresenceState>>);

#[derive(Debug)]
pub struct FriendPresenceState {
	pub booted_at: Instant,
	pub announced: HashMap<Uuid, PresenceView>,
	pub friends: HashMap<Uuid, Arc<HashSet<Uuid>>>,
	pub epoch: u64,
	pub offline_timers: HashMap<Uuid, u64>,
	pub timer_seq: u64,
	pub ended_activities: HashMap<Uuid, EndedActivity>,
}

#[derive(Debug, Clone)]
pub struct EndedActivity {
	pub kind: ActivityKind,
	pub host: Option<String>,
	pub started_at: DateTime<Utc>,
	pub ended_at: Instant,
}

impl Default for FriendPresence {
	fn default() -> Self {
		Self(Arc::new(StdMutex::new(FriendPresenceState {
			booted_at: Instant::now(),
			announced: HashMap::new(),
			friends: HashMap::new(),
			epoch: 0,
			offline_timers: HashMap::new(),
			timer_seq: 0,
			ended_activities: HashMap::new(),
		})))
	}
}

impl FriendPresence {
	pub fn lock(&self) -> MutexGuard<'_, FriendPresenceState> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// Cosmetic state a player is currently broadcasting to watchers.
#[derive(Debug, Clone, Default)]
pub struct PlayerRuntimeState {
	pub equipped: HashMap<BodySlot, i32>,
	pub active_emote: Option<ActiveEmote>,
	pub active_emote_definition: Option<EmoteInfo>,
	pub particle_color: Option<i32>,
	pub colors: HashMap<i32, SlotColors>,
	pub aura_defaults: HashSet<i32>,
	/// The status the player picked, `None` meaning derive it from their connection.
	pub status_override: Option<PlayerStatus>,
	pub custom_status: Option<CustomStatus>,
	pub activity: Option<Activity>,
	pub activity_connection: Option<ConnectionId>,
	pub activity_host: Option<String>,
	pub hosted_until: Option<DateTime<Utc>>,
	pub show_activity: bool,
	pub bonuses: Vec<BonusRef>,
	pub pet_play: PetPlay,
	pub live: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActiveEmote {
	pub emote_id: i32,
	pub started_at: i64,
	pub anchor: Option<EmoteAnchor>,
	pub shared: Option<SharedEmote>,
	pub generation: u64,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CustomStatus {
	pub text: String,
	pub expires_at: Option<DateTime<Utc>>,
}

impl CustomStatus {
	pub fn is_live(&self, now: DateTime<Utc>) -> bool {
		self.expires_at.is_none_or(|expires_at| expires_at > now)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
	Menu,
	Singleplayer,
	Hosted,
	Lan,
	Multiplayer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Activity {
	pub kind: ActivityKind,
	pub label: String,
	pub name: Option<String>,
	pub detail: Option<String>,
	pub started_at: DateTime<Utc>,
	pub joinable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceView {
	pub status: PlayerStatus,
	pub custom_status: Option<CustomStatus>,
	pub activity: Option<Activity>,
}

impl PresenceView {
	pub fn of(connected: bool, runtime: Option<&PlayerRuntimeState>) -> Self {
		let status = effective_status(
			connected,
			runtime.and_then(|runtime| runtime.status_override),
		);
		Self {
			status,
			custom_status: visible_custom_status(
				status,
				runtime.and_then(|runtime| runtime.custom_status.as_ref()),
			),
			activity: runtime.and_then(|runtime| visible_activity(status, runtime)),
		}
	}
}

fn visible_activity(
	status: PlayerStatus,
	runtime: &PlayerRuntimeState,
) -> Option<Activity> {
	let mut activity = runtime
		.activity
		.clone()
		.filter(|_| status != PlayerStatus::Offline && runtime.show_activity)?;
	activity.joinable = activity.kind == ActivityKind::Hosted
		&& runtime
			.hosted_until
			.is_some_and(|hosted_until| hosted_until > Utc::now());
	Some(activity)
}

pub fn visible_custom_status(
	status: PlayerStatus,
	custom_status: Option<&CustomStatus>,
) -> Option<CustomStatus> {
	custom_status
		.filter(|custom_status| {
			status != PlayerStatus::Offline && custom_status.is_live(Utc::now())
		})
		.cloned()
}

pub fn shows_badge(in_game: bool, status_override: Option<PlayerStatus>) -> bool {
	in_game || status_override == Some(PlayerStatus::Offline)
}

#[cfg(test)]
mod lock_tests {
	use std::time::Duration;

	use uuid::Uuid;

	use super::{MIN_LOCK_PRUNE, PlayerLocks};

	#[tokio::test]
	async fn one_player_waits_while_another_goes_ahead() {
		let locks = PlayerLocks::default();
		let (busy, other) = (Uuid::new_v4(), Uuid::new_v4());
		let held = locks.lock(busy).await;

		let waiting = tokio::time::timeout(Duration::from_millis(20), locks.lock(busy)).await;
		assert!(waiting.is_err());
		let free = tokio::time::timeout(Duration::from_millis(20), locks.lock(other)).await;
		assert!(free.is_ok());

		drop(held);
		drop(free);
		let _again = locks.lock(busy).await;
		for _ in 0..MIN_LOCK_PRUNE * 4 {
			drop(locks.lock(Uuid::new_v4()).await);
		}
		let map = locks.0.lock().expect("lock map");
		assert!(map.locks.len() <= MIN_LOCK_PRUNE && map.locks.contains_key(&busy));
	}
}

#[cfg(test)]
mod status_tests {
	use super::*;
	use crate::api::v0::websocket::outbound::packet_channel;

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
		let (tx, _rx) = packet_channel();
		let owner = Uuid::new_v4();
		let launcher = Uuid::new_v4();
		let game = Uuid::new_v4();
		let mut connections = HashMap::from([(
			launcher,
			RealtimeConnection {
				owner,
				tx: tx.clone(),
				subscriptions: Subscriptions::default(),
				kind: ClientKind::Other,
				access: TokenAccess::Player,
				features: HashSet::new(),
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
				subscriptions: Subscriptions::default(),
				kind: ClientKind::Game,
				access: TokenAccess::Player,
				features: HashSet::new(),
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

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_watched_stranger_gets_a_runtime_once_they_sign_in() {
		let rt = RealtimeState::default();
		let [watched, unwatched, unseen] = [1, 2, 3].map(Uuid::from_u128);
		rt.strangers.add(watched).await;
		rt.strangers.add(unwatched).await;
		let watcher = HashSet::from([Uuid::from_u128(9)]);
		rt.watchers.write().await.extend([(watched, watcher.clone()), (unseen, watcher)]);

		for player in [watched, unwatched, unseen] {
			rt.welcome_stranger(player).await;
			assert!(!rt.strangers.contains(&player));
		}
		let runtimes = rt.player_runtime.read().await;
		assert_eq!(runtimes.keys().collect::<Vec<_>>(), [&watched]);
		assert!(!runtimes[&watched].live);
	}
}
