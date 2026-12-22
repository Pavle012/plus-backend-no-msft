use std::collections::{HashMap, HashSet};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	blocks, dm_delegates, group_members, group_messages, groups,
	prelude::*,
	sea_orm_active_enums::{GroupKind, GroupMemberRole},
	user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
	FromQueryResult, Order, QueryFilter, QueryOrder, QuerySelect, Select, Set, Statement,
	TransactionTrait,
	sea_query::{Expr, Func, SelectStatement, SimpleExpr, extension::postgres::PgFunc},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		message_privacy::open,
		v0::{
			account::TokenAccess,
			groups::{
				ChatPlayer, GroupError, MAX_GROUP_MEMBERS, OwnPlayer, RefusedAdd,
				check_group_name, find_user_by_uuid, is_special, load_group, member_ids,
				require_membership,
				unread::{push_for_group, unread_in},
			},
			social::{are_friends, group_adds_refused, is_blocked_either_way},
		},
	},
	utils::pagination::{Cursor, CursorPage, CursorQuery, Page, split_page},
};

const V0_LIST_CAP: u64 = 100;

#[derive(Debug, Serialize, JsonSchema)]
pub struct GroupSummary {
	id: i32,
	kind: GroupKind,
	name: Option<String>,
	members: Vec<Uuid>,
	owner: Option<Uuid>,
	peer_unavailable: bool,
	last_message: Option<LastMessage>,
	unread: bool,
	unread_count: u64,
	/// An unclaimed Special Chat group (see GET /special-chat).
	special: bool,
	/// A Special Chat group whose last message is from the player, not staff.
	awaiting_reply: bool,
	added_by: Option<Uuid>,
	muted_until: Option<DateTime<FixedOffset>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CreatedGroup {
	#[serde(flatten)]
	group: GroupSummary,
	refused: Vec<RefusedAdd>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GroupFilter {
	/// Only Special Chat groups that are (or aren't) awaiting a staff reply.
	awaiting_reply: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct LastMessage {
	content: String,
	sender: Uuid,
	sent_at: DateTime<FixedOffset>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateGroupRequest {
	name: String,
	members: Vec<Uuid>,
}

fn dm_doc(op: TransformOperation) -> TransformOperation {
	op.id("openDirectMessage")
		.summary("Open (or fetch) a direct message with a friend")
		.description(
			"Returns the existing DM with the given player, or creates one. \
			 The two players must be friends and neither may have blocked the \
			 other.",
		)
		.tag("groups")
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createGroup")
		.summary("Create a group chat")
		.description(
			"Players whose `group_adds_from` setting doesn't allow the caller are left \
			 out and listed in `refused`. When every player asked for is refused, \
			 nothing is created and the first refusal comes back as 403 \
			 `group_adds_closed`.",
		)
		.tag("groups")
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGroups")
		.summary("List direct messages and group chats")
		.description(
			"Lists the 100 most recently active DMs and group chats the \
			 authenticated player belongs to.",
		)
		.tag("groups")
}

fn list_paged_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGroupsPaged")
		.summary("List direct messages and group chats")
		.description(
			"Most recently active first. Pass the returned `cursor` back for the \
			 next page.",
		)
		.tag("groups")
}

fn claim_doc(op: TransformOperation) -> TransformOperation {
	op.id("claimSpecialChatGroup")
		.summary("Convert the Special Chat group into a normal, player-owned group chat")
		.description(
			"Claims ownership of the eagerly-created Special Chat group (see \
			 GET /special-chat), turning it into an ordinary group chat you \
			 own. No new Special Chat group is created for that player afterwards. \
			 Only works on that specific group. A delegate acting as the player \
			 may convert it too; it is then owned by a Special Chat account in it.",
		)
		.tag("groups")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/dm/{player}", post_with(self::open_dm, self::dm_doc))
		.api_route("/", post_with(self::create_group, self::create_doc))
		.api_route("/", get_with(self::list, self::list_doc))
		.api_route("/{id}/claim", post_with(self::claim, self::claim_doc))
		.api_route(
			"/delegations",
			get_with(self::delegations, self::delegations_doc),
		)
}

pub(crate) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/", get_with(self::list_paged, self::list_paged_doc))
}

fn delegations_doc(op: TransformOperation) -> TransformOperation {
	op.id("listDelegations")
		.summary("List players whose chats you can act as")
		.description(
			"Pass one of these as the `x-polyplus-act-as` header on chat routes. \
			 Empty unless called from a dashboard session holding `ACT_AS_DELEGATE`.",
		)
		.tag("groups")
}

#[tracing::instrument(level = "debug", skip(state))]
async fn delegations(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	access: TokenAccess,
) -> Result<Json<Vec<Uuid>>, GroupError> {
	if !super::may_act_as_delegate(&state, access, player.id).await? {
		return Ok(Json(Vec::new()));
	}
	let owner_ids = DmDelegates::find()
		.filter(dm_delegates::Column::DelegateId.eq(player.id))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| row.owner_id)
		.collect::<Vec<_>>();

	Ok(Json(
		User::find()
			.filter(user::Column::Id.is_in(owner_ids))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|owner| owner.minecraft_uuid)
			.collect(),
	))
}

const PARTY_GROUP_NAME: &str = "Party";

#[derive(Debug, FromQueryResult)]
struct Member {
	group_id: i32,
	user_id: i32,
	added_by: Option<i32>,
	muted_until: Option<DateTime<FixedOffset>>,
	minecraft_uuid: Uuid,
	blacklisted: bool,
}

async fn members_of(
	db: &impl ConnectionTrait,
	group_ids: Vec<i32>,
) -> Result<HashMap<i32, Vec<Member>>, DbErr> {
	let rows = GroupMembers::find()
		.select_only()
		.columns([
			group_members::Column::GroupId,
			group_members::Column::UserId,
			group_members::Column::AddedBy,
			group_members::Column::MutedUntil,
		])
		.columns([user::Column::MinecraftUuid, user::Column::Blacklisted])
		.inner_join(User)
		.filter(group_members::Column::GroupId.into_expr().eq(PgFunc::any(group_ids)))
		.order_by_asc(group_members::Column::UserId)
		.into_model::<Member>()
		.all(db)
		.await?;

	let mut members: HashMap<i32, Vec<Member>> = HashMap::new();
	for row in rows {
		members.entry(row.group_id).or_default().push(row);
	}
	Ok(members)
}

fn last_messages(group_ids: Vec<i32>) -> Select<GroupMessages> {
	let newest = SelectStatement::new()
		.column((group_messages::Entity, group_messages::Column::Id))
		.from(group_messages::Entity)
		.and_where(
			Expr::col((group_messages::Entity, group_messages::Column::GroupId))
				.equals((groups::Entity, groups::Column::Id)),
		)
		.and_where(group_messages::Column::DeletedAt.is_null())
		.order_by(
			(group_messages::Entity, group_messages::Column::SentAt),
			Order::Desc,
		)
		.limit(1)
		.to_owned();
	GroupMessages::find().filter(
		group_messages::Column::Id.in_subquery(
			SelectStatement::new()
				.expr(SimpleExpr::SubQuery(
					None,
					Box::new(newest.into_sub_query_statement()),
				))
				.from(groups::Entity)
				.and_where(groups::Column::Id.into_expr().eq(PgFunc::any(group_ids)))
				.to_owned(),
		),
	)
}

async fn summarize(
	state: &ApiState,
	group: groups::Model,
	viewer_id: i32,
) -> Result<GroupSummary, GroupError> {
	summarize_all(state, vec![group], viewer_id)
		.await?
		.pop()
		.ok_or(GroupError::GroupMissing)
}

async fn summarize_all(
	state: &ApiState,
	groups: Vec<groups::Model>,
	viewer_id: i32,
) -> Result<Vec<GroupSummary>, GroupError> {
	if groups.is_empty() {
		return Ok(Vec::new());
	}
	let db = &state.database;
	let ids = groups.iter().map(|group| group.id).collect::<Vec<_>>();
	let mut members = members_of(db, ids.clone()).await?;
	let mut last_messages = last_messages(ids.clone())
		.all(db)
		.await?
		.into_iter()
		.map(|message| (message.group_id, message))
		.collect::<HashMap<_, _>>();
	let unread = unread_in(db, ids, viewer_id).await?;

	let mut uuids = members
		.values()
		.flatten()
		.map(|member| (member.user_id, member.minecraft_uuid))
		.collect::<HashMap<_, _>>();
	// Owners, adders and senders may have left the group since.
	let gone = groups
		.iter()
		.filter_map(|group| group.owner_id)
		.chain(
			members
				.values()
				.flatten()
				.filter(|member| member.user_id == viewer_id)
				.filter_map(|member| member.added_by),
		)
		.chain(last_messages.values().map(|message| message.sender_id))
		.filter(|id| !uuids.contains_key(id))
		.collect::<Vec<_>>();
	if !gone.is_empty() {
		uuids.extend(
			User::find()
				.select_only()
				.columns([user::Column::Id, user::Column::MinecraftUuid])
				.filter(user::Column::Id.into_expr().eq(PgFunc::any(gone)))
				.into_tuple::<(i32, Uuid)>()
				.all(db)
				.await?,
		);
	}

	Ok(groups
		.into_iter()
		.map(|group| {
			let members = members.remove(&group.id).unwrap_or_default();
			let viewer = members.iter().find(|member| member.user_id == viewer_id);
			let special = is_special(&group);
			let last_message = last_messages.remove(&group.id).and_then(|message| {
				Some(LastMessage {
					sender: *uuids.get(&message.sender_id)?,
					content: open(state, &message.content),
					sent_at: message.sent_at,
				})
			});
			let unread_count = unread.get(&group.id).copied().unwrap_or_default();

			GroupSummary {
				id: group.id,
				special,
				awaiting_reply: special
					&& last_message.as_ref().is_some_and(|message| {
						!state.special_chat_targets.contains(&message.sender)
					}),
				owner: group
					.owner_id
					.filter(|_| group.kind == GroupKind::Group)
					.and_then(|id| uuids.get(&id).copied()),
				added_by: viewer
					.and_then(|member| member.added_by)
					.and_then(|id| uuids.get(&id).copied()),
				muted_until: viewer
					.and_then(|member| member.muted_until)
					.filter(|until| *until > Utc::now()),
				peer_unavailable: group.kind == GroupKind::Dm
					&& members
						.iter()
						.filter(|member| member.user_id != viewer_id)
						.all(|member| member.blacklisted),
				members: members.iter().map(|member| member.minecraft_uuid).collect(),
				name: display_name(&group.kind, group.name),
				kind: group.kind,
				last_message,
				unread: unread_count > 0,
				unread_count,
			}
		})
		.collect())
}

fn display_name(kind: &GroupKind, name: Option<String>) -> Option<String> {
	name.or_else(|| match kind {
		GroupKind::Party => Some(PARTY_GROUP_NAME.to_string()),
		_ => None,
	})
}

pub(crate) async fn get_or_create_dm_group(
	state: &ApiState,
	a: i32,
	b: i32,
) -> Result<(bool, groups::Model), GroupError> {
	let txn = state.database.begin().await?;
	txn.execute(Statement::from_sql_and_values(
		txn.get_database_backend(),
		"SELECT pg_advisory_xact_lock($1, $2)",
		[a.min(b).into(), a.max(b).into()],
	))
	.await?;

	let a_dm_groups = GroupMembers::find()
		.filter(group_members::Column::UserId.eq(a))
		.inner_join(Groups)
		.filter(groups::Column::Kind.eq(GroupKind::Dm))
		.all(&txn)
		.await?
		.into_iter()
		.map(|member| member.group_id)
		.collect::<Vec<_>>();

	let existing = GroupMembers::find()
		.filter(group_members::Column::UserId.eq(b))
		.filter(group_members::Column::GroupId.is_in(a_dm_groups))
		.order_by_asc(group_members::Column::GroupId)
		.one(&txn)
		.await?;

	if let Some(existing) = existing {
		txn.commit().await?;
		return Ok((false, load_group(state, existing.group_id).await?));
	}

	let group = Groups::insert(groups::ActiveModel {
		kind: Set(GroupKind::Dm),
		name: Set(None),
		owner_id: Set(None),
		created_at: ActiveValue::NotSet,
		..Default::default()
	})
	.exec_with_returning(&txn)
	.await?;

	for member in [a, b] {
		GroupMembers::insert(group_members::ActiveModel {
			group_id: Set(group.id),
			user_id: Set(member),
			role: Set(GroupMemberRole::Member),
			joined_at: ActiveValue::NotSet,
			..Default::default()
		})
		.exec_without_returning(&txn)
		.await?;
	}

	txn.commit().await?;
	Ok((true, group))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn open_dm(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(target): Path<Uuid>,
) -> Result<(StatusCode, Json<GroupSummary>), GroupError> {
	let target = find_user_by_uuid(&state, target).await?;
	if target.id == player.id {
		return Err(GroupError::SelfTarget);
	}
	if is_blocked_either_way(&state, player.id, target.id).await? {
		return Err(GroupError::Blocked);
	}
	if !are_friends(&state, player.id, target.id).await? {
		return Err(GroupError::NotFriends);
	}

	let (created, group) = get_or_create_dm_group(&state, player.id, target.id).await?;

	Ok((
		if created {
			StatusCode::CREATED
		} else {
			StatusCode::OK
		},
		Json(summarize(&state, group, player.id).await?),
	))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn claim(
	State(state): State<ApiState>,
	ChatPlayer {
		player,
		actual_id,
		impersonation,
	}: ChatPlayer,
	Path(id): Path<i32>,
) -> Result<Json<GroupSummary>, GroupError> {
	let is_target = state.special_chat_targets.contains(&player.minecraft_uuid);
	// A delegate converts on staff's behalf; players themselves can't.
	let delegated = impersonation.is_none() && actual_id != player.id;
	if !is_target && !delegated {
		return Err(GroupError::NotSpecialChatAccount);
	}

	require_membership(&state, id, player.id).await?;
	let group = load_group(&state, id).await?;
	if !is_special(&group) {
		return Err(GroupError::NotSpecialChatGroup);
	}

	// Always owned by a Special Chat account, so the player gets no new Special Chat.
	let owner_id = if is_target {
		player.id
	} else {
		User::find()
			.filter(user::Column::Id.is_in(member_ids(&state, id).await?))
			.filter(user::Column::MinecraftUuid.is_in(state.special_chat_targets.clone()))
			.one(&state.database)
			.await?
			.ok_or(GroupError::NotSpecialChatGroup)?
			.id
	};

	let mut active: groups::ActiveModel = group.into();
	active.owner_id = Set(Some(owner_id));
	let group = active.update(&state.database).await?;

	Ok(Json(summarize(&state, group, player.id).await?))
}

/// The candidates who blocked `player_id` or are blocked by them.
async fn blocked_among(
	db: &impl ConnectionTrait,
	player_id: i32,
	candidates: Vec<i32>,
) -> Result<HashSet<i32>, DbErr> {
	let others = |column: blocks::Column| column.into_expr().eq(PgFunc::any(candidates.clone()));
	Ok(Blocks::find()
		.filter(
			blocks::Column::BlockerId
				.eq(player_id)
				.and(others(blocks::Column::BlockedId))
				.or(blocks::Column::BlockedId
					.eq(player_id)
					.and(others(blocks::Column::BlockerId))),
		)
		.all(db)
		.await?
		.into_iter()
		.flat_map(|row| [row.blocker_id, row.blocked_id])
		.filter(|id| *id != player_id)
		.collect())
}

#[tracing::instrument(level = "debug", skip(state))]
async fn create_group(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Json(body): Json<CreateGroupRequest>,
) -> Result<(StatusCode, Json<CreatedGroup>), GroupError> {
	check_group_name(&state, &body.name)?;
	let mut seen = HashSet::from([player.minecraft_uuid]);
	let wanted = body
		.members
		.into_iter()
		.filter(|uuid| seen.insert(*uuid))
		.collect::<Vec<_>>();
	let mut users = User::find()
		.filter(user::Column::MinecraftUuid.into_expr().eq(PgFunc::any(wanted.clone())))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|user| (user.minecraft_uuid, user))
		.collect::<HashMap<_, _>>();
	let blocked = blocked_among(
		&state.database,
		player.id,
		users.values().map(|user| user.id).collect(),
	)
	.await?;

	let mut member_ids = vec![player.id];
	let mut refused = Vec::new();
	for uuid in wanted {
		let user = users.remove(&uuid).ok_or(GroupError::PlayerMissing)?;
		if blocked.contains(&user.id) {
			return Err(GroupError::Blocked);
		}
		if let Some(setting) = group_adds_refused(&state, player.id, user.id).await? {
			refused.push(RefusedAdd::new(&user, setting));
			continue;
		}
		member_ids.push(user.id);
		if member_ids.len() > MAX_GROUP_MEMBERS {
			return Err(GroupError::GroupFull);
		}
	}

	if member_ids.len() == 1 && !refused.is_empty() {
		return Err(GroupError::GroupAddsClosed(refused.swap_remove(0)));
	}

	let group = Groups::insert(groups::ActiveModel {
		kind: Set(GroupKind::Group),
		name: Set(Some(body.name)),
		owner_id: Set(Some(player.id)),
		created_at: ActiveValue::NotSet,
		..Default::default()
	})
	.exec_with_returning(&state.database)
	.await?;

	GroupMembers::insert_many(member_ids.into_iter().map(|member| {
		group_members::ActiveModel {
			group_id: Set(group.id),
			user_id: Set(member),
			role: Set(if member == player.id {
				GroupMemberRole::Owner
			} else {
				GroupMemberRole::Member
			}),
			joined_at: ActiveValue::NotSet,
			added_by: Set((member != player.id).then_some(player.id)),
			muted_until: ActiveValue::NotSet,
		}
	}))
	.exec_without_returning(&state.database)
	.await?;
	push_for_group(&state, group.id);

	Ok((
		StatusCode::CREATED,
		Json(CreatedGroup {
			group: summarize(&state, group, player.id).await?,
			refused,
		}),
	))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn list(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
) -> Result<Json<Vec<GroupSummary>>, GroupError> {
	Ok(Json(
		load(&state, player.id, Page::first(V0_LIST_CAP), None)
			.await?
			.items,
	))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn list_paged(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	Query(query): Query<CursorQuery>,
	Query(filter): Query<GroupFilter>,
) -> Result<Json<CursorPage<GroupSummary>>, GroupError> {
	Ok(Json(
		load(&state, player.id, query.into(), filter.awaiting_reply).await?,
	))
}

#[derive(Debug, FromQueryResult)]
struct RankedGroup {
	id: i32,
	kind: GroupKind,
	name: Option<String>,
	owner_id: Option<i32>,
	created_at: DateTime<FixedOffset>,
	activity: i64,
}

/// Most recently active first, keyed on the newest message's id.
async fn load(
	state: &ApiState,
	player_id: i32,
	page: Page,
	awaiting_reply: Option<bool>,
) -> Result<CursorPage<GroupSummary>, GroupError> {
	let newest_message = SelectStatement::new()
		.expr(Func::max(Expr::col((
			group_messages::Entity,
			group_messages::Column::Id,
		))))
		.from(group_messages::Entity)
		.and_where(
			Expr::col((group_messages::Entity, group_messages::Column::GroupId))
				.equals((groups::Entity, groups::Column::Id)),
		)
		.and_where(
			Expr::col((group_messages::Entity, group_messages::Column::DeletedAt))
				.is_null(),
		)
		.to_owned();
	let activity = SimpleExpr::from(Func::coalesce([
		SimpleExpr::SubQuery(None, Box::new(newest_message.into_sub_query_statement())),
		Expr::val(0_i64).into(),
	]));
	let group_id = SimpleExpr::from(Expr::col((groups::Entity, groups::Column::Id)));

	let mut select = Groups::find()
		.inner_join(GroupMembers)
		.filter(group_members::Column::UserId.eq(player_id))
		.expr_as(activity.clone(), "activity")
		.order_by(activity.clone(), Order::Desc)
		.order_by(group_id.clone(), Order::Desc)
		.limit(page.fetch_limit());
	if let Some(awaiting_reply) = awaiting_reply {
		let staff_ids = User::find()
			.filter(user::Column::MinecraftUuid.is_in(state.special_chat_targets.clone()))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|user| user.id);
		let newest_sender = SelectStatement::new()
			.column((group_messages::Entity, group_messages::Column::SenderId))
			.from(group_messages::Entity)
			.and_where(
				Expr::col((group_messages::Entity, group_messages::Column::GroupId))
					.equals((groups::Entity, groups::Column::Id)),
			)
			.and_where(
				Expr::col((group_messages::Entity, group_messages::Column::DeletedAt))
					.is_null(),
			)
			.order_by(
				(group_messages::Entity, group_messages::Column::Id),
				Order::Desc,
			)
			.limit(1)
			.to_owned();
		let newest_sender = Expr::expr(SimpleExpr::SubQuery(
			None,
			Box::new(newest_sender.into_sub_query_statement()),
		));
		select = select
			.filter(groups::Column::Kind.eq(GroupKind::Group))
			.filter(groups::Column::OwnerId.is_null())
			.filter(groups::Column::Name.is_null())
			.filter(newest_sender.clone().is_not_null())
			.filter(if awaiting_reply {
				newest_sender.is_not_in(staff_ids)
			} else {
				newest_sender.is_in(staff_ids)
			});
	}
	if let Some(cursor) = page.cursor {
		select = select.filter(Expr::tuple([activity, group_id]).lt(Expr::tuple([
			Expr::val(cursor.rank).into(),
			Expr::val(cursor.id).into(),
		])));
	}

	let rows = select
		.into_model::<RankedGroup>()
		.all(&state.database)
		.await?;
	let (rows, cursor) = split_page(rows, page, |row| Cursor {
		rank: row.activity,
		id: row.id,
	});

	let groups = rows
		.into_iter()
		.map(|row| groups::Model {
			id: row.id,
			kind: row.kind,
			name: row.name,
			owner_id: row.owner_id,
			created_at: row.created_at,
		})
		.collect();
	let items = summarize_all(state, groups, player_id).await?;

	Ok(CursorPage { items, cursor })
}
