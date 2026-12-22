use std::collections::{HashMap, HashSet};

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Query, State},
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	api_token,
	prelude::*,
	sea_orm_active_enums::{AuditVia, ImpersonationMode, StaffAccessScope},
	staff_access_log, staff_impersonations, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::{NotSet, Set},
	ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
	api::{
		ApiState, mcp,
		permissions::{Caller, Require, perm},
		v0::social::SocialApiError,
	},
	utils::pagination::{Cursor, CursorPage, Page, keyset_by_id, split_page},
};

pub(crate) const MAX_REASON_CHARS: usize = 500;

pub(crate) fn reason(raw: Option<&str>) -> Option<String> {
	let reason = raw?.trim();
	(!reason.is_empty() && reason.chars().count() <= MAX_REASON_CHARS)
		.then(|| reason.to_owned())
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Access {
	pub(crate) staff_id: Option<i32>,
	pub(crate) api_token_id: Option<i32>,
	pub(crate) target_id: Option<i32>,
	pub(crate) reason: Option<String>,
	pub(crate) group_id: Option<i32>,
	pub(crate) message_id: Option<i64>,
	pub(crate) report_id: Option<i32>,
	pub(crate) impersonation_id: Option<Uuid>,
	pub(crate) mode: Option<ImpersonationMode>,
	pub(crate) full_reason: Option<String>,
}

impl Access {
	pub(crate) fn by(caller: &Caller) -> Self {
		match caller {
			Caller::Player(player) => Self {
				staff_id: Some(player.id),
				..Self::default()
			},
			Caller::Key { id, .. } => Self {
				api_token_id: Some(*id),
				..Self::default()
			},
		}
	}
}

pub(crate) async fn record(
	db: &impl ConnectionTrait,
	scope: StaffAccessScope,
	access: Access,
) -> Result<(), DbErr> {
	let via = if mcp::audit::active() {
		AuditVia::Mcp
	} else if access.api_token_id.is_some() {
		AuditVia::Api
	} else {
		AuditVia::Panel
	};
	StaffAccessLog::insert(staff_access_log::ActiveModel {
		id: NotSet,
		staff_id: Set(access.staff_id),
		api_token_id: Set(access.api_token_id),
		target_id: Set(access.target_id),
		scope: Set(scope),
		reason: Set(access.reason),
		group_id: Set(access.group_id),
		message_id: Set(access.message_id),
		report_id: Set(access.report_id),
		created_at: NotSet,
		impersonation_id: Set(access.impersonation_id),
		mode: Set(access.mode),
		full_reason: Set(access.full_reason),
		ended_at: NotSet,
		via: Set(Some(via)),
	})
	.exec_without_returning(db)
	.await?;
	Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AccessQuery {
	#[schemars(with = "Option<String>")]
	cursor: Option<Cursor>,
	limit: Option<u64>,
	staff: Option<Uuid>,
	target: Option<Uuid>,
	scope: Option<StaffAccessScope>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct AccessEntry {
	id: i32,
	staff: Option<Uuid>,
	api_token: Option<String>,
	target: Option<Uuid>,
	scope: StaffAccessScope,
	reason: Option<String>,
	group_id: Option<i32>,
	message_id: Option<i64>,
	report_id: Option<i32>,
	impersonation_id: Option<Uuid>,
	mode: Option<ImpersonationMode>,
	full_reason: Option<String>,
	ended_at: Option<DateTime<FixedOffset>>,
	at: DateTime<FixedOffset>,
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listStaffAccess")
		.summary("List staff access to players' chats and accounts")
		.description(
			"Newest first. Each row is one impersonation, one message history view or \
			 one report view, with who did it (a dashboard player or an API token), the \
			 player it concerned and the reason given. Report views carry the report \
			 instead of a reason. Impersonations also carry their mode, the separate \
			 reason for full mode and when they ended. Filter by `staff`, `target` or \
			 `scope`. Requires `ADMINISTRATOR`.",
		)
		.tag("moderation")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/admin/staff-access", get_with(self::list, self::list_doc))
}

async fn user_id(state: &ApiState, uuid: Uuid) -> Result<Option<i32>, DbErr> {
	Ok(User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(&state.database)
		.await?
		.map(|user| user.id))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::ADMINISTRATOR }>,
	Query(query): Query<AccessQuery>,
) -> Result<Json<CursorPage<AccessEntry>>, SocialApiError> {
	let empty = || {
		Ok(Json(CursorPage {
			items: Vec::new(),
			cursor: None,
		}))
	};
	let page = Page::new(query.cursor, query.limit);
	let mut select = StaffAccessLog::find();
	if let Some(scope) = query.scope {
		select = select.filter(staff_access_log::Column::Scope.eq(scope));
	}
	if let Some(staff) = query.staff {
		let Some(staff) = user_id(&state, staff).await? else {
			return empty();
		};
		select = select.filter(staff_access_log::Column::StaffId.eq(staff));
	}
	if let Some(target) = query.target {
		let Some(target) = user_id(&state, target).await? else {
			return empty();
		};
		select = select.filter(staff_access_log::Column::TargetId.eq(target));
	}

	let rows = keyset_by_id(select, staff_access_log::Column::Id, page)
		.all(&state.database)
		.await?;
	let (rows, cursor) = split_page(rows, page, |row| Cursor::id(row.id));

	let user_ids: HashSet<i32> = rows
		.iter()
		.flat_map(|row| [row.staff_id, row.target_id])
		.flatten()
		.collect();
	let uuids: HashMap<i32, Uuid> = if user_ids.is_empty() {
		HashMap::new()
	} else {
		User::find()
			.filter(user::Column::Id.is_in(user_ids))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|user| (user.id, user.minecraft_uuid))
			.collect()
	};
	let token_ids: HashSet<i32> =
		rows.iter().filter_map(|row| row.api_token_id).collect();
	let labels: HashMap<i32, String> = if token_ids.is_empty() {
		HashMap::new()
	} else {
		ApiToken::find()
			.filter(api_token::Column::Id.is_in(token_ids))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|token| (token.id, token.label))
			.collect()
	};
	let sign_in_ids: HashSet<Uuid> =
		rows.iter().filter_map(|row| row.impersonation_id).collect();
	let now = Utc::now();
	let sign_ins_ended: HashMap<Uuid, DateTime<FixedOffset>> = if sign_in_ids.is_empty() {
		HashMap::new()
	} else {
		StaffImpersonations::find()
			.filter(staff_impersonations::Column::Id.is_in(sign_in_ids))
			.all(&state.database)
			.await?
			.into_iter()
			.filter_map(|sign_in| {
				let ended_at = sign_in
					.ended_at
					.or((sign_in.expires_at <= now).then_some(sign_in.expires_at))?;
				Some((sign_in.id, ended_at))
			})
			.collect()
	};

	let items = rows
		.into_iter()
		.map(|row| AccessEntry {
			id: row.id,
			staff: row.staff_id.and_then(|id| uuids.get(&id).copied()),
			api_token: row.api_token_id.and_then(|id| labels.get(&id).cloned()),
			target: row.target_id.and_then(|id| uuids.get(&id).copied()),
			scope: row.scope,
			reason: row.reason,
			group_id: row.group_id,
			message_id: row.message_id,
			report_id: row.report_id,
			impersonation_id: row.impersonation_id,
			mode: row.mode,
			full_reason: row.full_reason,
			ended_at: row.ended_at.or_else(|| {
				row.impersonation_id.and_then(|id| sign_ins_ended.get(&id).copied())
			}),
			at: row.created_at,
		})
		.collect();
	Ok(Json(CursorPage { items, cursor }))
}
