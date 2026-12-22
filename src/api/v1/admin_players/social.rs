use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{
	blocks,
	friend_referral,
	group_members,
	party_members,
	prelude::*,
	relationship_requests,
	relationships,
	sea_orm_active_enums::{GroupKind, GroupMemberRole, RelationshipKind, RelationshipRequestStatus},
	transaction, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, Condition, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
	QuerySelect, Set,
	prelude::{DateTimeWithTimeZone, Expr},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
	AdminPlayerError, ManagePlayers, PlayerRef, ViewPlayers, find_player, players_by_id,
	purchases_of,
};
use crate::{
	api::{
		ApiState,
		v0::{
			groups::{announce_member_left, is_special},
			social::presence::forget_friends,
			websocket::{send_to_owner, structs::ClientBoundPacket},
		},
	},
	utils::pagination::{NumberedPage, PageQuery, fetch_page},
};

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerSocial")
		.summary("Show a player's social graph")
		.description(
			"The player's friends, pending friend requests either way, blocks either \
			 way, party, friend referrals and the creator codes used on their orders. \
			 Requires `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PlayerSocial {
	friends: Vec<Friend>,
	incoming_requests: Vec<FriendRequest>,
	outgoing_requests: Vec<FriendRequest>,
	/// Players they blocked.
	blocking: Vec<Block>,
	/// Players who blocked them.
	blocked_by: Vec<Block>,
	party: Option<Party>,
	/// Who brought them in.
	referred_by: Option<ReferredPlayer>,
	/// Who they brought in.
	referred: Vec<ReferredPlayer>,
	creator_codes: Vec<CreatorCodeUse>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Friend {
	player: PlayerRef,
	kind: RelationshipKind,
	since: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct FriendRequest {
	id: i32,
	/// The other side of the request.
	player: PlayerRef,
	status: RelationshipRequestStatus,
	created_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Block {
	player: PlayerRef,
	created_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GroupMembership {
	group_id: i32,
	kind: GroupKind,
	/// A Special Chat group.
	special: bool,
	name: Option<String>,
	role: GroupMemberRole,
	joined_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Party {
	id: Uuid,
	leader: Option<PlayerRef>,
	members: Vec<PlayerRef>,
	joined_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReferredPlayer {
	player: PlayerRef,
	created_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct CreatorCodeUse {
	transaction_id: i32,
	referral_code: String,
	created_at: DateTimeWithTimeZone,
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Path(uuid): Path<Uuid>,
) -> Result<Json<PlayerSocial>, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let id = player.id;

	let friends = Relationships::find()
		.filter(
			Condition::any()
				.add(relationships::Column::UserAId.eq(id))
				.add(relationships::Column::UserBId.eq(id)),
		)
		.order_by_desc(relationships::Column::CreatedAt)
		.all(db)
		.await?;
	let requests = RelationshipRequests::find()
		.filter(relationship_requests::Column::Status.eq(RelationshipRequestStatus::Pending))
		.filter(
			Condition::any()
				.add(relationship_requests::Column::SenderId.eq(id))
				.add(relationship_requests::Column::RecipientId.eq(id)),
		)
		.order_by_desc(relationship_requests::Column::CreatedAt)
		.all(db)
		.await?;
	let blocks = Blocks::find()
		.filter(
			Condition::any()
				.add(blocks::Column::BlockerId.eq(id))
				.add(blocks::Column::BlockedId.eq(id)),
		)
		.order_by_desc(blocks::Column::CreatedAt)
		.all(db)
		.await?;
	let referrals = FriendReferral::find()
		.filter(
			Condition::any()
				.add(friend_referral::Column::ReferrerId.eq(id))
				.add(friend_referral::Column::ReferredId.eq(id)),
		)
		.order_by_desc(friend_referral::Column::CreatedAt)
		.all(db)
		.await?;
	let membership = PartyMembers::find()
		.filter(party_members::Column::UserId.eq(id))
		.find_also_related(Parties)
		.one(db)
		.await?;
	let party_members = match &membership {
		Some((row, _)) => {
			PartyMembers::find()
				.filter(party_members::Column::PartyId.eq(row.party_id))
				.order_by_asc(party_members::Column::JoinedAt)
				.all(db)
				.await?
		}
		None => Vec::new(),
	};
	let creator_codes = Transaction::find()
		.select_only()
		.columns([
			transaction::Column::Id,
			transaction::Column::ReferralCode,
			transaction::Column::CreatedAt,
		])
		.filter(purchases_of(id))
		.filter(transaction::Column::ReferralCode.is_not_null())
		.order_by_desc(transaction::Column::Id)
		.into_tuple::<(i32, String, DateTimeWithTimeZone)>()
		.all(db)
		.await?;

	let player_ids = friends
		.iter()
		.map(|row| if row.user_a_id == id { row.user_b_id } else { row.user_a_id })
		.chain(requests.iter().flat_map(|row| [row.sender_id, row.recipient_id]))
		.chain(blocks.iter().flat_map(|row| [row.blocker_id, row.blocked_id]))
		.chain(referrals.iter().flat_map(|row| [row.referrer_id, row.referred_id]))
		.chain(party_members.iter().map(|row| row.user_id))
		.chain(membership.iter().filter_map(|(_, party)| party.as_ref().map(|p| p.leader_id)))
		.collect::<Vec<_>>();
	let players = players_by_id(db, player_ids).await?;
	let lookup = |other: i32| players.get(&other).cloned();

	let (incoming, outgoing): (Vec<_>, Vec<_>) =
		requests.into_iter().partition(|row| row.recipient_id == id);
	let request = |row: relationship_requests::Model, other: i32| {
		Some(FriendRequest {
			id: row.id,
			player: lookup(other)?,
			status: row.status,
			created_at: row.created_at,
		})
	};
	let (blocking, blocked_by): (Vec<_>, Vec<_>) =
		blocks.into_iter().partition(|row| row.blocker_id == id);
	let (referred_by, referred): (Vec<_>, Vec<_>) =
		referrals.into_iter().partition(|row| row.referred_id == id);

	Ok(Json(PlayerSocial {
		friends: friends
			.into_iter()
			.filter_map(|row| {
				let other = if row.user_a_id == id { row.user_b_id } else { row.user_a_id };
				Some(Friend {
					player: lookup(other)?,
					kind: row.kind,
					since: row.created_at,
				})
			})
			.collect(),
		incoming_requests: incoming
			.into_iter()
			.filter_map(|row| {
				let other = row.sender_id;
				request(row, other)
			})
			.collect(),
		outgoing_requests: outgoing
			.into_iter()
			.filter_map(|row| {
				let other = row.recipient_id;
				request(row, other)
			})
			.collect(),
		blocking: blocking
			.into_iter()
			.filter_map(|row| {
				Some(Block {
					player: lookup(row.blocked_id)?,
					created_at: row.created_at,
				})
			})
			.collect(),
		blocked_by: blocked_by
			.into_iter()
			.filter_map(|row| {
				Some(Block {
					player: lookup(row.blocker_id)?,
					created_at: row.created_at,
				})
			})
			.collect(),
		party: membership.and_then(|(member, party)| {
			let party = party?;
			Some(Party {
				id: party.id,
				leader: lookup(party.leader_id),
				members: party_members.iter().filter_map(|row| lookup(row.user_id)).collect(),
				joined_at: member.joined_at,
			})
		}),
		referred_by: referred_by.into_iter().next().and_then(|row| {
			Some(ReferredPlayer {
				player: lookup(row.referrer_id)?,
				created_at: row.created_at,
			})
		}),
		referred: referred
			.into_iter()
			.filter_map(|row| {
				Some(ReferredPlayer {
					player: lookup(row.referred_id)?,
					created_at: row.created_at,
				})
			})
			.collect(),
		creator_codes: creator_codes
			.into_iter()
			.map(|(transaction_id, referral_code, created_at)| CreatorCodeUse {
				transaction_id,
				referral_code,
				created_at,
			})
			.collect(),
	}))
}

pub(super) fn groups_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerGroups")
		.summary("List a player's chat groups")
		.description(
			"The DMs, groups, party chats and Special Chat groups the player is in, \
			 newest membership first, a page at a time (`page`, `nb`). Requires \
			 `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn groups(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Path(uuid): Path<Uuid>,
	Query(page): Query<PageQuery>,
) -> Result<Json<NumberedPage<GroupMembership>>, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let select = GroupMembers::find()
		.filter(group_members::Column::UserId.eq(player.id))
		.inner_join(Groups)
		.select_also(Groups)
		.order_by_desc(group_members::Column::JoinedAt)
		.order_by_desc(group_members::Column::GroupId);
	let page = fetch_page(select, db, page).await?;
	Ok(Json(NumberedPage {
		items: page
			.items
			.into_iter()
			.filter_map(|(member, group)| {
				let group = group?;
				Some(GroupMembership {
					group_id: group.id,
					special: is_special(&group),
					kind: group.kind,
					name: group.name,
					role: member.role,
					joined_at: member.joined_at,
				})
			})
			.collect(),
		total_items: page.total_items,
		total_pages: page.total_pages,
	}))
}

pub(super) fn leave_group_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminRemovePlayerFromGroup")
		.summary("Take a player out of a chat group")
		.description(
			"Removes the player from a group or Special Chat group. DMs and party \
			 chats follow their players and parties, so they cannot be left this \
			 way. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn leave_group(
	State(state): State<ApiState>,
	_auth: ManagePlayers,
	Path((uuid, group_id)): Path<(Uuid, i32)>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let group = Groups::find_by_id(group_id)
		.one(db)
		.await?
		.ok_or(AdminPlayerError::Missing("No such group"))?;
	if group.kind != GroupKind::Group {
		return Err(AdminPlayerError::Conflict("DMs and party chats cannot be left"));
	}
	let removed = GroupMembers::delete_many()
		.filter(group_members::Column::GroupId.eq(group_id))
		.filter(group_members::Column::UserId.eq(player.id))
		.exec(db)
		.await?;
	if removed.rows_affected == 0 {
		return Err(AdminPlayerError::Missing("The player is not in that group"));
	}
	let was_owner = group.owner_id == Some(player.id);
	announce_member_left(&state, group_id, player.minecraft_uuid, None, was_owner).await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn unfriend_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminRemovePlayerFriend")
		.summary("Remove a friendship")
		.description("Ends the friendship between the two players and tells both. Requires `MANAGE_PLAYERS`.")
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn unfriend(
	State(state): State<ApiState>,
	_auth: ManagePlayers,
	Path((uuid, other)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let other = find_player(db, other).await?;
	let removed = Relationships::delete_many()
		.filter(relationships::Column::UserAId.eq(player.id.min(other.id)))
		.filter(relationships::Column::UserBId.eq(player.id.max(other.id)))
		.exec(db)
		.await?;
	if removed.rows_affected == 0 {
		return Err(AdminPlayerError::Missing("They are not friends"));
	}
	forget_friends(&state, &[player.minecraft_uuid, other.minecraft_uuid]);
	for (to, gone) in [(&player, &other), (&other, &player)] {
		send_to_owner(&state, to.minecraft_uuid, || ClientBoundPacket::FriendRemoved {
			player: gone.minecraft_uuid,
		})
		.await;
	}
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn unblock_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminRemovePlayerBlock")
		.summary("Lift a block")
		.description(
			"Lifts the block the player placed on `other`. For a block on the player, \
			 swap the two. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn unblock(
	State(state): State<ApiState>,
	_auth: ManagePlayers,
	Path((uuid, other)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let other = find_player(db, other).await?;
	let removed = Blocks::delete_many()
		.filter(blocks::Column::BlockerId.eq(player.id))
		.filter(blocks::Column::BlockedId.eq(other.id))
		.exec(db)
		.await?;
	if removed.rows_affected == 0 {
		return Err(AdminPlayerError::Missing("The player has not blocked them"));
	}
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn cancel_request_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminCancelFriendRequest")
		.summary("Cancel a friend request")
		.description(
			"Cancels a pending friend request the player sent or received, and tells \
			 both sides. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn cancel_request(
	State(state): State<ApiState>,
	_auth: ManagePlayers,
	Path((uuid, id)): Path<(Uuid, i32)>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let request = RelationshipRequests::find_by_id(id)
		.filter(relationship_requests::Column::Status.eq(RelationshipRequestStatus::Pending))
		.filter(
			Condition::any()
				.add(relationship_requests::Column::SenderId.eq(player.id))
				.add(relationship_requests::Column::RecipientId.eq(player.id)),
		)
		.one(db)
		.await?
		.ok_or(AdminPlayerError::Missing("No such pending request of the player's"))?;
	let sides = [request.sender_id, request.recipient_id];

	let mut active: relationship_requests::ActiveModel = request.into();
	active.status = Set(RelationshipRequestStatus::Cancelled);
	active.responded_at = Set(Some(Utc::now().fixed_offset()));
	active.update(db).await?;

	for side in User::find().filter(user::Column::Id.is_in(sides)).all(db).await? {
		send_to_owner(&state, side.minecraft_uuid, || ClientBoundPacket::FriendRequestUpdated {
			request_id: id,
			status: "cancelled".to_owned(),
		})
		.await;
	}
	Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct InvitesRequest {
	/// What the player's invite count should read.
	count: u32,
}

pub(super) fn set_invites_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminSetPlayerInvites")
		.summary("Set a player's invite count")
		.description(
			"Sets how many invites the player is credited with, by storing the \
			 difference from the players who actually used their code. Later uses \
			 still count on top. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn set_invites(
	State(state): State<ApiState>,
	_auth: ManagePlayers,
	Path(uuid): Path<Uuid>,
	Json(body): Json<InvitesRequest>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let used = FriendReferral::find()
		.filter(friend_referral::Column::ReferrerId.eq(player.id))
		.count(db)
		.await?;
	let adjustment = i64::from(body.count)
		.checked_sub_unsigned(used)
		.and_then(|difference| i32::try_from(difference).ok())
		.ok_or(AdminPlayerError::Invalid("That invite count is out of range"))?;
	User::update_many()
		.col_expr(user::Column::InviteAdjustment, Expr::value(adjustment))
		.filter(user::Column::Id.eq(player.id))
		.exec(db)
		.await?;
	Ok(StatusCode::NO_CONTENT)
}
