use std::collections::HashMap;

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
};
use entities::{group_members, group_messages, prelude::*, user};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, ConnectionTrait, DbErr, EntityTrait, FromQueryResult, QueryFilter,
	QueryOrder, QuerySelect, Statement,
};
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use crate::api::{
	ApiState,
	v0::{
		groups::{ChatPlayer, GroupError, require_membership},
		websocket::{send_to_owner, structs::ClientBoundPacket},
	},
};

/// Counting stops at 1000 a group, as a group nobody reads would otherwise cost
/// more with every message.
const UNREAD_FROM: &str = "FROM group_members gm \
	 LEFT JOIN group_message_reads r ON r.group_id = gm.group_id AND r.user_id = gm.user_id \
	 LEFT JOIN LATERAL (SELECT m.id FROM group_messages m WHERE m.group_id = gm.group_id \
	 AND m.deleted_at IS NULL AND m.sender_id <> gm.user_id AND m.sent_at >= gm.joined_at \
	 AND m.id > COALESCE(r.last_read_message_id, 0) ORDER BY m.id DESC LIMIT 1000) m ON true";

const MUTED: &str = "gm.muted_until > now()";

#[derive(Debug, FromQueryResult)]
struct GroupCount {
	group_id: i32,
	unread: i64,
	muted: bool,
}

#[derive(Debug, FromQueryResult)]
struct MemberCount {
	minecraft_uuid: Uuid,
	in_group: i64,
	total: i64,
	unmuted_total: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GroupUnread {
	group_id: i32,
	unread: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct UnreadSummary {
	total: u64,
	unmuted_total: u64,
	groups: Vec<GroupUnread>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadRequest {
	up_to_message_id: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReadResponse {
	group_id: i32,
	unread: u64,
	total: u64,
	unmuted_total: u64,
}

fn count(value: i64) -> u64 {
	u64::try_from(value).unwrap_or_default()
}

async fn counts_for(
	db: &impl ConnectionTrait,
	user_id: i32,
) -> Result<Vec<GroupCount>, DbErr> {
	GroupCount::find_by_statement(Statement::from_sql_and_values(
		db.get_database_backend(),
		format!(
			"SELECT gm.group_id, COUNT(m.id) AS unread, COALESCE(bool_or({MUTED}), false) AS \
			 muted {UNREAD_FROM} WHERE gm.user_id = $1 GROUP BY gm.group_id"
		),
		[user_id.into()],
	))
	.all(db)
	.await
}

pub(super) async fn unread_in(
	db: &impl ConnectionTrait,
	group_ids: Vec<i32>,
	user_id: i32,
) -> Result<HashMap<i32, u64>, DbErr> {
	Ok(
		GroupCount::find_by_statement(Statement::from_sql_and_values(
			db.get_database_backend(),
			format!(
				"SELECT gm.group_id, COUNT(m.id) AS unread, COALESCE(bool_or({MUTED}), false) \
				 AS muted {UNREAD_FROM} WHERE gm.user_id = $1 AND gm.group_id = ANY($2) GROUP \
				 BY gm.group_id"
			),
			[user_id.into(), group_ids.into()],
		))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.group_id, count(row.unread)))
		.collect(),
	)
}

async fn push_group(
	state: &ApiState,
	group_id: i32,
	members: Option<Vec<Uuid>>,
) -> Result<(), DbErr> {
	let db = &state.database;
	let mut locked = match members {
		Some(members) => members,
		None => {
			GroupMembers::find()
				.filter(group_members::Column::GroupId.eq(group_id))
				.inner_join(User)
				.select_only()
				.column(user::Column::MinecraftUuid)
				.into_tuple::<Uuid>()
				.all(db)
				.await?
		}
	};
	// Counting reads every unread message a member has, so only do it for those
	// who will be told.
	state.realtime.retain_listening(&mut locked).await;
	if locked.is_empty() {
		return Ok(());
	}
	locked.sort_unstable();
	locked.dedup();
	let mut guards = Vec::with_capacity(locked.len());
	for player in &locked {
		guards.push(state.realtime.unread_pushes.lock(*player).await);
	}

	let members = MemberCount::find_by_statement(Statement::from_sql_and_values(
		db.get_database_backend(),
		format!(
			"SELECT u.minecraft_uuid, COUNT(m.id) FILTER (WHERE gm.group_id = $1) AS in_group, \
			 COUNT(m.id) AS total, COUNT(m.id) FILTER (WHERE NOT COALESCE({MUTED}, false)) AS \
			 unmuted_total {UNREAD_FROM} JOIN \"user\" u ON u.id = gm.user_id WHERE \
			 gm.user_id IN (SELECT user_id FROM group_members WHERE group_id = $1) AND \
			 u.minecraft_uuid = ANY($2) GROUP BY u.minecraft_uuid"
		),
		[group_id.into(), locked.clone().into()],
	))
	.all(db)
	.await?;
	for member in members
		.into_iter()
		.filter(|member| locked.binary_search(&member.minecraft_uuid).is_ok())
	{
		let (unread, total, unmuted_total) = (
			count(member.in_group),
			count(member.total),
			count(member.unmuted_total),
		);
		send_to_owner(state, member.minecraft_uuid, || {
			ClientBoundPacket::GroupUnreadChanged {
				group_id,
				unread,
				total,
				unmuted_total,
			}
		})
		.await;
	}
	Ok(())
}

pub(crate) fn push_for_group(state: &ApiState, group_id: i32) {
	spawn_push(state, group_id, None);
}

pub(super) fn push_for_members(state: &ApiState, group_id: i32, members: Vec<Uuid>) {
	spawn_push(state, group_id, Some(members));
}

fn spawn_push(state: &ApiState, group_id: i32, members: Option<Vec<Uuid>>) {
	let state = state.clone();
	tokio::spawn(async move {
		if let Err(error) = push_group(&state, group_id, members).await {
			warn!("Unable to push unread counts for group {group_id}: {error}");
		}
	});
}

pub(crate) struct Totals {
	pub(crate) unread: u64,
	pub(crate) total: u64,
	pub(crate) unmuted_total: u64,
}

async fn totals(
	db: &impl ConnectionTrait,
	group_id: i32,
	user_id: i32,
) -> Result<Totals, DbErr> {
	let counts = counts_for(db, user_id).await?;
	let unread = counts
		.iter()
		.find(|row| row.group_id == group_id)
		.map_or(0, |row| count(row.unread));
	let total = counts.iter().map(|row| count(row.unread)).sum();
	let unmuted_total = counts
		.iter()
		.filter(|row| !row.muted)
		.map(|row| count(row.unread))
		.sum();
	Ok(Totals {
		unread,
		total,
		unmuted_total,
	})
}

pub(crate) async fn mark_read_up_to(
	state: &ApiState,
	group_id: i32,
	player: &entities::user::Model,
	message_id: i64,
) -> Result<Totals, DbErr> {
	let db = &state.database;
	let newest = GroupMessages::find()
		.filter(group_messages::Column::GroupId.eq(group_id))
		.filter(group_messages::Column::Id.lte(message_id))
		.order_by_desc(group_messages::Column::Id)
		.select_only()
		.column(group_messages::Column::Id)
		.into_tuple::<i64>()
		.one(db)
		.await?;

	if let Some(newest) = newest {
		db.execute(Statement::from_sql_and_values(
			db.get_database_backend(),
			"INSERT INTO group_message_reads (group_id, user_id, last_read_message_id) VALUES \
			 ($1, $2, $3) ON CONFLICT (group_id, user_id) DO UPDATE SET last_read_message_id = \
			 GREATEST(COALESCE(group_message_reads.last_read_message_id, 0), \
			 EXCLUDED.last_read_message_id), updated_at = now()",
			[group_id.into(), player.id.into(), newest.into()],
		))
		.await?;
	}

	let _guard = state
		.realtime
		.unread_pushes
		.lock(player.minecraft_uuid)
		.await;
	let totals = totals(db, group_id, player.id).await?;
	send_to_owner(state, player.minecraft_uuid, || {
		ClientBoundPacket::GroupUnreadChanged {
			group_id,
			unread: totals.unread,
			total: totals.total,
			unmuted_total: totals.unmuted_total,
		}
	})
	.await;
	Ok(totals)
}

fn summary_doc(op: TransformOperation) -> TransformOperation {
	op.id("getUnreadCounts")
		.summary("Get unread message counts")
		.description(
			"Unread messages per conversation for the caller, leaving out conversations \
			 with none, plus the total. A message counts when someone else sent it after \
			 the caller joined, it isn't deleted, and it's newer than the caller's read \
			 marker. Changes arrive as `GroupUnreadChanged` packets.",
		)
		.tag("groups")
}

fn read_doc(op: TransformOperation) -> TransformOperation {
	op.id("markConversationRead")
		.summary("Mark a conversation as read")
		.description(
			"Moves the caller's read marker up to `up_to_message_id`, or the newest \
			 message at or below it in this conversation. The marker never moves back. \
			 Returns the conversation's unread count and the caller's new total, and \
			 sends the same numbers to the caller's other connections.",
		)
		.tag("groups")
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/unread", get_with(self::summary, self::summary_doc))
		.api_route("/{id}/read", post_with(self::read, self::read_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn summary(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
) -> Result<Json<UnreadSummary>, GroupError> {
	let counts = counts_for(&state.database, player.id)
		.await?
		.into_iter()
		.filter(|row| row.unread > 0)
		.collect::<Vec<_>>();
	let unmuted_total = counts
		.iter()
		.filter(|row| !row.muted)
		.map(|row| count(row.unread))
		.sum();
	let groups = counts
		.into_iter()
		.map(|row| GroupUnread {
			group_id: row.group_id,
			unread: count(row.unread),
		})
		.collect::<Vec<_>>();
	Ok(Json(UnreadSummary {
		total: groups.iter().map(|group| group.unread).sum(),
		unmuted_total,
		groups,
	}))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn read(
	State(state): State<ApiState>,
	ChatPlayer {
		player,
		impersonation,
		..
	}: ChatPlayer,
	Path(id): Path<i32>,
	Json(body): Json<ReadRequest>,
) -> Result<Json<ReadResponse>, GroupError> {
	require_membership(&state, id, player.id).await?;
	let totals = if impersonation.is_some() {
		totals(&state.database, id, player.id).await?
	} else {
		mark_read_up_to(&state, id, &player, body.up_to_message_id).await?
	};
	Ok(Json(ReadResponse {
		group_id: id,
		unread: totals.unread,
		total: totals.total,
		unmuted_total: totals.unmuted_total,
	}))
}
