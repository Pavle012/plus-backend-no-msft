use aide::{
	axum::{ApiRouter, routing::put_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
};
use chrono::{DateTime, Duration, FixedOffset, Utc};
use entities::{group_members, prelude::*};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use serde::{Deserialize, Serialize};

use crate::api::{
	ApiState,
	v0::{
		groups::{GroupError, OwnPlayer, require_membership},
		websocket::{send_to_owner_connections, structs::ClientBoundPacket},
	},
};

const UNTIL_TURNED_BACK_ON_SECS: i64 = 253_402_300_799;

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
enum MuteDuration {
	#[serde(rename = "1h")]
	OneHour,
	#[serde(rename = "8h")]
	EightHours,
	#[serde(rename = "forever")]
	Forever,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MuteRequest {
	duration: MuteDuration,
}

#[derive(Debug, Serialize, JsonSchema)]
struct MuteState {
	group_id: i32,
	muted_until: Option<DateTime<FixedOffset>>,
}

fn mute_doc(op: TransformOperation) -> TransformOperation {
	op.id("muteGroup")
		.summary("Mute a chat")
		.description(
			"Mutes a DM, group or party chat for the caller: `1h`, `8h` or `forever` \
			 (until they turn it back on). A forever mute reads as \
			 `9999-12-31T23:59:59Z`. Messages still count as unread. Pushes \
			 `GroupMuteChanged` to the account's connections.",
		)
		.tag("groups")
}

fn unmute_doc(op: TransformOperation) -> TransformOperation {
	op.id("unmuteGroup")
		.summary("Unmute a chat")
		.description("Pushes `GroupMuteChanged` to the account's connections.")
		.tag("groups")
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/{id}/mute",
		put_with(self::mute, self::mute_doc).delete_with(self::unmute, self::unmute_doc),
	)
}

fn until_turned_back_on() -> DateTime<Utc> {
	DateTime::from_timestamp(UNTIL_TURNED_BACK_ON_SECS, 0).unwrap_or(DateTime::<Utc>::MAX_UTC)
}

async fn set_mute(
	state: &ApiState,
	player: &entities::user::Model,
	group_id: i32,
	until: Option<DateTime<Utc>>,
) -> Result<Json<MuteState>, GroupError> {
	if state.group_change_limit.check(player.id).await.is_some() {
		return Err(GroupError::TooManyChanges);
	}
	require_membership(state, group_id, player.id).await?;
	let muted_until = until.map(|until| until.fixed_offset());
	GroupMembers::update_many()
		.col_expr(group_members::Column::MutedUntil, Expr::value(muted_until))
		.filter(group_members::Column::GroupId.eq(group_id))
		.filter(group_members::Column::UserId.eq(player.id))
		.exec(&state.database)
		.await?;

	send_to_owner_connections(&state.realtime, player.minecraft_uuid, || {
		ClientBoundPacket::GroupMuteChanged {
			group_id,
			muted_until,
		}
	})
	.await;
	Ok(Json(MuteState {
		group_id,
		muted_until,
	}))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn mute(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<i32>,
	Json(body): Json<MuteRequest>,
) -> Result<Json<MuteState>, GroupError> {
	let until = match body.duration {
		MuteDuration::OneHour => Utc::now() + Duration::hours(1),
		MuteDuration::EightHours => Utc::now() + Duration::hours(8),
		MuteDuration::Forever => until_turned_back_on(),
	};
	set_mute(&state, &player, id, Some(until)).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn unmute(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<i32>,
) -> Result<Json<MuteState>, GroupError> {
	set_mute(&state, &player, id, None).await
}
