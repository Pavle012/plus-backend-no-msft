use std::collections::HashMap;

use aide::{OperationIo, transform::TransformOperation};
use axum::{
	Json,
	extract::{Query, State},
	http::StatusCode,
	response::IntoResponse,
};
use entities::{
	prelude::*,
	sea_orm_active_enums::{TransactionProvider, TransactionStatus},
	transaction, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, EntityTrait, QueryFilter, QuerySelect,
	sea_query::extension::postgres::PgFunc,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions,
	v0::account::{AuthenticatedPlayer, TokenAccess},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum TransactionsError {
	#[error("Authenticated player does not have permission")]
	Forbidden,
	#[error("The requested player does not exist")]
	PlayerMissing,
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for TransactionsError {
	fn into_response(self) -> axum::response::Response {
		crate::api::error_response(
			match self {
				Self::Forbidden => StatusCode::FORBIDDEN,
				Self::PlayerMissing => StatusCode::NOT_FOUND,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

pub fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("getPlayerTransactions")
		.summary("Get player transactions")
		.description("Lists transactions for the authenticated player or for another player when the caller is elevated.")
		.tag("transactions")
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TransactionsQuery {
	#[serde(default)]
	player: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct TransactionInfo {
	id: i32,
	provider: TransactionProvider,
	provider_transaction_id: Option<String>,
	status: TransactionStatus,
	raw_metadata: serde_json::Value,
	/// What PayNow charged, after any sale or coupon it applied.
	amount_minor: Option<i64>,
	currency: Option<String>,
	/// What PayNow took off that charge, in the same minor units.
	discount_minor: Option<i64>,
	buyer: Option<Uuid>,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct TransactionsResponse {
	transactions: Vec<TransactionInfo>,
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	AuthenticatedPlayer(authenticated): AuthenticatedPlayer,
	access: TokenAccess,
	Query(query): Query<TransactionsQuery>,
) -> Result<Json<TransactionsResponse>, TransactionsError> {
	let target_uuid = query.player.unwrap_or(authenticated.minecraft_uuid);
	// Someone else's purchases need VIEW_PLAYERS through the dashboard.
	if target_uuid != authenticated.minecraft_uuid
		&& (access != TokenAccess::Dashboard
			|| !permissions::has(
			permissions::union(
				&permissions::roles_of(&state.database, authenticated.id).await?,
			),
			permissions::perm::VIEW_PLAYERS,
		)) {
		return Err(TransactionsError::Forbidden);
	}

	let Some(player) = User::find()
		.filter(user::Column::MinecraftUuid.eq(target_uuid))
		.one(&state.database)
		.await?
	else {
		return Err(TransactionsError::PlayerMissing);
	};

	let transactions_raw = Transaction::find()
		.filter(transaction::Column::PlayerId.eq(player.id))
		.all(&state.database)
		.await?;

	let buyer_ids = transactions_raw.iter().filter_map(|row| row.buyer).collect::<Vec<_>>();
	let buyers = if buyer_ids.is_empty() {
		HashMap::new()
	} else {
		User::find()
			.select_only()
			.columns([user::Column::Id, user::Column::MinecraftUuid])
			.filter(user::Column::Id.into_expr().eq(PgFunc::any(buyer_ids)))
			.into_tuple::<(i32, Uuid)>()
			.all(&state.database)
			.await?
			.into_iter()
			.collect::<HashMap<_, _>>()
	};

	let transactions = transactions_raw
		.into_iter()
		.map(|transaction| TransactionInfo {
			id: transaction.id,
			provider: transaction.provider,
			provider_transaction_id: transaction.provider_transaction_id,
			status: transaction.status,
			raw_metadata: transaction.raw_metadata,
			buyer: transaction.buyer.and_then(|id| buyers.get(&id).copied()),
			amount_minor: transaction
				.amount_minor
				.filter(|_| transaction.buyer.is_none_or(|id| id == player.id)),
			currency: transaction
				.currency
				.filter(|_| transaction.buyer.is_none_or(|id| id == player.id)),
			discount_minor: transaction
				.discount_minor
				.filter(|_| transaction.buyer.is_none_or(|id| id == player.id)),
		})
		.collect();

	Ok(Json(TransactionsResponse { transactions }))
}
