use std::{
	collections::{BTreeSet, HashMap, HashSet},
	sync::Arc,
	time::{Duration, Instant},
};

use tokio::sync::{OwnedMutexGuard, RwLock};
use uuid::Uuid;

use super::{
	join::SharedJoinRequests,
	models::{LocationKind, MemberState, VoiceProviderId},
	play::ActivePlays,
};
use crate::api::state::{ConnectionId, PlayerLocks};

#[derive(Debug, Clone)]
pub(in crate::api) struct PartyRuntime {
	inner: Arc<RwLock<Inner>>,
	mutations: PlayerLocks,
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
	partyless: HashSet<Uuid>,
	joining: HashSet<Uuid>,
	joins: u64,
	unsent: HashSet<Uuid>,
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

	fn live_members(&self, players: &[Uuid]) -> LiveMembers {
		let mut joined = players
			.iter()
			.filter_map(|player| Some((*self.voice_joined.get(player)?, *player)))
			.collect::<Vec<_>>();
		joined.sort_unstable();
		LiveMembers {
			states: players
				.iter()
				.filter_map(|player| Some((*player, self.states.get(player)?.clone())))
				.collect(),
			voice_order: joined.into_iter().map(|(_, player)| player).collect(),
		}
	}
}

pub(super) struct LiveMembers {
	pub(super) states: HashMap<Uuid, MemberState>,
	pub(super) voice_order: Vec<Uuid>,
}

pub(super) struct LiveParty {
	pub(super) roster: Vec<Uuid>,
	pub(super) leader: Option<Uuid>,
	pub(super) members: LiveMembers,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Membership {
	Party(Uuid),
	NoParty,
	Unknown { joins: u64 },
}

pub(super) struct StateUpdate {
	pub(super) voice_moved: Option<bool>,
	pub(super) unsent: bool,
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
			mutations: PlayerLocks::default(),
			booted_at: Instant::now(),
			plays: ActivePlays::default(),
			joins: SharedJoinRequests::default(),
		}
	}

	/// Locks players and parties by id, always in the same order.
	pub(super) async fn lock(&self, ids: BTreeSet<Uuid>) -> Vec<OwnedMutexGuard<()>> {
		let mut guards = Vec::with_capacity(ids.len());
		for id in ids {
			guards.push(self.mutations.lock(id).await);
		}
		guards
	}

	pub(super) async fn live_members(&self, players: &[Uuid]) -> LiveMembers {
		self.inner.read().await.live_members(players)
	}

	pub(super) async fn live_party(&self, party: Uuid) -> Option<LiveParty> {
		let inner = self.inner.read().await;
		let roster = inner.rosters.get(&party)?.clone();
		Some(LiveParty {
			leader: inner.leaders.get(&party).copied(),
			members: inner.live_members(&roster),
			roster,
		})
	}

	pub(super) async fn membership(&self, player: Uuid) -> Membership {
		let inner = self.inner.read().await;
		match inner.party_of.get(&player) {
			Some(party) => Membership::Party(*party),
			None if inner.partyless.contains(&player) => Membership::NoParty,
			None => Membership::Unknown { joins: inner.joins },
		}
	}

	/// `joins` has to be read before the query, so that a join it missed shows.
	pub(super) async fn remember_no_party(&self, player: Uuid, joins: u64) {
		let mut inner = self.inner.write().await;
		if inner.joins == joins && !inner.joining.contains(&player) {
			inner.partyless.insert(player);
		}
	}

	pub(super) async fn forget_no_party(&self, player: Uuid) {
		self.inner.write().await.partyless.remove(&player);
	}

	pub(super) async fn start_join(&self, player: Uuid) {
		let mut inner = self.inner.write().await;
		inner.joining.insert(player);
		inner.partyless.remove(&player);
	}

	pub(super) async fn finish_join(&self, player: Uuid) {
		let mut inner = self.inner.write().await;
		inner.joining.remove(&player);
		inner.joins += 1;
	}

	pub(super) async fn set_state(
		&self,
		player: Uuid,
		connection: ConnectionId,
		mut state: MemberState,
	) -> StateUpdate {
		let mut inner = self.inner.write().await;
		let holder = inner.voice_connections.get(&player).copied();
		let mut voice_moved = None;
		if state.voice.in_voice {
			if holder != Some(connection) {
				voice_moved = Some(true);
			}
			inner.voice_connections.insert(player, connection);
		} else if holder == Some(connection) {
			inner.voice_connections.remove(&player);
			voice_moved = Some(false);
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
		if inner.states.get(&player) != Some(&state) {
			inner.states.insert(player, state);
			inner.unsent.insert(player);
		}
		StateUpdate {
			voice_moved,
			unsent: inner.unsent.contains(&player),
		}
	}

	pub(super) async fn mark_unsent(&self, player: Uuid) {
		let mut inner = self.inner.write().await;
		if inner.states.contains_key(&player) {
			inner.unsent.insert(player);
		}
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
			inner.unsent.insert(player);
		}
		true
	}

	pub(super) async fn went_offline(&self, player: Uuid, in_party: bool) {
		let mut inner = self.inner.write().await;
		inner.states.remove(&player);
		inner.unsent.remove(&player);
		inner.partyless.remove(&player);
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

	pub(super) async fn may_be_in_party(&self, player: Uuid) -> bool {
		let inner = self.inner.read().await;
		inner.party_of.contains_key(&player) || inner.last_seen.contains_key(&player)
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
			inner.partyless.remove(player);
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
		inner.unsent.insert(player);
		inner.voice_joined.remove(&player);
		inner.voice_connections.remove(&player)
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
		inner.unsent.remove(&player);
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

	pub(super) async fn finish_scheduled_forward(&self, player: Uuid) -> Option<Uuid> {
		let mut inner = self.inner.write().await;
		inner.flush_pending.remove(&player);
		if let Some(at) = inner.forwarded_at.get_mut(&player) {
			*at = Instant::now();
		}
		let party = inner.party_of.get(&player).copied();
		if party.is_none() && inner.states.contains_key(&player) {
			inner.unsent.insert(player);
		}
		party
	}
}

#[cfg(test)]
mod tests {
	use futures::future::join_all;
	use tokio::{task::yield_now, time::timeout};

	use super::*;
	use crate::api::v1::party::models::{MemberLocation, MemberVoice};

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

	#[tokio::test]
	async fn only_operations_that_share_a_party_wait_for_each_other() {
		let runtime = PartyRuntime::new();
		let [alice, bob, first, second] = [4, 1, 3, 2].map(Uuid::from_u128);
		let held = runtime.lock(BTreeSet::from([alice, first])).await;
		let elsewhere = runtime.lock(BTreeSet::from([bob, second]));
		drop(timeout(Duration::from_secs(1), elsewhere).await.unwrap());
		let moving = runtime.lock(BTreeSet::from([bob, second, first]));
		assert!(timeout(Duration::from_millis(10), moving).await.is_err());
		drop(held);

		let swaps = (0..1000).map(|turn| {
			let runtime = runtime.clone();
			tokio::spawn(async move {
				let player = if turn % 2 == 0 { alice } else { bob };
				let _guards = runtime.lock(BTreeSet::from([player, first, second])).await;
				yield_now().await;
			})
		});
		timeout(Duration::from_secs(10), join_all(swaps)).await.unwrap();
	}

	async fn joins_before_query(runtime: &PartyRuntime, player: Uuid) -> u64 {
		match runtime.membership(player).await {
			Membership::Unknown { joins } => joins,
			known => panic!("the membership is already known: {known:?}"),
		}
	}

	#[tokio::test]
	async fn no_party_is_remembered_until_a_join_or_going_offline() {
		let runtime = PartyRuntime::new();
		let player = Uuid::new_v4();

		let joins = joins_before_query(&runtime, player).await;
		runtime.remember_no_party(player, joins).await;
		assert_eq!(runtime.membership(player).await, Membership::NoParty);

		runtime.went_offline(player, false).await;
		let joins = joins_before_query(&runtime, player).await;
		runtime.remember_no_party(player, joins).await;
		runtime.start_join(player).await;
		joins_before_query(&runtime, player).await;
		runtime.finish_join(player).await;
		joins_before_query(&runtime, player).await;
	}

	#[tokio::test]
	async fn a_lookup_that_overlaps_a_join_is_not_remembered() {
		let runtime = PartyRuntime::new();
		let player = Uuid::new_v4();

		let before = joins_before_query(&runtime, player).await;
		runtime.start_join(player).await;
		runtime.remember_no_party(player, before).await;
		let during = joins_before_query(&runtime, player).await;
		runtime.finish_join(player).await;
		runtime.remember_no_party(player, before).await;
		runtime.remember_no_party(player, during).await;
		joins_before_query(&runtime, player).await;
	}

	#[tokio::test]
	async fn an_unfinished_join_keeps_no_party_out() {
		let runtime = PartyRuntime::new();
		let player = Uuid::new_v4();

		runtime.start_join(player).await;
		runtime.went_offline(player, false).await;
		let joins = joins_before_query(&runtime, player).await;
		runtime.remember_no_party(player, joins).await;
		joins_before_query(&runtime, player).await;
	}

	#[tokio::test]
	async fn a_synced_roster_overrides_no_party() {
		let runtime = PartyRuntime::new();
		let player = Uuid::new_v4();
		let party = Uuid::new_v4();

		let joins = joins_before_query(&runtime, player).await;
		runtime.remember_no_party(player, joins).await;
		runtime.sync_roster(party, player, vec![player]).await;
		assert_eq!(runtime.membership(player).await, Membership::Party(party));
		runtime.forget_party(party).await;
		joins_before_query(&runtime, player).await;
	}

	fn in_world(key: &str) -> MemberState {
		MemberState {
			location: MemberLocation {
				kind: LocationKind::HostedWorld,
				key: Some(key.to_string()),
				display: None,
			},
			voice: MemberVoice::default(),
			svc_connected: false,
			scene: None,
		}
	}

	#[tokio::test]
	async fn an_unchanged_state_is_sent_once() {
		let runtime = PartyRuntime::new();
		let player = Uuid::new_v4();
		let connection = Uuid::new_v4();
		let interval = Duration::from_secs(60);

		assert!(runtime.set_state(player, connection, in_world("a")).await.unsent);
		assert!(
			runtime.set_state(player, connection, in_world("a")).await.unsent,
			"a state that never reached the party is still to be sent"
		);

		runtime.schedule_forward(player, interval).await;
		assert!(!runtime.set_state(player, connection, in_world("a")).await.unsent);
		assert!(runtime.set_state(player, connection, in_world("b")).await.unsent);

		runtime.schedule_forward(player, interval).await;
		runtime.mark_unsent(player).await;
		assert!(runtime.set_state(player, connection, in_world("b")).await.unsent);

		runtime.went_offline(player, false).await;
		assert!(runtime.set_state(player, connection, in_world("b")).await.unsent);
	}

	#[tokio::test]
	async fn an_unchanged_state_still_moves_the_voice_connection() {
		let runtime = PartyRuntime::new();
		let player = Uuid::new_v4();
		let mut state = in_world("a");
		state.voice.in_voice = true;

		runtime
			.set_state(player, Uuid::new_v4(), state.clone())
			.await;
		runtime
			.schedule_forward(player, Duration::from_secs(60))
			.await;
		let update = runtime.set_state(player, Uuid::new_v4(), state).await;
		assert_eq!(update.voice_moved, Some(true));
		assert!(!update.unsent);
	}

	#[tokio::test]
	async fn a_late_flush_leaves_nothing_behind_for_an_offline_player() {
		let runtime = PartyRuntime::new();
		let player = Uuid::new_v4();
		let interval = Duration::from_secs(60);

		runtime.schedule_forward(player, interval).await;
		runtime.schedule_forward(player, interval).await;
		runtime.went_offline(player, true).await;
		runtime.finish_scheduled_forward(player).await;

		let inner = runtime.inner.read().await;
		assert!(inner.forwarded_at.is_empty());
		assert!(inner.flush_pending.is_empty());
		assert!(inner.unsent.is_empty());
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
