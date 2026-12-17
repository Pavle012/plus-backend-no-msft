use std::{
	collections::{BTreeSet, HashMap, HashSet},
	sync::Arc,
	time::{Duration, Instant},
};

use tokio::sync::{Mutex, MutexGuard, RwLock};
use uuid::Uuid;

use super::{
	join::SharedJoinRequests,
	models::{LocationKind, MemberState, VoiceProviderId},
	play::ActivePlays,
};
use crate::api::state::ConnectionId;

#[derive(Debug, Clone)]
pub(in crate::api) struct PartyRuntime {
	inner: Arc<RwLock<Inner>>,
	// ponytail: one lock for every party, per-party locks if it ever shows contention.
	mutations: Arc<Mutex<()>>,
	booted_at: Instant,
	pub(super) plays: ActivePlays,
	pub(super) joins: SharedJoinRequests,
}

#[derive(Debug, Default)]
struct Inner {
	states: HashMap<Uuid, MemberState>,
	forwarded_at: HashMap<Uuid, Instant>,
	flush_pending: HashSet<Uuid>,
	last_seen: HashMap<Uuid, Instant>,
	party_of: HashMap<Uuid, Uuid>,
	rosters: HashMap<Uuid, Vec<Uuid>>,
	leaders: HashMap<Uuid, Uuid>,
	picks: HashMap<Uuid, VoicePick>,
	voice_joined: HashMap<Uuid, u64>,
	voice_seq: u64,
	voice_connections: HashMap<Uuid, ConnectionId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VoicePick {
	pub(super) provider: VoiceProviderId,
	pub(super) blocked: BTreeSet<Uuid>,
}

impl Inner {
	fn mark_voice_joined(&mut self, player: Uuid) {
		self.voice_seq += 1;
		self.voice_joined.insert(player, self.voice_seq);
	}
}

pub(super) enum Forward {
	Now,
	After(Duration),
	Pending,
}

impl PartyRuntime {
	pub(in crate::api) fn new() -> Self {
		Self {
			inner: Arc::default(),
			mutations: Arc::default(),
			booted_at: Instant::now(),
			plays: ActivePlays::default(),
			joins: SharedJoinRequests::default(),
		}
	}

	pub(super) async fn lock(&self) -> MutexGuard<'_, ()> {
		self.mutations.lock().await
	}

	pub(super) async fn state_of(&self, player: Uuid) -> Option<MemberState> {
		self.inner.read().await.states.get(&player).cloned()
	}

	pub(super) async fn states_of(&self, players: &[Uuid]) -> HashMap<Uuid, MemberState> {
		let inner = self.inner.read().await;
		players
			.iter()
			.filter_map(|player| Some((*player, inner.states.get(player)?.clone())))
			.collect()
	}

	pub(super) async fn set_state(
		&self,
		player: Uuid,
		connection: ConnectionId,
		mut state: MemberState,
	) -> Option<bool> {
		let mut inner = self.inner.write().await;
		let holder = inner.voice_connections.get(&player).copied();
		let mut moved = None;
		if state.voice.in_voice {
			if holder != Some(connection) {
				moved = Some(true);
			}
			inner.voice_connections.insert(player, connection);
		} else if holder == Some(connection) {
			inner.voice_connections.remove(&player);
			moved = Some(false);
		} else if holder.is_some()
			&& let Some(current) = inner.states.get(&player)
		{
			state.voice = current.voice.clone();
		}
		if !state.voice.in_voice {
			inner.voice_joined.remove(&player);
		} else if !inner.voice_joined.contains_key(&player) {
			inner.mark_voice_joined(player);
		}
		inner.states.insert(player, state);
		moved
	}

	pub(super) async fn drop_voice_connection(
		&self,
		player: Uuid,
		connection: ConnectionId,
	) -> bool {
		let mut inner = self.inner.write().await;
		if inner.voice_connections.get(&player) != Some(&connection) {
			return false;
		}
		inner.voice_connections.remove(&player);
		inner.voice_joined.remove(&player);
		if let Some(state) = inner.states.get_mut(&player) {
			state.voice.in_voice = false;
			state.voice.transport = None;
		}
		true
	}

	pub(super) async fn went_offline(&self, player: Uuid, in_party: bool) {
		let mut inner = self.inner.write().await;
		inner.states.remove(&player);
		inner.forwarded_at.remove(&player);
		inner.voice_joined.remove(&player);
		inner.voice_connections.remove(&player);
		if in_party {
			inner.last_seen.insert(player, Instant::now());
		}
	}

	pub(super) async fn forget_seen(&self, player: Uuid) {
		self.inner.write().await.last_seen.remove(&player);
	}

	pub(super) async fn offline_for(&self, player: Uuid) -> Duration {
		self.inner
			.read()
			.await
			.last_seen
			.get(&player)
			.copied()
			.unwrap_or(self.booted_at)
			.elapsed()
	}

	pub(super) async fn party_of(&self, player: Uuid) -> Option<Uuid> {
		self.inner.read().await.party_of.get(&player).copied()
	}

	pub(super) async fn roster(&self, party: Uuid) -> Option<Vec<Uuid>> {
		self.inner.read().await.rosters.get(&party).cloned()
	}

	pub(super) async fn sync_roster(
		&self,
		party: Uuid,
		leader: Uuid,
		players: Vec<Uuid>,
	) {
		let mut inner = self.inner.write().await;
		let previous = inner.rosters.remove(&party).unwrap_or_default();
		for player in &previous {
			if !players.contains(player) && inner.party_of.get(player) == Some(&party) {
				inner.party_of.remove(player);
			}
		}
		for player in &players {
			inner.party_of.insert(*player, party);
			if !previous.contains(player) && inner.voice_joined.contains_key(player) {
				inner.mark_voice_joined(*player);
			}
		}
		inner.rosters.insert(party, players);
		inner.leaders.insert(party, leader);
	}

	pub(super) async fn record_pick(&self, party: Uuid, pick: VoicePick) {
		self.inner.write().await.picks.insert(party, pick);
	}

	pub(super) async fn reject_voice(&self, player: Uuid) -> Option<ConnectionId> {
		let mut inner = self.inner.write().await;
		let state = inner
			.states
			.get_mut(&player)
			.filter(|state| state.voice.in_voice)?;
		state.voice.in_voice = false;
		state.voice.transport = None;
		inner.voice_joined.remove(&player);
		inner.voice_connections.remove(&player)
	}

	pub(super) async fn leader_of(&self, party: Uuid) -> Option<Uuid> {
		self.inner.read().await.leaders.get(&party).copied()
	}

	pub(super) async fn voice_order(&self, players: &[Uuid]) -> Vec<Uuid> {
		let inner = self.inner.read().await;
		let mut joined = players
			.iter()
			.filter_map(|player| Some((*inner.voice_joined.get(player)?, *player)))
			.collect::<Vec<_>>();
		joined.sort_unstable();
		joined.into_iter().map(|(_, player)| player).collect()
	}

	pub(in crate::api) async fn encounter_groups(
		&self,
	) -> Vec<Vec<(Uuid, Option<String>)>> {
		let inner = self.inner.read().await;
		inner
			.rosters
			.values()
			.map(|players| {
				players
					.iter()
					.map(|player| {
						let world = inner
							.states
							.get(player)
							.filter(|state| {
								state.location.kind == LocationKind::HostedWorld
							})
							.and_then(|state| state.location.key.clone());
						(*player, world)
					})
					.collect()
			})
			.collect()
	}

	pub(super) async fn forget_party(&self, party: Uuid) {
		let mut inner = self.inner.write().await;
		if let Some(players) = inner.rosters.remove(&party) {
			for player in players {
				if inner.party_of.get(&player) == Some(&party) {
					inner.party_of.remove(&player);
				}
			}
		}
		inner.leaders.remove(&party);
		inner.picks.remove(&party);
	}

	pub(super) async fn pick_changed(&self, party: Uuid, pick: &VoicePick) -> bool {
		self.inner.read().await.picks.get(&party) != Some(pick)
	}

	pub(super) async fn schedule_forward(
		&self,
		player: Uuid,
		interval: Duration,
	) -> Forward {
		let mut inner = self.inner.write().await;
		let now = Instant::now();
		match inner.forwarded_at.get(&player).copied() {
			Some(at) if now.duration_since(at) < interval => {
				if inner.flush_pending.insert(player) {
					Forward::After(interval - now.duration_since(at))
				} else {
					Forward::Pending
				}
			}
			_ => {
				inner.forwarded_at.insert(player, now);
				Forward::Now
			}
		}
	}

	pub(super) async fn finish_scheduled_forward(&self, player: Uuid) {
		let mut inner = self.inner.write().await;
		inner.flush_pending.remove(&player);
		inner.forwarded_at.insert(player, Instant::now());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn schedule_forward_coalesces_within_the_interval() {
		let runtime = PartyRuntime::new();
		let player = Uuid::new_v4();
		let interval = Duration::from_secs(60);

		assert!(matches!(
			runtime.schedule_forward(player, interval).await,
			Forward::Now
		));
		assert!(matches!(
			runtime.schedule_forward(player, interval).await,
			Forward::After(_)
		));
		assert!(matches!(
			runtime.schedule_forward(player, interval).await,
			Forward::Pending
		));

		runtime.finish_scheduled_forward(player).await;
		assert!(matches!(
			runtime.schedule_forward(player, interval).await,
			Forward::After(_)
		));
	}

	fn pick(provider: VoiceProviderId) -> VoicePick {
		VoicePick {
			provider,
			blocked: BTreeSet::new(),
		}
	}

	#[tokio::test]
	async fn syncing_the_roster_does_not_hide_a_pick_change() {
		let runtime = PartyRuntime::new();
		let party = Uuid::new_v4();
		let leader = Uuid::new_v4();
		let players = vec![leader, Uuid::new_v4()];

		runtime.sync_roster(party, leader, players.clone()).await;
		runtime
			.record_pick(party, pick(VoiceProviderId::EosRtc))
			.await;
		assert!(
			!runtime
				.pick_changed(party, &pick(VoiceProviderId::EosRtc))
				.await
		);

		runtime.sync_roster(party, leader, players).await;
		assert!(
			runtime
				.pick_changed(party, &pick(VoiceProviderId::EosP2p))
				.await
		);

		runtime
			.record_pick(party, pick(VoiceProviderId::EosP2p))
			.await;
		assert!(
			!runtime
				.pick_changed(party, &pick(VoiceProviderId::EosP2p))
				.await
		);
	}

	#[tokio::test]
	async fn a_party_never_sent_counts_as_changed() {
		let runtime = PartyRuntime::new();
		let party = Uuid::new_v4();
		let leader = Uuid::new_v4();
		runtime.sync_roster(party, leader, vec![leader]).await;
		assert!(
			runtime
				.pick_changed(party, &pick(VoiceProviderId::EosP2p))
				.await
		);
	}
}
