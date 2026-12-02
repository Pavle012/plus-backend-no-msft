use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use entities::{
	discount_redemption,
	prelude::*,
	sea_orm_active_enums::{TransactionProvider, TransactionStatus},
	transaction,
	transaction_line,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, EntityTrait, QueryFilter, QueryOrder, prelude::DateTimeWithTimeZone,
};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::{AdminPlayerError, PlayerRef, find_player, players_by_id, purchases_of};
use crate::{
	api::{
		ApiState,
		permissions::{Require, perm},
		v1::store::{OrderLine, group, line_view},
	},
	utils::pagination::{Cursor, CursorPage, CursorQuery, Page, keyset_by_id, split_page},
};

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerOrders")
		.summary("List a player's orders")
		.description(
			"Purchases the player received or paid for, newest first, with their \
			 lines, paged by `cursor`, and every coupon or sale they redeemed. \
			 Requires `VIEW_PLAYERS` and `VIEW_ORDERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PlayerOrders {
	orders: CursorPage<Order>,
	discount_redemptions: Vec<Redemption>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Order {
	id: i32,
	recipient: Option<PlayerRef>,
	/// Who paid, when someone gifted it.
	buyer: Option<PlayerRef>,
	provider: TransactionProvider,
	provider_transaction_id: Option<String>,
	status: TransactionStatus,
	amount_minor: Option<i64>,
	currency: Option<String>,
	discount_minor: Option<i64>,
	subtotal_minor: Option<i64>,
	tax_minor: Option<i64>,
	tax_inclusive: Option<bool>,
	applied_coupons: Option<Value>,
	billing_email: Option<String>,
	billing_name: Option<String>,
	billing_country: Option<String>,
	referral_code: Option<String>,
	ordered_at: Option<DateTimeWithTimeZone>,
	completed_at: Option<DateTimeWithTimeZone>,
	created_at: DateTimeWithTimeZone,
	refunded_minor: i64,
	refunded_at: Option<DateTimeWithTimeZone>,
	charged_back_at: Option<DateTimeWithTimeZone>,
	lines: Vec<OrderLine>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Redemption {
	id: i64,
	discount_id: i32,
	discount_name: Option<String>,
	code: Option<String>,
	transaction_id: Option<i32>,
	redeemed_at: DateTimeWithTimeZone,
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: Require<{ perm::VIEW_PLAYERS | perm::VIEW_ORDERS }>,
	Path(uuid): Path<Uuid>,
	Query(query): Query<CursorQuery>,
) -> Result<Json<PlayerOrders>, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let page = Page::from(query);

	let rows = keyset_by_id(
		Transaction::find().filter(purchases_of(player.id)),
		transaction::Column::Id,
		page,
	)
	.all(db)
	.await?;
	let (rows, cursor) = split_page(rows, page, |row| Cursor::id(row.id));

	let mut lines = group(
		TransactionLine::find()
			.filter(transaction_line::Column::TransactionId.is_in(rows.iter().map(|row| row.id)))
			.order_by_asc(transaction_line::Column::Id)
			.all(db)
			.await?
			.into_iter()
			.map(|line| (line.transaction_id, line)),
	);

	let player_ids = rows
		.iter()
		.flat_map(|row| [Some(row.player_id), row.buyer])
		.chain(lines.values().flatten().map(|line| line.recipient_id))
		.flatten()
		.collect::<Vec<_>>();
	let players = players_by_id(db, player_ids).await?;
	let lookup = |id: Option<i32>| id.and_then(|id| players.get(&id).cloned());

	let items = rows
		.into_iter()
		.map(|row| Order {
			recipient: lookup(Some(row.player_id)),
			buyer: lookup(row.buyer),
			lines: lines
				.remove(&row.id)
				.unwrap_or_default()
				.into_iter()
				.map(|line| line_view(line, &players))
				.collect(),
			id: row.id,
			provider: row.provider,
			provider_transaction_id: row.provider_transaction_id,
			status: row.status,
			amount_minor: row.amount_minor,
			currency: row.currency,
			discount_minor: row.discount_minor,
			subtotal_minor: row.subtotal_minor,
			tax_minor: row.tax_minor,
			tax_inclusive: row.tax_inclusive,
			applied_coupons: row.applied_coupons,
			billing_email: row.billing_email,
			billing_name: row.billing_name,
			billing_country: row.billing_country,
			referral_code: row.referral_code,
			ordered_at: row.ordered_at,
			completed_at: row.completed_at,
			created_at: row.created_at,
			refunded_minor: row.refunded_minor,
			refunded_at: row.refunded_at,
			charged_back_at: row.charged_back_at,
		})
		.collect();

	let discount_redemptions = DiscountRedemption::find()
		.filter(discount_redemption::Column::PlayerId.eq(player.id))
		.find_also_related(Discount)
		.order_by_desc(discount_redemption::Column::RedeemedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|(row, discount)| Redemption {
			id: row.id,
			discount_id: row.discount_id,
			discount_name: discount.as_ref().map(|d| d.name.clone()),
			code: discount.and_then(|d| d.code),
			transaction_id: row.transaction_id,
			redeemed_at: row.redeemed_at,
		})
		.collect();

	Ok(Json(PlayerOrders {
		orders: CursorPage { items, cursor },
		discount_redemptions,
	}))
}
