use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::State,
	http::StatusCode,
	response::{IntoResponse, Response},
};
use entities::{
	group_members, groups,
	prelude::*,
	sea_orm_active_enums::{GroupKind, GroupMemberRole},
	user,
};
use sea_orm::{
	ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, Statement,
	TransactionTrait,
};
use crate::api::{
	ApiState,
	v0::groups::{ChatPlayer, GroupError, GroupSummary, summarize},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub(crate) enum SupportError {
	#[error("Support chats are not enabled")]
	Disabled,
	#[error("The Support account has not been set up yet")]
	AccountMissing,
	#[error("The Support account cannot open a support chat")]
	IsSupportAccount,
	#[error("Missing or invalid support bridge token")]
	Unauthorized,
	#[error("No such support group")]
	GroupMissing,
	#[error("Message content must be between 1 and {0} characters")]
	InvalidContent(usize),
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
	#[error(transparent)]
	Group(#[from] GroupError),
}

impl IntoResponse for SupportError {
	fn into_response(self) -> Response {
		if let Self::Group(error) = self {
			return error.into_response();
		}
		crate::api::error_response(
			match self {
				Self::Disabled | Self::AccountMissing => StatusCode::SERVICE_UNAVAILABLE,
				Self::IsSupportAccount => StatusCode::CONFLICT,
				Self::Unauthorized => StatusCode::UNAUTHORIZED,
				Self::GroupMissing => StatusCode::NOT_FOUND,
				Self::InvalidContent(_) => StatusCode::BAD_REQUEST,
				Self::Database(_) | Self::Group(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

/// The Support account's user row.
pub(crate) async fn support_account(
	state: &ApiState,
) -> Result<user::Model, SupportError> {
	let config = state.support.as_ref().ok_or(SupportError::Disabled)?;
	User::find()
		.filter(user::Column::MinecraftUuid.eq(config.account_uuid))
		.one(&state.database)
		.await?
		.ok_or(SupportError::AccountMissing)
}

fn support_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportChat")
		.summary("Get (or create) the player's Support chat")
		.description(
			"The player and the Support account share a single `support` group, \
			 created the first time this is called. Staff replies are bridged in \
			 as the staff member's own account or the Support account. Message it \
			 via the normal /groups endpoints.",
		)
		.tag("support")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/support", get_with(self::support, self::support_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn support(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
) -> Result<(StatusCode, Json<GroupSummary>), SupportError> {
	let support = support_account(&state).await?;
	if support.id == player.id {
		return Err(SupportError::IsSupportAccount);
	}

	let txn = state.database.begin().await?;
	txn.execute(Statement::from_sql_and_values(
		txn.get_database_backend(),
		"SELECT pg_advisory_xact_lock(hashtext('support_chat'), $1)",
		[player.id.into()],
	))
	.await?;

	if let Some(existing) = Groups::find()
		.filter(groups::Column::Kind.eq(GroupKind::Support))
		.filter(groups::Column::OwnerId.eq(player.id))
		.one(&txn)
		.await?
	{
		txn.commit().await?;
		let summary = summarize(&state, existing, player.id).await?;
		return Ok((StatusCode::OK, Json(summary)));
	}

	let group = Groups::insert(groups::ActiveModel {
		kind: Set(GroupKind::Support),
		name: Set(None),
		owner_id: Set(Some(player.id)),
		created_at: ActiveValue::NotSet,
		..Default::default()
	})
	.exec_with_returning(&txn)
	.await?;

	for (member_id, role) in [
		(player.id, GroupMemberRole::Owner),
		(support.id, GroupMemberRole::Member),
	] {
		GroupMembers::insert(group_members::ActiveModel {
			group_id: Set(group.id),
			user_id: Set(member_id),
			role: Set(role),
			joined_at: ActiveValue::NotSet,
		})
		.exec_without_returning(&txn)
		.await?;
	}

	txn.commit().await?;
	let summary = summarize(&state, group, player.id).await?;
	Ok((StatusCode::CREATED, Json(summary)))
}
