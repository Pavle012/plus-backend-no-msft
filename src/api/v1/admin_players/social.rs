use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use entities::{
	blocks,
	friend_referral,
	group_members,
	party_members,
	prelude::*,
	relationship_requests,
	relationships,
	sea_orm_active_enums::{GroupKind, GroupMemberRole, RelationshipKind, RelationshipRequestStatus},
	transaction,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
	prelude::DateTimeWithTimeZone,
};
use serde::Serialize;
use uuid::Uuid;

use super::{AdminPlayerError, PlayerRef, ViewPlayers, find_player, players_by_id, purchases_of};
use crate::api::ApiState;

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerSocial")
		.summary("Show a player's social graph")
		.description(
			"The player's friends, pending friend requests either way, blocks either \
			 way, chat groups, party, friend referrals and the creator codes used on \
			 their orders. Requires `VIEW_PLAYERS`.",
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
	groups: Vec<GroupMembership>,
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
struct GroupMembership {
	group_id: i32,
	kind: GroupKind,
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
	let groups = GroupMembers::find()
		.filter(group_members::Column::UserId.eq(id))
		.find_also_related(Groups)
		.order_by_desc(group_members::Column::JoinedAt)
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
		groups: groups
			.into_iter()
			.filter_map(|(member, group)| {
				let group = group?;
				Some(GroupMembership {
					group_id: group.id,
					kind: group.kind,
					name: group.name,
					role: member.role,
					joined_at: member.joined_at,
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
