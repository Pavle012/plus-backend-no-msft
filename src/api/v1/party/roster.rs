use std::{
	collections::{BTreeSet, HashMap, HashSet},
	mem,
	time::Duration,
};

use chrono::Utc;
use entities::{
	group_members, groups, parties, party_members,
	prelude::*,
	sea_orm_active_enums::{
		GroupKind, GroupMemberRole, PartyInvitePolicy, PartyVoiceMode,
	},
	user,
};
use sea_orm::{
	ActiveValue, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
	PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
	sea_query::{Expr, OnConflict, extension::postgres::PgFunc},
};
use tokio::sync::{OwnedMutexGuard, Semaphore};
use tracing::warn;
use uuid::Uuid;

use super::{
	PartyError, invites, join,
	live::{Forward, LiveMembers, LiveParty, Membership, VoicePick},
	models::{
		MemberState, Party, PartyLeftReason, PartyMember, PartySettings, PartyVoice,
		PlayEndReason, VoiceProviderId,
	},
	play,
};
use crate::api::{
	ApiState,
	eos::spawn_with_retries,
	state::ConnectionId,
	v0::websocket::{
		send_to_other_connections, send_to_owner, structs::ClientBoundPacket,
	},
};

pub(super) const MAX_PARTY_SIZE: usize = 8;
const OFFLINE_GRACE: Duration = Duration::from_secs(5 * 60);
const STATE_FORWARD_INTERVAL: Duration = Duration::from_millis(250);
/// When everyone leaves at once, their parties empty a few at a time.
static EXPIRIES: Semaphore = Semaphore::const_new(4);

pub(super) type Member = (party_members::Model, user::Model);

pub(super) fn room_name(party: Uuid) -> String {
	format!("p{}", party.simple())
}

pub(super) async fn find_user(
	state: &ApiState,
	player: Uuid,
) -> Result<Option<user::Model>, DbErr> {
	User::find()
		.filter(user::Column::MinecraftUuid.eq(player))
		.one(&state.database)
		.await
}

pub(super) async fn uuids_of(
	state: &ApiState,
	ids: impl IntoIterator<Item = i32>,
) -> Result<HashMap<i32, Uuid>, DbErr> {
	let ids = ids
		.into_iter()
		.collect::<HashSet<_>>()
		.into_iter()
		.collect::<Vec<_>>();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}

	Ok(User::find()
		.select_only()
		.column(user::Column::Id)
		.column(user::Column::MinecraftUuid)
		.filter(Expr::col(user::Column::Id).eq(PgFunc::any(ids)))
		.into_tuple::<(i32, Uuid)>()
		.all(&state.database)
		.await?
		.into_iter()
		.collect())
}

pub(super) async fn current_party(
	state: &ApiState,
	user_id: i32,
) -> Result<Option<(parties::Model, party_members::Model)>, DbErr> {
	Ok(PartyMembers::find()
		.filter(party_members::Column::UserId.eq(user_id))
		.find_also_related(Parties)
		.one(&state.database)
		.await?
		.and_then(|(membership, party)| Some((party?, membership))))
}

/// Keeps `user` in the party they are in, or out of one, and that party as it
/// is. `other` is a party they are about to join. Anything that changes a
/// party's members or settings holds this.
pub(super) async fn lock_party(
	state: &ApiState,
	user: &user::Model,
	other: Option<Uuid>,
) -> Result<Vec<OwnedMutexGuard<()>>, DbErr> {
	let current = || {
		PartyMembers::find()
			.select_only()
			.column(party_members::Column::PartyId)
			.filter(party_members::Column::UserId.eq(user.id))
			.into_tuple::<Uuid>()
			.one(&state.database)
	};
	let mut party = current().await?;
	loop {
		let ids = [Some(user.minecraft_uuid), party, other];
		let guards = state.party.lock(ids.into_iter().flatten().collect()).await;
		let locked = mem::replace(&mut party, current().await?);
		if party == locked {
			return Ok(guards);
		}
	}
}

pub(super) async fn require_party(
	state: &ApiState,
	user_id: i32,
) -> Result<(parties::Model, party_members::Model), PartyError> {
	current_party(state, user_id)
		.await?
		.ok_or(PartyError::NotInParty)
}

pub(super) fn require_leader(
	party: &parties::Model,
	user: &user::Model,
) -> Result<(), PartyError> {
	if party.leader_id == user.id {
		Ok(())
	} else {
		Err(PartyError::NotLeader)
	}
}

pub(super) async fn member_count(state: &ApiState, party: Uuid) -> Result<usize, DbErr> {
	let count = PartyMembers::find()
		.filter(party_members::Column::PartyId.eq(party))
		.count(&state.database)
		.await?;
	Ok(usize::try_from(count).unwrap_or(usize::MAX))
}

pub(super) async fn find_member(
	state: &ApiState,
	party: Uuid,
	player: Uuid,
) -> Result<Member, PartyError> {
	PartyMembers::find()
		.filter(party_members::Column::PartyId.eq(party))
		.find_also_related(User)
		.filter(user::Column::MinecraftUuid.eq(player))
		.one(&state.database)
		.await?
		.and_then(|(membership, user)| Some((membership, user?)))
		.ok_or(PartyError::MemberNotFound)
}

async fn load_party(
	state: &ApiState,
	party: Uuid,
) -> Result<Option<(parties::Model, Vec<Member>)>, DbErr> {
	let rows = Parties::find_by_id(party)
		.find_also_related(PartyMembers)
		.and_also_related(User)
		.order_by_asc(party_members::Column::JoinedAt)
		.all(&state.database)
		.await?;
	let Some(party) = rows.first().map(|(party, ..)| party.clone()) else {
		return Ok(None);
	};
	let members = rows
		.into_iter()
		.filter_map(|(_, membership, user)| Some((membership?, user?)))
		.collect();
	Ok(Some((party, members)))
}

pub(super) async fn members_of(
	db: &impl ConnectionTrait,
	party: Uuid,
) -> Result<Vec<Member>, DbErr> {
	Ok(PartyMembers::find()
		.filter(party_members::Column::PartyId.eq(party))
		.order_by_asc(party_members::Column::JoinedAt)
		.find_also_related(User)
		.all(db)
		.await?
		.into_iter()
		.filter_map(|(membership, user)| Some((membership, user?)))
		.collect())
}

pub(super) async fn member_uuids(
	state: &ApiState,
	party: Uuid,
) -> Result<Vec<Uuid>, DbErr> {
	Ok(members_of(&state.database, party)
		.await?
		.into_iter()
		.map(|(_, user)| user.minecraft_uuid)
		.collect())
}

pub(super) async fn connected(state: &ApiState, player: Uuid) -> bool {
	state
		.realtime
		.connections_by_owner
		.read()
		.await
		.contains_key(&player)
}

fn offered(state: &ApiState, provider: VoiceProviderId) -> bool {
	match provider {
		VoiceProviderId::EosRtc => state.eos.is_some(),
		VoiceProviderId::EosP2p => true,
		VoiceProviderId::Discord => false,
	}
}

fn pick_provider(
	state: &ApiState,
	leader: Option<Uuid>,
	voice_order: &[Uuid],
	states: &HashMap<Uuid, MemberState>,
) -> VoicePick {
	let mut shared = VoiceProviderId::DEFAULT_ORDER
		.into_iter()
		.filter(|provider| offered(state, *provider))
		.collect::<Vec<_>>();
	let mut blocked = BTreeSet::new();

	for player in voice_order {
		let Some(member) = states.get(player).filter(|member| member.voice.in_voice)
		else {
			continue;
		};
		let common = shared
			.iter()
			.copied()
			.filter(|provider| member.voice.providers.contains(provider))
			.collect::<Vec<_>>();
		if common.is_empty() {
			blocked.insert(*player);
		} else {
			shared = common;
		}
	}
	for (player, member) in states {
		if !member.voice.in_voice
			&& !shared
				.iter()
				.any(|provider| member.voice.providers.contains(provider))
		{
			blocked.insert(*player);
		}
	}

	let preference = leader
		.and_then(|leader| states.get(&leader))
		.map(|leader| leader.voice.preference.as_slice())
		.unwrap_or_default();
	let provider = preference
		.iter()
		.find(|provider| shared.contains(provider))
		.or(shared.first())
		.copied()
		.unwrap_or(VoiceProviderId::EosP2p);

	VoicePick { provider, blocked }
}

async fn reject_blocked_voice(
	state: &ApiState,
	pick: &VoicePick,
	states: &mut HashMap<Uuid, MemberState>,
) {
	for player in &pick.blocked {
		let Some(member) = states
			.get_mut(player)
			.filter(|member| member.voice.in_voice)
		else {
			continue;
		};
		member.voice.in_voice = false;
		member.voice.transport = None;

		let Some(connection) = state.party.reject_voice(*player).await else {
			continue;
		};
		if let Some(open) = state.realtime.connections.read().await.get(&connection) {
			let _ = open.tx.send(ClientBoundPacket::Error {
				error: PartyError::CantJoinVoice.into(),
				request_id: None,
			});
		}
		send_to_other_connections(state, *player, connection, || {
			ClientBoundPacket::PartyVoiceElsewhere { active: false }
		})
		.await;
	}
}

async fn party_view_and_pick(
	state: &ApiState,
	party: &parties::Model,
	members: Vec<Member>,
) -> Result<(Party, VoicePick), DbErr> {
	let players = members
		.iter()
		.map(|(_, user)| user.minecraft_uuid)
		.collect::<Vec<_>>();

	let online = {
		let connections = state.realtime.connections_by_owner.read().await;
		members
			.iter()
			.filter(|(_, user)| connections.contains_key(&user.minecraft_uuid))
			.map(|(_, user)| user.minecraft_uuid)
			.collect::<HashSet<_>>()
	};
	let LiveMembers {
		mut states,
		voice_order,
	} = state.party.live_members(&players).await;

	let leader = match members.iter().find(|(_, user)| user.id == party.leader_id) {
		Some((_, user)) => user.minecraft_uuid,
		None => User::find_by_id(party.leader_id)
			.one(&state.database)
			.await?
			.map(|user| user.minecraft_uuid)
			.unwrap_or_default(),
	};

	let pick = pick_provider(state, Some(leader), &voice_order, &states);
	reject_blocked_voice(state, &pick, &mut states).await;
	state.party.sync_roster(party.id, leader, players).await;

	let view = Party {
		id: party.id,
		leader,
		created_at: party.created_at.with_timezone(&Utc),
		settings: PartySettings {
			voice_mode: party.voice_mode,
			invite_policy: party.invite_policy,
		},
		chat_group_id: party.chat_group_id,
		voice: PartyVoice {
			room_name: room_name(party.id),
			transport: pick.provider.transport(),
			rtc_available: state.eos.is_some(),
		},
		voice_provider: pick.provider,
		members: members
			.into_iter()
			.map(|(membership, user)| {
				let player = user.minecraft_uuid;
				let online = online.contains(&player);
				let state = states.remove(&player).filter(|_| online);
				PartyMember {
					can_join_voice: !pick.blocked.contains(&player),
					..member_view(membership, user, online, state)
				}
			})
			.collect(),
	};
	Ok((view, pick))
}

pub(super) fn member_view(
	membership: party_members::Model,
	user: user::Model,
	online: bool,
	state: Option<MemberState>,
) -> PartyMember {
	PartyMember {
		player: user.minecraft_uuid,
		joined_at: membership.joined_at.with_timezone(&Utc),
		online,
		eos_product_user_id: user
			.eos_product_user_id_verified_at
			.and(user.eos_product_user_id),
		voice_hard_muted: membership.voice_hard_muted,
		soundboard_muted: membership.soundboard_muted,
		can_join_voice: true,
		state,
	}
}

pub(super) async fn broadcast(
	state: &ApiState,
	party: Uuid,
) -> Result<Option<Party>, DbErr> {
	let Some((party, members)) = load_party(state, party).await? else {
		state.party.forget_party(party).await;
		return Ok(None);
	};

	let (view, pick) = party_view_and_pick(state, &party, members).await?;
	state.party.record_pick(party.id, pick).await;
	for member in &view.members {
		send_to_owner(state, member.player, || ClientBoundPacket::PartyUpdated {
			party: view.clone(),
		})
		.await;
	}

	Ok(Some(view))
}

async fn broadcast_or_log(state: &ApiState, party: Uuid) -> bool {
	let sent = broadcast(state, party).await;
	if let Err(error) = &sent {
		warn!("Unable to push party {party} to its members: {error}");
	}
	sent.is_ok()
}

pub(super) async fn party_view_in_sync(
	state: &ApiState,
	party: &parties::Model,
) -> Result<Party, DbErr> {
	let members = members_of(&state.database, party.id).await?;
	let (view, pick) = party_view_and_pick(state, party, members).await?;
	if !state.party.pick_changed(party.id, &pick).await {
		return Ok(view);
	}
	match broadcast(state, party.id).await {
		Ok(sent) => Ok(sent.unwrap_or(view)),
		Err(error) => {
			warn!("Unable to push party {} to its members: {error}", party.id);
			Ok(view)
		}
	}
}

fn new_membership(party: Uuid, user_id: i32) -> party_members::ActiveModel {
	party_members::ActiveModel {
		party_id: Set(party),
		user_id: Set(user_id),
		joined_at: ActiveValue::NotSet,
		voice_hard_muted: Set(false),
		soundboard_muted: Set(false),
	}
}

async fn insert_member(
	db: &impl ConnectionTrait,
	party: &parties::Model,
	user_id: i32,
) -> Result<(), DbErr> {
	PartyMembers::insert(new_membership(party.id, user_id))
	.exec_without_returning(db)
	.await?;

	if let Some(group_id) = party.chat_group_id {
		GroupMembers::insert(group_members::ActiveModel {
			group_id: Set(group_id),
			user_id: Set(user_id),
			role: Set(GroupMemberRole::Member),
			joined_at: ActiveValue::NotSet,
			..Default::default()
		})
		.on_conflict(
			OnConflict::columns([
				group_members::Column::GroupId,
				group_members::Column::UserId,
			])
			.do_nothing()
			.to_owned(),
		)
		.exec_without_returning(db)
		.await?;
	}

	Ok(())
}

async fn commit_join(
	state: &ApiState,
	txn: DatabaseTransaction,
	player: Uuid,
) -> Result<(), DbErr> {
	// Stays marked if the commit fails or the request is dropped during it, as
	// the player may still have become a member.
	state.party.start_join(player).await;
	txn.commit().await?;
	state.party.finish_join(player).await;
	Ok(())
}

pub(super) async fn create_party(
	state: &ApiState,
	leader: &user::Model,
	voice_mode: PartyVoiceMode,
	invite_policy: PartyInvitePolicy,
) -> Result<parties::Model, DbErr> {
	let txn = state.database.begin().await?;

	let group = Groups::insert(groups::ActiveModel {
		kind: Set(GroupKind::Party),
		name: Set(None),
		owner_id: Set(None),
		created_at: ActiveValue::NotSet,
		..Default::default()
	})
	.exec_with_returning(&txn)
	.await?;

	let party = Parties::insert(parties::ActiveModel {
		id: Set(Uuid::now_v7()),
		leader_id: Set(leader.id),
		voice_mode: Set(voice_mode),
		invite_policy: Set(invite_policy),
		chat_group_id: Set(Some(group.id)),
		created_at: ActiveValue::NotSet,
		updated_at: ActiveValue::NotSet,
	})
	.exec_with_returning(&txn)
	.await?;

	insert_member(&txn, &party, leader.id).await?;
	commit_join(state, txn, leader.minecraft_uuid).await?;

	Ok(party)
}

pub(super) async fn add_member(
	state: &ApiState,
	party: &parties::Model,
	user: &user::Model,
) -> Result<(), DbErr> {
	let txn = state.database.begin().await?;
	insert_member(&txn, party, user.id).await?;
	touch(&txn, party.id).await?;
	commit_join(state, txn, user.minecraft_uuid).await
}

pub(super) async fn touch(db: &impl ConnectionTrait, party: Uuid) -> Result<(), DbErr> {
	Parties::update_many()
		.col_expr(parties::Column::UpdatedAt, Expr::current_timestamp().into())
		.filter(parties::Column::Id.eq(party))
		.exec(db)
		.await?;
	Ok(())
}

async fn end_play_if_leader(
	state: &ApiState,
	party: &parties::Model,
	user: &user::Model,
) -> Result<(), DbErr> {
	if party.leader_id == user.id {
		let players = member_uuids(state, party.id).await?;
		play::end(state, party.id, PlayEndReason::LeaderLeft, &players).await;
	}
	Ok(())
}

/// Returns whether the party is now empty.
async fn detach_member(
	state: &ApiState,
	db: &impl ConnectionTrait,
	party: &parties::Model,
	user: &user::Model,
) -> Result<bool, DbErr> {
	PartyMembers::delete_by_id((party.id, user.id))
		.exec(db)
		.await?;
	if let Some(group_id) = party.chat_group_id {
		GroupMembers::delete_by_id((group_id, user.id))
			.exec(db)
			.await?;
	}

	let remaining = members_of(db, party.id).await?;
	if !remaining.is_empty() && party.leader_id == user.id {
		let online = {
			let connections = state.realtime.connections_by_owner.read().await;
			remaining
				.iter()
				.find(|(_, member)| connections.contains_key(&member.minecraft_uuid))
				.map(|(membership, _)| membership.user_id)
		};
		let next = online
			.or_else(|| remaining.first().map(|(membership, _)| membership.user_id));

		if let Some(next) = next {
			Parties::update_many()
				.col_expr(parties::Column::LeaderId, next.into())
				.filter(parties::Column::Id.eq(party.id))
				.exec(db)
				.await?;
		}
	}
	if !remaining.is_empty() {
		touch(db, party.id).await?;
	}

	Ok(remaining.is_empty())
}

async fn finish_removal(
	state: &ApiState,
	party: &parties::Model,
	user: &user::Model,
	reason: PartyLeftReason,
	empty: bool,
) -> Result<(), DbErr> {
	state.party.forget_seen(user.minecraft_uuid).await;
	join::cancel_hosted_joins_in_party(state, party.id, Some(user.minecraft_uuid)).await;
	leave_voice_room(state, party.id, user);
	send_to_owner(state, user.minecraft_uuid, || {
		ClientBoundPacket::PartyLeft {
			party_id: party.id,
			reason,
		}
	})
	.await;

	if empty {
		delete_party(state, party).await
	} else {
		invites::cancel_pending_from(state, party.id, user.id).await?;
		broadcast(state, party.id).await.map(|_| ())
	}
}

pub(super) async fn remove_member(
	state: &ApiState,
	party: &parties::Model,
	user: &user::Model,
	reason: PartyLeftReason,
) -> Result<(), DbErr> {
	end_play_if_leader(state, party, user).await?;

	let txn = state.database.begin().await?;
	let empty = detach_member(state, &txn, party, user).await?;
	txn.commit().await?;

	finish_removal(state, party, user, reason, empty).await
}

/// Moves `user` between parties in one transaction, so a failed join leaves
/// them where they were.
pub(super) async fn move_member(
	state: &ApiState,
	from: &parties::Model,
	to: &parties::Model,
	user: &user::Model,
) -> Result<(), DbErr> {
	end_play_if_leader(state, from, user).await?;

	let txn = state.database.begin().await?;
	let empty = detach_member(state, &txn, from, user).await?;
	insert_member(&txn, to, user.id).await?;
	touch(&txn, to.id).await?;
	commit_join(state, txn, user.minecraft_uuid).await?;

	finish_removal(state, from, user, PartyLeftReason::Left, empty).await
}

pub(super) async fn disband(
	state: &ApiState,
	party: &parties::Model,
) -> Result<(), DbErr> {
	let members = members_of(&state.database, party.id).await?;
	let players = members
		.iter()
		.map(|(_, user)| user.minecraft_uuid)
		.collect::<Vec<_>>();
	play::end(state, party.id, PlayEndReason::LeaderLeft, &players).await;
	delete_party(state, party).await?;

	for (_, user) in members {
		state.party.forget_seen(user.minecraft_uuid).await;
		leave_voice_room(state, party.id, &user);
		send_to_owner(state, user.minecraft_uuid, || {
			ClientBoundPacket::PartyLeft {
				party_id: party.id,
				reason: PartyLeftReason::Disbanded,
			}
		})
		.await;
	}

	Ok(())
}

async fn delete_party(state: &ApiState, party: &parties::Model) -> Result<(), DbErr> {
	invites::cancel_pending_for_party(state, party.id).await?;
	join::cancel_hosted_joins_in_party(state, party.id, None).await;

	let txn = state.database.begin().await?;
	Parties::delete_by_id(party.id).exec(&txn).await?;
	if let Some(group_id) = party.chat_group_id {
		Groups::delete_by_id(group_id).exec(&txn).await?;
	}
	txn.commit().await?;

	state.party.forget_party(party.id).await;
	Ok(())
}

fn leave_voice_room(state: &ApiState, party: Uuid, user: &user::Model) {
	let (Some(eos), Some(puid)) = (state.eos.clone(), user.eos_product_user_id.clone())
	else {
		return;
	};
	let http = state.client.clone();
	let room = room_name(party);

	spawn_with_retries("participant removal", move || {
		let (eos, http, room, puid) =
			(eos.clone(), http.clone(), room.clone(), puid.clone());
		async move { eos.remove_participant(&http, &room, &puid).await }
	});
}

pub(super) async fn lookup_party_id(
	state: &ApiState,
	player: Uuid,
	user_id: Option<i32>,
) -> Result<Option<Uuid>, DbErr> {
	let joins = match state.party.membership(player).await {
		Membership::Party(party) => return Ok(Some(party)),
		Membership::NoParty => return Ok(None),
		Membership::Unknown { joins } => joins,
	};

	let query = PartyMembers::find()
		.select_only()
		.column(party_members::Column::PartyId);
	let query = match user_id {
		Some(user_id) => query.filter(party_members::Column::UserId.eq(user_id)),
		None => query
			.inner_join(User)
			.filter(user::Column::MinecraftUuid.eq(player)),
	};
	let Some(party_id) = query.into_tuple::<Uuid>().one(&state.database).await? else {
		state.party.remember_no_party(player, joins).await;
		// Checked after storing, so that going offline meanwhile leaks nothing.
		if !connected(state, player).await {
			state.party.forget_no_party(player).await;
		}
		return Ok(None);
	};

	if let Some((party, members)) = load_party(state, party_id).await? {
		party_view_and_pick(state, &party, members).await?;
	}

	Ok(Some(party_id))
}

pub(in crate::api) async fn on_player_online(state: &ApiState, player: Uuid) {
	state.party.forget_seen(player).await;
	refresh_party(state, player).await;
}

pub(in crate::api) async fn refresh_party(state: &ApiState, player: Uuid) {
	match lookup_party_id(state, player, None).await {
		Ok(Some(party)) => {
			broadcast_or_log(state, party).await;
		}
		Ok(None) => {}
		Err(error) => warn!("Unable to look up the party of {player}: {error}"),
	}
}

pub(in crate::api) async fn on_player_offline(state: &ApiState, player: Uuid) {
	let party = match lookup_party_id(state, player, None).await {
		Ok(party) => party,
		Err(error) => {
			warn!("Unable to look up the party of {player}: {error}");
			None
		}
	};
	state.party.went_offline(player, party.is_some()).await;
	join::cancel_hosted_joins_of_player(state, player).await;

	let Some(party) = party else {
		return;
	};
	broadcast_or_log(state, party).await;

	let state = state.clone();
	tokio::spawn(async move {
		tokio::time::sleep(OFFLINE_GRACE).await;
		if state.party.may_be_in_party(player).await {
			expire_if_offline(&state, player).await;
		}
	});
}

async fn expire_if_offline(state: &ApiState, player: Uuid) {
	if connected(state, player).await
		|| state.party.offline_for(player).await < OFFLINE_GRACE
	{
		return;
	}

	let _permit = EXPIRIES.acquire().await;
	let removed = async {
		let Some(user) = find_user(state, player).await? else {
			return Ok(());
		};
		let _guards = lock_party(state, &user, None).await?;
		if connected(state, player).await {
			return Ok(());
		}
		let Some((party, _)) = current_party(state, user.id).await? else {
			return Ok(());
		};
		remove_member(state, &party, &user, PartyLeftReason::Expired).await
	}
	.await;

	if let Err(error) = removed {
		warn!("Unable to remove offline party member {player}: {error}");
	}
}

pub(in crate::api) fn spawn_offline_sweep(state: ApiState) {
	tokio::spawn(async move {
		tokio::time::sleep(OFFLINE_GRACE).await;

		let players = PartyMembers::find()
			.inner_join(User)
			.select_only()
			.column(user::Column::MinecraftUuid)
			.into_tuple::<Uuid>()
			.all(&state.database)
			.await;

		match players {
			Ok(players) => {
				for player in players {
					expire_if_offline(&state, player).await;
				}
			}
			Err(error) => warn!("Unable to sweep offline party members: {error}"),
		}
	});
}

pub(in crate::api) async fn apply_member_state(
	state: &ApiState,
	player: Uuid,
	user_id: i32,
	connection: ConnectionId,
	member_state: MemberState,
	limited: bool,
) {
	let update = state
		.party
		.set_state(player, connection, member_state)
		.await;
	if let Some(active) = update.voice_moved {
		send_to_other_connections(state, player, connection, || {
			ClientBoundPacket::PartyVoiceElsewhere { active }
		})
		.await;
	}
	if !update.unsent {
		return;
	}

	// Over the limit the state is still kept, but skips the database lookup.
	let party = if limited {
		state.party.party_of(player).await
	} else {
		match lookup_party_id(state, player, Some(user_id)).await {
			Ok(party) => party,
			Err(error) => {
				warn!("Unable to look up the party of {player}: {error}");
				return;
			}
		}
	};
	let Some(party) = party else {
		return;
	};
	schedule_flush(state, party, player).await;
}

pub(in crate::api) async fn voice_connection_closed(
	state: &ApiState,
	player: Uuid,
	connection: ConnectionId,
) {
	if !state.party.drop_voice_connection(player, connection).await {
		return;
	}
	send_to_owner(state, player, || ClientBoundPacket::PartyVoiceElsewhere {
		active: false,
	})
	.await;
	if let Some(party) = state.party.party_of(player).await {
		schedule_flush(state, party, player).await;
	}
}

async fn schedule_flush(state: &ApiState, party: Uuid, player: Uuid) {
	match state
		.party
		.schedule_forward(player, STATE_FORWARD_INTERVAL)
		.await
	{
		Forward::Now => flush_state(state, party, player).await,
		Forward::Pending => {}
		Forward::After(delay) => {
			let state = state.clone();
			tokio::spawn(async move {
				tokio::time::sleep(delay).await;
				if let Some(party) = state.party.finish_scheduled_forward(player).await {
					flush_state(&state, party, player).await;
				}
			});
		}
	}
}

async fn flush_state(state: &ApiState, party: Uuid, player: Uuid) {
	let Some(LiveParty {
		roster,
		leader,
		members: LiveMembers {
			mut states,
			voice_order,
		},
	}) = state.party.live_party(party).await
	else {
		return;
	};

	let pick = pick_provider(state, leader, &voice_order, &states);
	reject_blocked_voice(state, &pick, &mut states).await;
	if state.party.pick_changed(party, &pick).await {
		if !broadcast_or_log(state, party).await {
			state.party.mark_unsent(player).await;
		}
		return;
	}
	let Some(member_state) = states.remove(&player) else {
		return;
	};

	for other in roster.into_iter().filter(|other| *other != player) {
		send_to_owner(state, other, || {
			ClientBoundPacket::PartyMemberStateChanged {
				party_id: party,
				player,
				state: member_state.clone(),
			}
		})
		.await;
	}
}

#[cfg(test)]
mod tests {
	use sea_orm::{
		DbBackend, Schema,
		sea_query::{PostgresQueryBuilder, Table},
	};

	use super::*;

	#[test]
	fn new_members_start_unmuted() {
		let member = new_membership(Uuid::nil(), 2);
		assert_eq!(member.voice_hard_muted, Set(false));
		assert_eq!(member.soundboard_muted, Set(false));
	}

	#[test]
	fn entity_matches_the_soundboard_mute_migration() {
		let column = Schema::new(DbBackend::Postgres)
			.get_column_def::<PartyMembers>(party_members::Column::SoundboardMuted);
		assert_eq!(
			Table::alter()
				.table(PartyMembers)
				.add_column(column)
				.to_owned()
				.to_string(PostgresQueryBuilder),
			r#"ALTER TABLE "party_members" ADD COLUMN "soundboard_muted" bool NOT NULL"#
		);
	}
}
