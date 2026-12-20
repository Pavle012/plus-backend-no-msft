use std::collections::{BTreeSet, HashMap, HashSet, hash_map::Entry};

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
use chrono::{DateTime, Duration, FixedOffset, Utc};
use entities::{
	group_members, group_message_edits, group_messages,
	prelude::*,
	report_messages, reports,
	sea_orm_active_enums::{GroupKind, ReportPlace, ReportReason, StaffAccessScope},
	user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::{NotSet, Set},
	ColumnTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
	TransactionTrait,
};
use serde::{Deserialize, Serialize};
use serde_json::{from_value, to_value};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		message_privacy::{open, seal_if_plain},
		permissions::{Require, perm},
		v0::{account::AuthenticatedPlayer, social::SocialApiError},
		v1::staff_access::{Access, record},
	},
	utils::pagination::{Cursor, CursorPage, Page, keyset_by_id, split_page},
};

const MAX_MESSAGES: usize = 50;
const MAX_NOTE_CHARS: usize = 1000;
const CONTEXT_EACH_SIDE: u64 = 10;
const MAX_CONTEXT: usize = 100;
const WEEK_DAYS: i64 = 7;

#[derive(Debug, Deserialize, JsonSchema)]
struct ReportRequest {
	target_player: Option<Uuid>,
	group_id: Option<i32>,
	#[serde(default)]
	message_ids: Vec<i64>,
	lfg_card_id: Option<Uuid>,
	reason: ReportReason,
	#[serde(default)]
	note: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReportCreated {
	id: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct EditVersion {
	content: String,
	replaced_at: DateTime<FixedOffset>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReportSummary {
	id: i32,
	reporter: Option<Uuid>,
	target: Option<Uuid>,
	group_id: Option<i32>,
	group: Option<ReportedGroup>,
	lfg_card_id: Option<Uuid>,
	#[serde(rename = "where")]
	place: ReportPlace,
	reason: ReportReason,
	note: String,
	message_count: u64,
	created_at: DateTime<FixedOffset>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReportPage {
	#[serde(flatten)]
	page: CursorPage<ReportSummary>,
	this_week: u64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct ReportedGroup {
	id: Option<i32>,
	kind: GroupKind,
	name: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReportedMessage {
	message_id: i64,
	sender: Option<Uuid>,
	sent_at: DateTime<FixedOffset>,
	edited_at: Option<DateTime<FixedOffset>>,
	deleted_at: Option<DateTime<FixedOffset>>,
	content: String,
	edits: Vec<EditVersion>,
	is_context: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReportDetail {
	#[serde(flatten)]
	summary: ReportSummary,
	messages: Vec<ReportedMessage>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReportListQuery {
	#[schemars(with = "Option<String>")]
	cursor: Option<Cursor>,
	limit: Option<u64>,
	reason: Option<ReportReason>,
	target: Option<Uuid>,
	#[serde(rename = "where")]
	place: Option<ReportPlace>,
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createReport")
		.summary("Report a player, messages or a looking-for-group card")
		.description(
			"Needs at least one of `target_player`, `message_ids` or `lfg_card_id`. \
			 Messages must come from one chat the caller is in; their content and every \
			 earlier version are copied into the report, with the 10 messages before and \
			 after each one as context (at most 100). A deleted message can be \
			 reported until its content is erased, 30 days after deletion (410 \
			 `message_unavailable` after that). `reason` is one of `harassment`, \
			 `hate_speech`, `spam`, `inappropriate_profile` or `other`. Limited to 3 an \
			 hour; the 429 carries `retry_after` in seconds.",
		)
		.tag("reports")
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminListReports")
		.summary("List player reports")
		.description(
			"Newest first, optionally filtered by `reason`, `target` or `where` \
			 (`chat` for group and party chats, `dm`, `lfg` or `profile`). Each report \
			 names its chat in `group`, as it was when reported, and where it came from \
			 in `where`; `group.id` is null once the chat is gone. `this_week` \
			 counts the reports from the last 7 days that match the same filters. \
			 Requires `VIEW_REPORTS`.",
		)
		.tag("reports")
}

fn view_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminViewReport")
		.summary("View a player report")
		.description(
			"The report with the messages it captured, including deleted ones and every \
			 earlier version of edited ones. Messages copied as context around the \
			 reported ones have `is_context`. Requires `VIEW_REPORTS`.",
		)
		.tag("reports")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/reports", post_with(self::create, self::create_doc))
		.api_route("/admin/reports", get_with(self::list, self::list_doc))
		.api_route("/admin/reports/{id}", get_with(self::view, self::view_doc))
}

struct Snapshot {
	message: group_messages::Model,
	edits: Vec<EditVersion>,
	is_context: bool,
}

async fn capture_context(
	state: &ApiState,
	group_id: i32,
	ticked: &BTreeSet<i64>,
) -> Result<Vec<group_messages::Model>, DbErr> {
	let mut nearest = HashMap::<i64, (usize, group_messages::Model)>::new();
	for &id in ticked {
		let before = GroupMessages::find()
			.filter(group_messages::Column::GroupId.eq(group_id))
			.filter(group_messages::Column::Id.lt(id))
			.order_by_desc(group_messages::Column::Id)
			.limit(CONTEXT_EACH_SIDE)
			.all(&state.database)
			.await?;
		let after = GroupMessages::find()
			.filter(group_messages::Column::GroupId.eq(group_id))
			.filter(group_messages::Column::Id.gt(id))
			.order_by_asc(group_messages::Column::Id)
			.limit(CONTEXT_EACH_SIDE)
			.all(&state.database)
			.await?;
		for (distance, message) in before.into_iter().enumerate().chain(after.into_iter().enumerate()) {
			if ticked.contains(&message.id) {
				continue;
			}
			match nearest.entry(message.id) {
				Entry::Occupied(mut entry) => {
					let closest = &mut entry.get_mut().0;
					*closest = (*closest).min(distance);
				}
				Entry::Vacant(entry) => {
					entry.insert((distance, message));
				}
			}
		}
	}
	let mut rows = nearest.into_values().collect::<Vec<_>>();
	rows.sort_by_key(|(distance, message)| (*distance, message.id));
	rows.truncate(MAX_CONTEXT);
	Ok(rows.into_iter().map(|(_, message)| message).collect())
}

async fn capture_messages(
	state: &ApiState,
	reporter_id: i32,
	group_id: Option<i32>,
	message_ids: &BTreeSet<i64>,
) -> Result<(Option<i32>, Vec<Snapshot>), SocialApiError> {
	if message_ids.is_empty() {
		return Ok((group_id, Vec::new()));
	}

	let messages = GroupMessages::find()
		.filter(group_messages::Column::Id.is_in(message_ids.iter().copied()))
		.all(&state.database)
		.await?;
	if messages.len() != message_ids.len() {
		return Err(SocialApiError::NotFound);
	}
	let groups = messages
		.iter()
		.map(|message| message.group_id)
		.collect::<HashSet<_>>();
	let [message_group] = groups.into_iter().collect::<Vec<_>>()[..] else {
		return Err(SocialApiError::invalid(
			"Reported messages must come from one chat",
		));
	};
	if group_id.is_some_and(|group_id| group_id != message_group) {
		return Err(SocialApiError::NotFound);
	}
	let member = GroupMembers::find()
		.filter(group_members::Column::GroupId.eq(message_group))
		.filter(group_members::Column::UserId.eq(reporter_id))
		.one(&state.database)
		.await?;
	if member.is_none() {
		return Err(SocialApiError::NotFound);
	}

	let retention = Duration::seconds(
		i64::try_from(state.settings.get().chat.deleted_content_retention_secs)
			.unwrap_or(i64::MAX),
	);
	let now = Utc::now();
	for message in &messages {
		if message.sender_id == reporter_id {
			return Err(SocialApiError::invalid(
				"You can't report your own messages",
			));
		}
		let erased = message.deleted_at.is_some_and(|deleted_at| {
			message.content.is_empty() || now - deleted_at.with_timezone(&Utc) > retention
		});
		if erased {
			return Err(SocialApiError::Gone {
				code: "message_unavailable",
				message:
					"That message was deleted more than 30 days ago, so it can't be \
				          reported anymore."
						.to_owned(),
			});
		}
	}

	let mut edits = HashMap::<i64, Vec<EditVersion>>::new();
	for edit in GroupMessageEdits::find()
		.filter(group_message_edits::Column::MessageId.is_in(message_ids.iter().copied()))
		.order_by_asc(group_message_edits::Column::ReplacedAt)
		.order_by_asc(group_message_edits::Column::Id)
		.all(&state.database)
		.await?
	{
		edits.entry(edit.message_id).or_default().push(EditVersion {
			content: seal_if_plain(state, edit.content),
			replaced_at: edit.replaced_at,
		});
	}

	let context = capture_context(state, message_group, message_ids)
		.await?
		.into_iter()
		.map(|mut message| {
			let blanked = message.deleted_at.is_some_and(|deleted_at| {
				now - deleted_at.with_timezone(&Utc) > retention
			});
			if blanked {
				message.content.clear();
			}
			Snapshot {
				message,
				edits: Vec::new(),
				is_context: true,
			}
		});

	Ok((
		Some(message_group),
		messages
			.into_iter()
			.map(|message| Snapshot {
				edits: edits.remove(&message.id).unwrap_or_default(),
				message,
				is_context: false,
			})
			.chain(context)
			.collect(),
	))
}

#[tracing::instrument(level = "debug", skip(state, body), fields(reason = ?body.reason))]
async fn create(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Json(body): Json<ReportRequest>,
) -> Result<(StatusCode, Json<ReportCreated>), SocialApiError> {
	let message_ids = body.message_ids.iter().copied().collect::<BTreeSet<_>>();
	if body.target_player.is_none()
		&& message_ids.is_empty()
		&& body.lfg_card_id.is_none()
	{
		return Err(SocialApiError::invalid(
			"Pick a player, messages or a card to report",
		));
	}
	if message_ids.len() > MAX_MESSAGES {
		return Err(SocialApiError::invalid(format!(
			"You can report up to {MAX_MESSAGES} messages at once"
		)));
	}
	let note = body.note.trim();
	if note.chars().count() > MAX_NOTE_CHARS {
		return Err(SocialApiError::invalid(format!(
			"Keep the note under {MAX_NOTE_CHARS} characters"
		)));
	}

	let target_id = match body.target_player {
		Some(uuid) => {
			let target = User::find()
				.filter(user::Column::MinecraftUuid.eq(uuid))
				.one(&state.database)
				.await?
				.ok_or(SocialApiError::NotFound)?;
			if target.id == player.id {
				return Err(SocialApiError::invalid("You can't report yourself"));
			}
			Some(target.id)
		}
		None => None,
	};

	let (group_id, snapshots) =
		capture_messages(&state, player.id, body.group_id, &message_ids).await?;
	let group = match group_id {
		Some(id) => Some(
			Groups::find_by_id(id)
				.one(&state.database)
				.await?
				.ok_or(SocialApiError::NotFound)?,
		),
		None => None,
	};
	let place = match (&body.lfg_card_id, &group) {
		(Some(_), _) => ReportPlace::Lfg,
		(None, Some(group)) if group.kind == GroupKind::Dm => ReportPlace::Dm,
		(None, Some(_)) => ReportPlace::Chat,
		(None, None) => ReportPlace::Profile,
	};
	let target_id = target_id.or_else(|| {
		let senders = snapshots
			.iter()
			.filter(|snapshot| !snapshot.is_context)
			.map(|snapshot| snapshot.message.sender_id)
			.collect::<HashSet<_>>();
		(senders.len() == 1)
			.then(|| senders.into_iter().next())
			.flatten()
	});

	if let Some(wait) = state.report_limit.check(player.id).await {
		let minutes = wait.as_secs().div_ceil(60).max(1);
		return Err(SocialApiError::RateLimited {
			message: format!(
				"You can send 3 reports an hour. Try again in {minutes} minutes."
			),
			retry_after: wait,
		});
	}

	let txn = state.database.begin().await?;
	let report = Reports::insert(reports::ActiveModel {
		id: NotSet,
		reporter_id: Set(Some(player.id)),
		target_id: Set(target_id),
		group_id: Set(group_id),
		lfg_card_id: Set(body.lfg_card_id),
		reason: Set(body.reason),
		note: Set(note.to_owned()),
		created_at: NotSet,
		place: Set(place),
		group_kind: Set(group.as_ref().map(|group| group.kind.clone())),
		group_name: Set(group.and_then(|group| group.name)),
	})
	.exec_with_returning(&txn)
	.await?;
	if !snapshots.is_empty() {
		ReportMessages::insert_many(snapshots.into_iter().map(|snapshot| {
			report_messages::ActiveModel {
				id: NotSet,
				report_id: Set(report.id),
				message_id: Set(snapshot.message.id),
				sender_id: Set(Some(snapshot.message.sender_id)),
				sent_at: Set(snapshot.message.sent_at),
				edited_at: Set(snapshot.message.edited_at),
				deleted_at: Set(snapshot.message.deleted_at),
				content: Set(seal_if_plain(&state, snapshot.message.content)),
				edits: Set(to_value(snapshot.edits).unwrap_or_default()),
				is_context: Set(snapshot.is_context),
			}
		}))
		.exec_without_returning(&txn)
		.await?;
	}
	txn.commit().await?;

	Ok((StatusCode::CREATED, Json(ReportCreated { id: report.id })))
}

async fn uuids_of(
	state: &ApiState,
	ids: impl IntoIterator<Item = i32>,
) -> Result<HashMap<i32, Uuid>, SocialApiError> {
	let ids = ids.into_iter().collect::<HashSet<_>>();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(User::find()
		.filter(user::Column::Id.is_in(ids))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|user| (user.id, user.minecraft_uuid))
		.collect())
}

async fn summarize(
	state: &ApiState,
	rows: Vec<reports::Model>,
) -> Result<Vec<ReportSummary>, SocialApiError> {
	let users = uuids_of(
		state,
		rows.iter()
			.flat_map(|row| row.reporter_id.into_iter().chain(row.target_id)),
	)
	.await?;
	let message_counts: HashMap<i32, i64> = ReportMessages::find()
		.filter(report_messages::Column::ReportId.is_in(rows.iter().map(|row| row.id)))
		.filter(report_messages::Column::IsContext.eq(false))
		.select_only()
		.column(report_messages::Column::ReportId)
		.column_as(report_messages::Column::Id.count(), "messages")
		.group_by(report_messages::Column::ReportId)
		.into_tuple::<(i32, i64)>()
		.all(&state.database)
		.await?
		.into_iter()
		.collect();
	let mut summaries = Vec::with_capacity(rows.len());
	for row in rows {
		summaries.push(ReportSummary {
			id: row.id,
			reporter: row.reporter_id.and_then(|id| users.get(&id).copied()),
			target: row.target_id.and_then(|id| users.get(&id).copied()),
			group_id: row.group_id,
			place: row.place,
			group: row.group_kind.map(|kind| ReportedGroup {
				id: row.group_id,
				kind,
				name: row.group_name,
			}),
			lfg_card_id: row.lfg_card_id,
			reason: row.reason,
			note: row.note,
			message_count: message_counts
				.get(&row.id)
				.map_or(0, |count| count.unsigned_abs()),
			created_at: row.created_at,
		});
	}
	Ok(summaries)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::VIEW_REPORTS }>,
	Query(query): Query<ReportListQuery>,
) -> Result<Json<ReportPage>, SocialApiError> {
	let page = Page::new(query.cursor, query.limit);
	let mut select = Reports::find();
	if let Some(reason) = query.reason {
		select = select.filter(reports::Column::Reason.eq(reason));
	}
	if let Some(target) = query.target {
		let target = User::find()
			.filter(user::Column::MinecraftUuid.eq(target))
			.one(&state.database)
			.await?;
		let Some(target) = target else {
			return Ok(Json(ReportPage {
				page: CursorPage {
					items: Vec::new(),
					cursor: None,
				},
				this_week: 0,
			}));
		};
		select = select.filter(reports::Column::TargetId.eq(target.id));
	}
	if let Some(place) = query.place {
		select = select.filter(reports::Column::Place.eq(place));
	}

	let this_week = select
		.clone()
		.filter(reports::Column::CreatedAt.gte(Utc::now() - Duration::days(WEEK_DAYS)))
		.count(&state.database)
		.await?;
	let rows = keyset_by_id(select, reports::Column::Id, page)
		.all(&state.database)
		.await?;
	let (rows, cursor) = split_page(rows, page, |row| Cursor::id(row.id));
	Ok(Json(ReportPage {
		page: CursorPage {
			items: summarize(&state, rows).await?,
			cursor,
		},
		this_week,
	}))
}

#[tracing::instrument(level = "debug", skip(state, auth))]
async fn view(
	State(state): State<ApiState>,
	auth: Require<{ perm::VIEW_REPORTS }>,
	Path(id): Path<i32>,
) -> Result<Json<ReportDetail>, SocialApiError> {
	let report = Reports::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(SocialApiError::NotFound)?;
	record(
		&state.database,
		StaffAccessScope::Report,
		Access {
			target_id: report.target_id,
			group_id: report.group_id,
			report_id: Some(report.id),
			..Access::by(&auth.0)
		},
	)
	.await?;

	let rows = ReportMessages::find()
		.filter(report_messages::Column::ReportId.eq(report.id))
		.order_by_asc(report_messages::Column::SentAt)
		.all(&state.database)
		.await?;
	let senders = uuids_of(&state, rows.iter().filter_map(|row| row.sender_id)).await?;
	let messages = rows
		.into_iter()
		.map(|row| ReportedMessage {
			message_id: row.message_id,
			sender: row.sender_id.and_then(|id| senders.get(&id).copied()),
			sent_at: row.sent_at,
			edited_at: row.edited_at,
			deleted_at: row.deleted_at,
			content: open(&state, &row.content),
			edits: from_value::<Vec<EditVersion>>(row.edits)
				.unwrap_or_default()
				.into_iter()
				.map(|edit| EditVersion {
					content: open(&state, &edit.content),
					..edit
				})
				.collect(),
			is_context: row.is_context,
		})
		.collect();

	let summary = summarize(&state, vec![report])
		.await?
		.pop()
		.ok_or(SocialApiError::NotFound)?;
	Ok(Json(ReportDetail { summary, messages }))
}
