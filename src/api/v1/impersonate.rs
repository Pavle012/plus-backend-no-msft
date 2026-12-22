//! Lets administrators act as another player, mainly to try endpoints from the API docs.

use std::{
	collections::{HashMap, HashSet},
	time::Duration,
};

use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{ImpersonationMode, ImpersonationVia, StaffAccessScope},
	staff_access_log, staff_impersonations, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::{NotSet, Set},
	ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
	sea_query::Expr,
};
use serde::{Deserialize, Serialize};
use tracing::info;
use uuid::Uuid;

use crate::api::{
	ApiState, admin_error_response,
	impersonation::Impersonation,
	mcp,
	permissions::{self, Require, RequirePlayer, perm},
	v0::account::mint_impersonation_token,
	v1::staff_access::{Access, MAX_REASON_CHARS, reason, record},
};

const IMPERSONATION_TTL: Duration = Duration::from_secs(60 * 60);
const LIST_LIMIT: u64 = 100;

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum ImpersonateError {
	#[error("No player with that UUID has signed in")]
	UnknownPlayer,
	#[error(
		"Give a reason of up to {} characters. It goes in the staff access log.",
		MAX_REASON_CHARS
	)]
	ReasonRequired,
	#[error(
		"Give a separate reason of up to {} characters for allowing changes.",
		MAX_REASON_CHARS
	)]
	FullReasonRequired,
	#[error("No such sign-in")]
	UnknownImpersonation,
	#[error(
		"Only an administrator or the staff member who started this sign-in can end it"
	)]
	NotYours,
	#[error("Unable to construct token: {0}")]
	Token(#[from] pasetors::errors::Error),
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for ImpersonateError {
	fn into_response(self) -> Response {
		admin_error_response(
			match self {
				Self::UnknownPlayer | Self::UnknownImpersonation => StatusCode::NOT_FOUND,
				Self::ReasonRequired | Self::FullReasonRequired => StatusCode::BAD_REQUEST,
				Self::NotYours => StatusCode::FORBIDDEN,
				Self::Token(_) | Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ImpersonationRequest {
	reason: String,
	#[serde(default)]
	mode: Option<ImpersonationMode>,
	#[serde(default)]
	full_reason: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ImpersonationToken {
	token: String,
	expires_at: DateTime<Utc>,
	impersonation_id: Uuid,
	mode: ImpersonationMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListQuery {
	active: Option<bool>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct PersonRef {
	uuid: Uuid,
	username: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ImpersonationView {
	id: Uuid,
	staff: Option<PersonRef>,
	target: Option<PersonRef>,
	mode: ImpersonationMode,
	reason: String,
	full_reason: Option<String>,
	via: ImpersonationVia,
	started_at: DateTime<FixedOffset>,
	expires_at: DateTime<FixedOffset>,
	ended_at: Option<DateTime<FixedOffset>>,
	ended_by: Option<PersonRef>,
	active: bool,
}

fn doc(op: TransformOperation) -> TransformOperation {
	op.id("impersonatePlayer")
		.summary("Mint a token to act as a player")
		.description(
			"Mints a one hour bearer token for the player, carrying none of their \
			 roles, for trying endpoints as them. `reason` is required and goes in the \
			 staff access log. `mode` is `read_only` (the default), which refuses every \
			 write with 403 `impersonation_read_only`, or `full`, which needs its own \
			 `full_reason`. Account deletion, checkout, gift code redemption, linking \
			 accounts and minting other tokens answer 403 `impersonation_blocked` in \
			 both modes, and so does setting the player's status or custom status in `full`. The token names the staff member and stops working once ended. \
			 Its websocket never shows the player as online and never moves read markers, \
			 and in `read_only` it refuses packets that write. Requires `ADMINISTRATOR`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("A reason is missing or too long")
		})
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listImpersonations")
		.summary("List staff sign-ins as players")
		.description(
			"Newest first, at most 100. `active=true` keeps the ones still running, \
			 `active=false` the ones that ended or expired. Requires `ADMINISTRATOR`.",
		)
		.tag("players")
}

fn end_doc(op: TransformOperation) -> TransformOperation {
	op.id("endImpersonation")
		.summary("End a staff sign-in as a player now")
		.description(
			"The token stops working at once and its websockets close. Ending one that \
			 already ended changes nothing. Requires `ADMINISTRATOR`, or being the staff \
			 member who started it.",
		)
		.tag("players")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/players/{uuid}/impersonate",
			post_with(self::impersonate, self::doc),
		)
		.api_route("/admin/impersonations", get_with(self::list, self::list_doc))
		.api_route(
			"/admin/impersonations/{id}",
			delete_with(self::end, self::end_doc),
		)
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn impersonate(
	State(state): State<ApiState>,
	RequirePlayer(admin): RequirePlayer<{ perm::ADMINISTRATOR }>,
	Path(uuid): Path<Uuid>,
	Json(body): Json<ImpersonationRequest>,
) -> Result<Json<ImpersonationToken>, ImpersonateError> {
	let reason = reason(Some(&body.reason)).ok_or(ImpersonateError::ReasonRequired)?;
	let mode = body.mode.unwrap_or(ImpersonationMode::ReadOnly);
	let full_reason = match mode {
		ImpersonationMode::ReadOnly => None,
		ImpersonationMode::Full => Some(
			self::reason(body.full_reason.as_deref())
				.ok_or(ImpersonateError::FullReasonRequired)?,
		),
	};
	let target = User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(&state.database)
		.await?
		.ok_or(ImpersonateError::UnknownPlayer)?;

	let impersonation = Impersonation {
		id: Uuid::now_v7(),
		staff_id: admin.id,
		mode,
	};
	let via = if mcp::audit::active() {
		ImpersonationVia::Mcp
	} else {
		ImpersonationVia::Panel
	};
	let expires_at = Utc::now() + IMPERSONATION_TTL;
	let token = mint_impersonation_token(
		&state,
		target.minecraft_uuid,
		IMPERSONATION_TTL,
		&impersonation,
	)?;

	let txn = state.database.begin().await?;
	StaffImpersonations::insert(staff_impersonations::ActiveModel {
		id: Set(impersonation.id),
		staff_user_id: Set(Some(admin.id)),
		target_user_id: Set(Some(target.id)),
		mode: Set(mode),
		reason: Set(reason.clone()),
		full_reason: Set(full_reason.clone()),
		via: Set(via),
		started_at: NotSet,
		expires_at: Set(expires_at.fixed_offset()),
		ended_at: Set(None),
		ended_by: Set(None),
	})
	.exec_without_returning(&txn)
	.await?;
	record(
		&txn,
		StaffAccessScope::Impersonation,
		Access {
			staff_id: Some(admin.id),
			target_id: Some(target.id),
			reason: Some(reason),
			impersonation_id: Some(impersonation.id),
			mode: Some(mode),
			full_reason,
			..Access::default()
		},
	)
	.await?;
	txn.commit().await?;

	info!(
		admin = %admin.minecraft_uuid,
		target = %target.minecraft_uuid,
		impersonation = %impersonation.id,
		?mode,
		"Minted an impersonation token"
	);
	Ok(Json(ImpersonationToken {
		token,
		expires_at,
		impersonation_id: impersonation.id,
		mode,
	}))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::ADMINISTRATOR }>,
	Query(query): Query<ListQuery>,
) -> Result<Json<Vec<ImpersonationView>>, ImpersonateError> {
	let now = Utc::now();
	let mut select = StaffImpersonations::find();
	match query.active {
		Some(true) => {
			select = select
				.filter(staff_impersonations::Column::EndedAt.is_null())
				.filter(staff_impersonations::Column::ExpiresAt.gt(now));
		}
		Some(false) => {
			select = select.filter(
				staff_impersonations::Column::EndedAt
					.is_not_null()
					.or(staff_impersonations::Column::ExpiresAt.lte(now)),
			);
		}
		None => {}
	}
	let rows = select
		.order_by_desc(staff_impersonations::Column::StartedAt)
		.order_by_desc(staff_impersonations::Column::Id)
		.limit(LIST_LIMIT)
		.all(&state.database)
		.await?;

	let ids: HashSet<i32> = rows
		.iter()
		.flat_map(|row| [row.staff_user_id, row.target_user_id, row.ended_by])
		.flatten()
		.collect();
	let people: HashMap<i32, PersonRef> = if ids.is_empty() {
		HashMap::new()
	} else {
		User::find()
			.filter(user::Column::Id.is_in(ids))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|user| {
				(
					user.id,
					PersonRef {
						uuid: user.minecraft_uuid,
						username: user.username,
					},
				)
			})
			.collect()
	};
	let person = |id: Option<i32>| id.and_then(|id| people.get(&id).cloned());

	Ok(Json(
		rows.into_iter()
			.map(|row| ImpersonationView {
				active: row.ended_at.is_none() && row.expires_at > now,
				id: row.id,
				staff: person(row.staff_user_id),
				target: person(row.target_user_id),
				mode: row.mode,
				reason: row.reason,
				full_reason: row.full_reason,
				via: row.via,
				started_at: row.started_at,
				expires_at: row.expires_at,
				ended_at: row.ended_at,
				ended_by: person(row.ended_by),
			})
			.collect(),
	))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn end(
	State(state): State<ApiState>,
	RequirePlayer(staff): RequirePlayer<0>,
	Path(id): Path<Uuid>,
) -> Result<StatusCode, ImpersonateError> {
	let row = StaffImpersonations::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(ImpersonateError::UnknownImpersonation)?;
	if row.staff_user_id != Some(staff.id) {
		let roles = permissions::roles_of(&state.database, staff.id).await?;
		if !permissions::has(permissions::union(&roles), perm::ADMINISTRATOR) {
			return Err(ImpersonateError::NotYours);
		}
	}
	let ended_by = Some(staff.id);

	if row.ended_at.is_none() {
		let now = Utc::now().fixed_offset();
		let txn = state.database.begin().await?;
		StaffImpersonations::update_many()
			.col_expr(staff_impersonations::Column::EndedAt, Expr::value(now))
			.col_expr(staff_impersonations::Column::EndedBy, Expr::value(ended_by))
			.filter(staff_impersonations::Column::Id.eq(id))
			.filter(staff_impersonations::Column::EndedAt.is_null())
			.exec(&txn)
			.await?;
		StaffAccessLog::update_many()
			.col_expr(staff_access_log::Column::EndedAt, Expr::value(now))
			.filter(staff_access_log::Column::ImpersonationId.eq(id))
			.filter(staff_access_log::Column::EndedAt.is_null())
			.exec(&txn)
			.await?;
		txn.commit().await?;
		info!(impersonation = %id, "Ended an impersonation");
	}
	state.impersonations.end(id).await;

	Ok(StatusCode::NO_CONTENT)
}
