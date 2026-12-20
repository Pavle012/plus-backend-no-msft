use std::{
	collections::{HashMap, HashSet, hash_map::Entry},
	sync::PoisonError,
	time::{Duration, Instant as StdInstant},
};

use aide::{
	axum::{
		ApiRouter,
		routing::{delete_with, get_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	blocks, player_encounters,
	prelude::*,
	relationship_requests, relationships,
	sea_orm_active_enums::{
		EncounterContext, FriendRequestsFrom, GroupAddsFrom, RelationshipRequestStatus,
	},
	user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::Set,
	ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
	QuerySelect, Statement,
	sea_query::{Expr, OnConflict, extension::postgres::PgFunc},
};
use serde::{Deserialize, Serialize};
use tokio::{
	task::spawn_blocking,
	time::{Instant, MissedTickBehavior, interval, interval_at},
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		state::{EncounterTracker, PairAccrual},
		v0::{
			account::AuthenticatedPlayer,
			social::{
				SocialApiError, friend_ids,
				settings::{SocialSettingsView, load_social_settings, load_social_settings_for},
			},
			websocket::outbound::Subscriptions,
		},
	},
	utils::pagination::{Cursor, CursorPage, Page},
};

const TICK: Duration = Duration::from_secs(60);
/// Pairs recorded with one insert.
const RECORD_BATCH: usize = 1000;
const SWEEP: Duration = Duration::from_secs(24 * 60 * 60);
const FIRST_SWEEP: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Relationship {
	None,
	Friend,
	RequestSent,
	RequestReceived,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RecentPlayer {
	player: Uuid,
	last_at: DateTime<FixedOffset>,
	context: EncounterContext,
	relationship: Relationship,
	accepts_friend_requests: bool,
	accepts_group_adds: bool,
	group_adds_from: Option<GroupAddsFrom>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RecentQuery {
	#[schemars(with = "Option<String>")]
	cursor: Option<Cursor>,
	limit: Option<u64>,
	#[serde(default)]
	include_friends: bool,
}

fn ordered(a: Uuid, b: Uuid) -> (Uuid, Uuid) {
	if a <= b { (a, b) } else { (b, a) }
}

fn context_rank(context: EncounterContext) -> u8 {
	match context {
		EncounterContext::Nearby => 0,
		EncounterContext::Party => 1,
		EncounterContext::HostedWorld => 2,
	}
}

type Pair = (Uuid, Uuid);
type Group = Vec<(Uuid, Option<String>)>;

fn nearby(watched: Vec<(Uuid, Subscriptions)>) -> HashMap<Pair, EncounterContext> {
	let mut watching = HashMap::<Uuid, Vec<Subscriptions>>::with_capacity(watched.len());
	for (owner, subscriptions) in watched {
		watching.entry(owner).or_default().push(subscriptions);
	}
	let mut pairs = HashMap::new();
	for (player, sets) in &watching {
		for set in sets {
			let others = set
				.lock()
				.iter()
				.copied()
				.filter(|other| player < other)
				.collect::<Vec<_>>();
			for other in others {
				let mutual = watching
					.get(&other)
					.is_some_and(|theirs| theirs.iter().any(|set| set.lock().contains(player)));
				if mutual {
					pairs.insert((*player, other), EncounterContext::Nearby);
				}
			}
		}
	}
	pairs
}

fn together(
	watched: Vec<(Uuid, Subscriptions)>,
	groups: Vec<Group>,
	online: &HashSet<Uuid>,
) -> HashMap<Pair, EncounterContext> {
	let mut pairs = nearby(watched);
	for group in groups {
		let members = group
			.into_iter()
			.filter(|(player, _)| online.contains(player))
			.collect::<Vec<_>>();
		for (index, (a, a_world)) in members.iter().enumerate() {
			for (b, b_world) in &members[index + 1..] {
				let context = match (a_world, b_world) {
					(Some(a_world), Some(b_world)) if a_world == b_world => {
						EncounterContext::HostedWorld
					}
					_ => EncounterContext::Party,
				};
				let slot = pairs.entry(ordered(*a, *b)).or_insert(context);
				if context_rank(context) > context_rank(*slot) {
					*slot = context;
				}
			}
		}
	}
	pairs
}

/// Pairs that have now been together for `threshold`. Time apart counts back
/// down, so pairs that moved on are forgotten.
fn accrue(
	tracker: &mut EncounterTracker,
	together: HashMap<Pair, EncounterContext>,
	online: &HashSet<Uuid>,
	now: StdInstant,
	threshold: Duration,
) -> Vec<(Pair, EncounterContext)> {
	let elapsed = tracker
		.last_tick
		.map_or(TICK, |last| now.duration_since(last))
		.min(TICK * 2);
	tracker.last_tick = Some(now);
	tracker.pairs.retain(|pair, accrual| {
		if !online.contains(&pair.0) || !online.contains(&pair.1) {
			return false;
		}
		if !accrual.recorded && !together.contains_key(pair) {
			accrual.together = accrual.together.saturating_sub(elapsed);
			return !accrual.together.is_zero();
		}
		true
	});

	let mut reached = Vec::new();
	for (pair, context) in together {
		match tracker.pairs.entry(pair) {
			Entry::Vacant(entry) => {
				entry.insert(PairAccrual::default());
			}
			Entry::Occupied(mut entry) => {
				let accrual = entry.get_mut();
				accrual.together += elapsed;
				// Ticks drift, and one a moment early should still count.
				if !accrual.recorded && accrual.together + TICK / 2 >= threshold {
					reached.push((pair, context));
				}
			}
		}
	}
	reached
}

async fn tick(state: &ApiState) {
	let settings = state.settings.get();
	let tracker = state.realtime.encounters.clone();
	if !settings.social.encounters_enabled {
		let mut tracker = tracker.lock().unwrap_or_else(PoisonError::into_inner);
		tracker.pairs.clear();
		tracker.last_tick = None;
		return;
	}
	let threshold = Duration::from_secs(settings.social.encounter_threshold_secs);
	let (watched, online) = {
		let connections = state.realtime.connections.read().await;
		let watched = connections
			.values()
			.filter(|connection| connection.acts_as_owner())
			.map(|connection| (connection.owner, connection.subscriptions.clone()))
			.collect::<Vec<_>>();
		let online = connections
			.values()
			.map(|connection| connection.owner)
			.collect::<HashSet<_>>();
		(watched, online)
	};
	let groups = state.party.encounter_groups().await;

	let reached = spawn_blocking(move || {
		let together = together(watched, groups, &online);
		let mut tracker = tracker.lock().unwrap_or_else(PoisonError::into_inner);
		accrue(&mut tracker, together, &online, StdInstant::now(), threshold)
	})
	.await
	.unwrap_or_default();

	for batch in reached.chunks(RECORD_BATCH) {
		let recorded = record(&state.database, batch).await.unwrap_or_else(|error| {
			warn!("Unable to record encounters: {error}");
			HashSet::new()
		});
		let mut tracker = state
			.realtime
			.encounters
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		for (pair, _) in batch {
			if let Some(accrual) = tracker.pairs.get_mut(pair) {
				if recorded.contains(pair) {
					accrual.recorded = true;
				} else {
					accrual.together = Duration::ZERO;
				}
			}
		}
	}
}

async fn record(
	db: &impl ConnectionTrait,
	pairs: &[((Uuid, Uuid), EncounterContext)],
) -> Result<HashSet<(Uuid, Uuid)>, DbErr> {
	let players = pairs
		.iter()
		.flat_map(|((a, b), _)| [*a, *b])
		.collect::<HashSet<_>>();
	let ids = User::find()
		.select_only()
		.column(user::Column::MinecraftUuid)
		.column(user::Column::Id)
		.filter(
			user::Column::MinecraftUuid
				.into_expr()
				.eq(PgFunc::any(players.into_iter().collect::<Vec<_>>())),
		)
		.filter(user::Column::Blacklisted.eq(false))
		.into_tuple::<(Uuid, i32)>()
		.all(db)
		.await?
		.into_iter()
		.collect::<HashMap<_, _>>();
	let all_ids = ids.values().copied().collect::<Vec<_>>();

	let blocked = Blocks::find()
		.filter(
			blocks::Column::BlockerId
				.into_expr()
				.eq(PgFunc::any(all_ids.clone())),
		)
		.filter(
			blocks::Column::BlockedId
				.into_expr()
				.eq(PgFunc::any(all_ids.clone())),
		)
		.all(db)
		.await?
		.into_iter()
		.map(|block| (block.blocker_id, block.blocked_id))
		.collect::<HashSet<_>>();
	let settings = load_social_settings_for(db, all_ids).await?;
	let records = |id: i32| {
		settings
			.get(&id)
			.is_none_or(|settings| settings.record_encounters)
	};

	let now: DateTime<FixedOffset> = Utc::now().into();
	let mut recorded = HashSet::new();
	let mut rows = Vec::new();
	for ((a, b), context) in pairs {
		let (Some(&a_id), Some(&b_id)) = (ids.get(a), ids.get(b)) else {
			continue;
		};
		if blocked.contains(&(a_id, b_id))
			|| blocked.contains(&(b_id, a_id))
			|| !records(a_id)
			|| !records(b_id)
			|| !recorded.insert((*a, *b))
		{
			continue;
		}
		rows.extend([(a_id, b_id), (b_id, a_id)].map(|(user_id, other_id)| {
			player_encounters::ActiveModel {
				user_id: Set(user_id),
				other_id: Set(other_id),
				first_at: Set(now),
				last_at: Set(now),
				count: Set(1),
				context: Set(*context),
			}
		}));
	}
	if rows.is_empty() {
		return Ok(recorded);
	}

	PlayerEncounters::insert_many(rows)
		.on_conflict(
			OnConflict::columns([
				player_encounters::Column::UserId,
				player_encounters::Column::OtherId,
			])
			.update_columns([
				player_encounters::Column::LastAt,
				player_encounters::Column::Context,
			])
			.value(
				player_encounters::Column::Count,
				Expr::cust("player_encounters.count + 1"),
			)
			.to_owned(),
		)
		.exec_without_returning(db)
		.await?;
	Ok(recorded)
}

pub(super) fn forget_accrual(state: &ApiState, player: Uuid) {
	state
		.realtime
		.encounters
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.pairs
		.retain(|(a, b), _| *a != player && *b != player);
}

pub(in crate::api) fn spawn_encounter_tracker(state: ApiState) {
	let ticker = state.clone();
	tokio::spawn(async move {
		let mut interval = interval(TICK);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			tick(&ticker).await;
		}
	});
	tokio::spawn(async move {
		let mut interval = interval_at(Instant::now() + FIRST_SWEEP, SWEEP);
		loop {
			interval.tick().await;
			if let Err(error) = sweep(&state).await {
				warn!("Unable to prune old encounters: {error}");
			}
		}
	});
}

async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	let social = &state.settings.get().social;
	let retention = TimeDelta::seconds(
		i64::try_from(social.encounter_retention_secs).unwrap_or(i64::MAX),
	);
	let cutoff: DateTime<FixedOffset> = (Utc::now() - retention).into();
	let kept = i64::try_from(social.encounters_kept).unwrap_or(i64::MAX);
	let result = state
		.database
		.execute(Statement::from_sql_and_values(
			state.database.get_database_backend(),
			"DELETE FROM player_encounters AS encounter USING ( \
			     SELECT user_id, other_id, row_number() OVER \
			         (PARTITION BY user_id ORDER BY last_at DESC) AS rank \
			     FROM player_encounters \
			 ) AS ranked \
			 WHERE encounter.user_id = ranked.user_id \
			   AND encounter.other_id = ranked.other_id \
			   AND ranked.rank > $1 AND encounter.last_at < $2",
			[kept.into(), cutoff.into()],
		))
		.await?;
	if result.rows_affected() > 0 {
		info!(rows = result.rows_affected(), "Pruned old encounters");
	}
	Ok(())
}

fn recent_doc(op: TransformOperation) -> TransformOperation {
	op.id("listRecentPlayers")
		.summary("List players you recently played with")
		.description(
			"Newest first. Current friends are left out unless `include_friends=true`. \
			 Empty while the caller's `record_encounters` setting is off. Players who \
			 turned it off, banned players and blocks either way are never listed. \
			 `accepts_group_adds` says whether the caller may add the player to a group \
			 chat; when not, `group_adds_from` is the player's setting that rules it \
			 out.",
		)
		.tag("social")
}

fn forget_doc(op: TransformOperation) -> TransformOperation {
	op.id("removeRecentPlayer")
		.summary("Remove a player from your recently played list")
		.description("Only changes the caller's list. A later encounter adds them back.")
		.tag("social")
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/recent", get_with(self::recent, self::recent_doc))
		.api_route(
			"/recent/{player}",
			delete_with(self::forget, self::forget_doc),
		)
}

async fn relationships_with(
	db: &impl ConnectionTrait,
	player_id: i32,
	others: &[i32],
) -> Result<HashMap<i32, Relationship>, DbErr> {
	let mut relationships = HashMap::new();
	for request in RelationshipRequests::find()
		.filter(
			relationship_requests::Column::Status.eq(RelationshipRequestStatus::Pending),
		)
		.filter(
			Condition::any()
				.add(relationship_requests::Column::SenderId.eq(player_id).and(
					relationship_requests::Column::RecipientId.is_in(others.to_vec()),
				))
				.add(
					relationship_requests::Column::RecipientId
						.eq(player_id)
						.and(
							relationship_requests::Column::SenderId
								.is_in(others.to_vec()),
						),
				),
		)
		.all(db)
		.await?
	{
		if request.sender_id == player_id {
			relationships.insert(request.recipient_id, Relationship::RequestSent);
		} else {
			relationships.insert(request.sender_id, Relationship::RequestReceived);
		}
	}
	Ok(relationships)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn recent(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Query(query): Query<RecentQuery>,
) -> Result<Json<CursorPage<RecentPlayer>>, SocialApiError> {
	let db = &state.database;
	if let Some(wait) = state.profile_view_limit.check(player.id).await {
		return Err(SocialApiError::RateLimited {
			message: "You're refreshing this list too quickly. Try again in a moment."
				.to_owned(),
			retry_after: wait,
		});
	}
	if !load_social_settings(db, player.id).await?.record_encounters {
		return Ok(Json(CursorPage {
			items: Vec::new(),
			cursor: None,
		}));
	}

	let friends = friend_ids(db, player.id).await?;
	let blocked = Blocks::find()
		.filter(
			Condition::any()
				.add(blocks::Column::BlockerId.eq(player.id))
				.add(blocks::Column::BlockedId.eq(player.id)),
		)
		.all(db)
		.await?
		.into_iter()
		.flat_map(|block| [block.blocker_id, block.blocked_id])
		.filter(|id| *id != player.id)
		.collect::<HashSet<_>>();

	let page = Page::new(query.cursor, query.limit);
	let wanted = usize::try_from(page.fetch_limit()).unwrap_or(usize::MAX);
	let mut select = PlayerEncounters::find()
		.filter(player_encounters::Column::UserId.eq(player.id))
		.order_by_desc(player_encounters::Column::LastAt)
		.order_by_desc(player_encounters::Column::OtherId);
	if let Some(cursor) = page.cursor {
		let at: DateTime<FixedOffset> = DateTime::from_timestamp_micros(cursor.rank)
			.unwrap_or_default()
			.into();
		select = select.filter(
			Condition::any()
				.add(player_encounters::Column::LastAt.lt(at))
				.add(
					player_encounters::Column::LastAt
						.eq(at)
						.and(player_encounters::Column::OtherId.lt(cursor.id)),
				),
		);
	}

	let mut kept = Vec::new();
	let mut offset = 0;
	let batch = 200;
	while kept.len() < wanted {
		let rows = select.clone().offset(offset).limit(batch).all(db).await?;
		let exhausted = rows.len() < usize::try_from(batch).unwrap_or(usize::MAX);
		offset += batch;

		let ids = rows.iter().map(|row| row.other_id).collect::<Vec<_>>();
		let users = User::find()
			.filter(user::Column::Id.is_in(ids.clone()))
			.filter(user::Column::Blacklisted.eq(false))
			.all(db)
			.await?
			.into_iter()
			.map(|user| (user.id, user.minecraft_uuid))
			.collect::<HashMap<_, _>>();
		let settings = load_social_settings_for(db, ids).await?;
		kept.extend(rows.into_iter().filter_map(|row| {
			let uuid = *users.get(&row.other_id)?;
			let records = settings
				.get(&row.other_id)
				.is_none_or(|settings| settings.record_encounters);
			let visible = records
				&& !blocked.contains(&row.other_id)
				&& (query.include_friends || !friends.contains(&row.other_id));
			visible.then_some((row, uuid))
		}));
		if exhausted {
			break;
		}
	}

	let cursor = (kept.len() >= wanted)
		.then(|| {
			kept.truncate(wanted - 1);
			kept.last().map(|(row, _)| {
				Cursor {
					rank: row.last_at.timestamp_micros(),
					id: row.other_id,
				}
				.to_string()
			})
		})
		.flatten();

	let others = kept.iter().map(|(row, _)| row.other_id).collect::<Vec<_>>();
	let requests = relationships_with(db, player.id, &others).await?;
	let settings = load_social_settings_for(db, others.iter().copied()).await?;
	let accepting = accepting_requests(db, &friends, &others, &settings).await?;
	let group_adds = accepting_group_adds(db, &friends, &others, &settings).await?;
	let items = kept
		.into_iter()
		.map(|(row, uuid)| RecentPlayer {
			player: uuid,
			last_at: row.last_at,
			context: row.context,
			relationship: if friends.contains(&row.other_id) {
				Relationship::Friend
			} else {
				requests
					.get(&row.other_id)
					.copied()
					.unwrap_or(Relationship::None)
			},
			accepts_friend_requests: !friends.contains(&row.other_id)
				&& accepting.contains(&row.other_id),
			accepts_group_adds: group_adds.contains(&row.other_id),
			group_adds_from: (!group_adds.contains(&row.other_id)).then(|| {
				settings
					.get(&row.other_id)
					.copied()
					.unwrap_or_default()
					.group_adds_from
			}),
		})
		.collect();

	Ok(Json(CursorPage { items, cursor }))
}

async fn accepting_group_adds(
	db: &impl ConnectionTrait,
	viewer_friends: &HashSet<i32>,
	others: &[i32],
	settings: &HashMap<i32, SocialSettingsView>,
) -> Result<HashSet<i32>, DbErr> {
	let mut accepting = HashSet::new();
	let mut friends_of_friends = Vec::new();
	for other in others {
		let setting = settings
			.get(other)
			.copied()
			.unwrap_or_default()
			.group_adds_from;
		match setting {
			GroupAddsFrom::Nobody => {}
			_ if viewer_friends.contains(other) => {
				accepting.insert(*other);
			}
			GroupAddsFrom::Friends => {}
			GroupAddsFrom::FriendsOfFriends => friends_of_friends.push(*other),
		}
	}
	accepting.extend(with_mutual_friend(db, viewer_friends, &friends_of_friends).await?);
	Ok(accepting)
}

async fn with_mutual_friend(
	db: &impl ConnectionTrait,
	viewer_friends: &HashSet<i32>,
	candidates: &[i32],
) -> Result<HashSet<i32>, DbErr> {
	let mut found = HashSet::new();
	if candidates.is_empty() || viewer_friends.is_empty() {
		return Ok(found);
	}
	let viewer_friends_list = viewer_friends.iter().copied().collect::<Vec<_>>();
	let rows = Relationships::find()
		.filter(
			Condition::any()
				.add(
					relationships::Column::UserAId
						.is_in(candidates.to_vec())
						.and(
							relationships::Column::UserBId
								.is_in(viewer_friends_list.clone()),
						),
				)
				.add(
					relationships::Column::UserBId
						.is_in(candidates.to_vec())
						.and(relationships::Column::UserAId.is_in(viewer_friends_list)),
				),
		)
		.all(db)
		.await?;
	for row in rows {
		for (target, friend) in [
			(row.user_a_id, row.user_b_id),
			(row.user_b_id, row.user_a_id),
		] {
			if candidates.contains(&target) && viewer_friends.contains(&friend) {
				found.insert(target);
			}
		}
	}
	Ok(found)
}

async fn accepting_requests(
	db: &impl ConnectionTrait,
	viewer_friends: &HashSet<i32>,
	others: &[i32],
	settings: &HashMap<i32, SocialSettingsView>,
) -> Result<HashSet<i32>, DbErr> {
	let mut accepting = HashSet::new();
	let mut friends_of_friends = Vec::new();
	for other in others {
		match settings
			.get(other)
			.map_or(FriendRequestsFrom::Everyone, |settings| {
				settings.friend_requests_from
			}) {
			FriendRequestsFrom::Everyone => {
				accepting.insert(*other);
			}
			FriendRequestsFrom::Nobody => {}
			FriendRequestsFrom::FriendsOfFriends => friends_of_friends.push(*other),
		}
	}
	accepting.extend(with_mutual_friend(db, viewer_friends, &friends_of_friends).await?);
	Ok(accepting)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn forget(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Path(other): Path<Uuid>,
) -> Result<StatusCode, SocialApiError> {
	if let Some(wait) = state.social_settings_limit.check(player.id).await {
		return Err(SocialApiError::RateLimited {
			message: "You're changing this list too quickly. Try again in a moment."
				.to_owned(),
			retry_after: wait,
		});
	}
	let Some(other_id) = User::find()
		.select_only()
		.column(user::Column::Id)
		.filter(user::Column::MinecraftUuid.eq(other))
		.into_tuple::<i32>()
		.one(&state.database)
		.await?
	else {
		return Ok(StatusCode::NO_CONTENT);
	};
	PlayerEncounters::delete_many()
		.filter(player_encounters::Column::UserId.eq(player.id))
		.filter(player_encounters::Column::OtherId.eq(other_id))
		.exec(&state.database)
		.await?;
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_encounter_takes_time_together_and_counts_once() {
		let [a, b] = [1, 2].map(Uuid::from_u128);
		let pair = (a, b);
		let online = HashSet::from([a, b]);
		let mut tracker = EncounterTracker::default();
		let start = StdInstant::now();
		let tick = |tracker: &mut EncounterTracker, minute: u32, mutual: bool| {
			let theirs = if mutual { vec![a] } else { Vec::new() };
			let watched = vec![(a, [b].into_iter().collect()), (b, theirs.into_iter().collect())];
			let together = together(watched, Vec::new(), &online);
			accrue(tracker, together, &online, start + TICK * minute, TICK * 3)
		};
		for (minute, mutual, reached) in [
			(0, true, false),
			(1, true, false),
			(2, true, false),
			(3, false, false),
			(4, true, false),
			(5, true, true),
		] {
			let found = tick(&mut tracker, minute, mutual);
			assert_eq!(found == [(pair, EncounterContext::Nearby)], reached, "minute {minute}");
		}
		let mut strangers = EncounterTracker::default();
		tick(&mut strangers, 0, true);
		tick(&mut strangers, 1, false);
		assert!(strangers.pairs.is_empty());

		tracker.pairs.get_mut(&pair).unwrap().recorded = true;
		assert!(tick(&mut tracker, 6, false).is_empty());
		assert!(tick(&mut tracker, 7, true).is_empty());
	}
}
