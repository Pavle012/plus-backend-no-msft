use std::{collections::HashSet, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use entities::{
	blocks, prelude::*, relationships, sea_orm_active_enums::PlayerStatus, user,
};
use sea_orm::{
	ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect, QueryTrait,
	Statement, sea_query::UnionType,
};
use tokio::{sync::Semaphore, time::sleep};
use tracing::warn;
use uuid::Uuid;

use crate::api::{
	ApiState,
	state::{ClientFeature, PresenceView},
	v0::websocket::{send_to_owners_with, structs::ClientBoundPacket},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresenceCause {
	Connected,
	Disconnected,
	Override,
}

pub(crate) async fn presence_changed(
	state: &ApiState,
	player: Uuid,
	cause: PresenceCause,
) {
	let presence = current_presence(state, player).await;
	let seen_at = Utc::now();
	if cause == PresenceCause::Connected {
		state
			.realtime
			.friend_presence
			.lock()
			.offline_timers
			.remove(&player);
	}
	if cause != PresenceCause::Disconnected || presence.status != PlayerStatus::Offline {
		announce(state, player, presence, seen_at, true).await;
		return;
	}

	let debounce = Duration::from_secs(state.settings.get().social.online_debounce_secs);
	let (timer, was_visible) = {
		let mut presence = state.realtime.friend_presence.lock();
		presence.timer_seq += 1;
		let timer = presence.timer_seq;
		presence.offline_timers.insert(player, timer);
		(timer, presence.announced.contains_key(&player))
	};
	if was_visible {
		record_last_seen(state, player, seen_at);
	}
	let state = state.clone();
	tokio::spawn(async move {
		sleep(debounce).await;
		{
			let mut presence = state.realtime.friend_presence.lock();
			if presence.offline_timers.get(&player) != Some(&timer) {
				return;
			}
			presence.offline_timers.remove(&player);
		}
		let presence = current_presence(&state, player).await;
		announce(&state, player, presence, seen_at, false).await;
		if !is_connected(&state, player).await {
			state
				.realtime
				.friend_presence
				.lock()
				.friends
				.remove(&player);
		}
	});
}

async fn is_connected(state: &ApiState, player: Uuid) -> bool {
	state
		.realtime
		.connections_by_owner
		.read()
		.await
		.contains_key(&player)
}

async fn current_presence(state: &ApiState, player: Uuid) -> PresenceView {
	let connected = is_connected(state, player).await;
	PresenceView::of(
		connected,
		state
			.realtime
			.player_runtime
			.read()
			.await
			.get(&player)
			.map(Box::as_ref),
	)
}

/// When everyone leaves at once, these queue here and not on the pool.
static LAST_SEEN_WRITES: Semaphore = Semaphore::const_new(4);

fn record_last_seen(state: &ApiState, player: Uuid, seen_at: DateTime<Utc>) {
	let database = state.database.clone();
	tokio::spawn(async move {
		let _permit = LAST_SEEN_WRITES.acquire().await;
		let statement = Statement::from_sql_and_values(
			database.get_database_backend(),
			"INSERT INTO player_last_seen (user_id, last_seen_at) SELECT id, $2 FROM \"user\" \
			 WHERE minecraft_uuid = $1 ON CONFLICT (user_id) DO UPDATE SET last_seen_at = \
			 EXCLUDED.last_seen_at",
			[player.into(), seen_at.into()],
		);
		if let Err(error) = database.execute(statement).await {
			warn!(%player, "Unable to record last seen: {error}");
		}
	});
}

async fn announce(
	state: &ApiState,
	player: Uuid,
	current: PresenceView,
	seen_at: DateTime<Utc>,
	record_offline: bool,
) {
	let grace = Duration::from_secs(state.settings.get().social.boot_grace_secs);
	let quiet = {
		let mut presence = state.realtime.friend_presence.lock();
		let last_status = presence
			.announced
			.get(&player)
			.map_or(PlayerStatus::Offline, |last| last.status);
		if presence.announced.get(&player) == Some(&current)
			|| (last_status == PlayerStatus::Offline
				&& current.status == PlayerStatus::Offline)
		{
			return;
		}
		if current.status == PlayerStatus::Offline {
			presence.announced.remove(&player);
			if record_offline {
				record_last_seen(state, player, seen_at);
			}
		} else {
			presence.announced.insert(player, current.clone());
		}
		last_status == PlayerStatus::Offline && presence.booted_at.elapsed() < grace
	};
	let PresenceView {
		status,
		custom_status,
		activity,
	} = current;

	let friends = match cached_friends(state, player).await {
		Ok(friends) => friends,
		Err(error) => {
			warn!(%player, "Unable to load friends to announce presence: {error}");
			return;
		}
	};

	let at = if status == PlayerStatus::Offline {
		seen_at
	} else {
		Utc::now()
	};
	send_to_owners_with(state, friends.iter(), ClientFeature::FriendPresence, || {
		ClientBoundPacket::FriendPresenceChanged {
			player,
			status,
			custom_status: custom_status.clone(),
			activity: activity.clone(),
			at,
			quiet,
		}
	})
	.await;
}

pub(crate) async fn cached_friends(
	state: &ApiState,
	player: Uuid,
) -> Result<Arc<HashSet<Uuid>>, DbErr> {
	let epoch = {
		let presence = state.realtime.friend_presence.lock();
		if let Some(friends) = presence.friends.get(&player) {
			return Ok(friends.clone());
		}
		presence.epoch
	};

	let friends = Arc::new(load_friends(&state.database, player).await?);
	let mut presence = state.realtime.friend_presence.lock();
	if presence.epoch == epoch {
		presence.friends.insert(player, friends.clone());
	}
	Ok(friends)
}

pub(crate) fn forget_friends(state: &ApiState, players: &[Uuid]) {
	let mut presence = state.realtime.friend_presence.lock();
	presence.epoch += 1;
	for player in players {
		presence.friends.remove(player);
	}
}

/// Friends without a block either way.
async fn load_friends(
	db: &impl ConnectionTrait,
	player: Uuid,
) -> Result<HashSet<Uuid>, DbErr> {
	let id = User::find()
		.select_only()
		.column(user::Column::Id)
		.filter(user::Column::MinecraftUuid.eq(player))
		.into_query();
	let friends = Relationships::find()
		.select_only()
		.column(relationships::Column::UserBId)
		.filter(relationships::Column::UserAId.in_subquery(id.clone()))
		.into_query()
		.union(
			UnionType::All,
			Relationships::find()
				.select_only()
				.column(relationships::Column::UserAId)
				.filter(relationships::Column::UserBId.in_subquery(id.clone()))
				.into_query(),
		)
		.to_owned();
	let blocked = Blocks::find()
		.select_only()
		.column(blocks::Column::BlockedId)
		.filter(blocks::Column::BlockerId.in_subquery(id.clone()))
		.into_query()
		.union(
			UnionType::All,
			Blocks::find()
				.select_only()
				.column(blocks::Column::BlockerId)
				.filter(blocks::Column::BlockedId.in_subquery(id))
				.into_query(),
		)
		.to_owned();

	Ok(User::find()
		.select_only()
		.column(user::Column::MinecraftUuid)
		.filter(user::Column::Id.in_subquery(friends))
		.filter(user::Column::Id.not_in_subquery(blocked))
		.into_tuple::<Uuid>()
		.all(db)
		.await?
		.into_iter()
		.collect())
}
