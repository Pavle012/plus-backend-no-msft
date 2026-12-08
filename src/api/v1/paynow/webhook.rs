use axum::{
	body::Bytes,
	extract::State,
	http::{HeaderMap, StatusCode},
};
use chrono::{DateTime, Utc};
use entities::{
	paynow_webhook_event, prelude::*,
	sea_orm_active_enums::{TransactionProvider, TransactionStatus},
	transaction, transaction_line, user,
};
use sea_orm::{
	ActiveValue, DbErr, Set, TransactionError, TransactionTrait, prelude::*,
	sea_query::OnConflict,
};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{
	grant::{self, GrantContext, Grants},
	refund::{Attribution, attribute},
};
use crate::{
	api::{
		ApiState,
		v0::websocket::{send_to_owner_connections, structs::ClientBoundPacket, unequip_revoked},
	},
	database::{DatabaseTransactionExt, DatabaseUserExt, OrderCharge, parse_time},
	paynow::{
		models::{Customer, Order, OrderLine, PayNowSubscription, Payment, WebhookEnvelope},
		webhook::verify,
	},
	store::{
		pricing,
		subscriptions::{self, Interval, Mirror},
	},
};

/// Verifies the signature, then grants, revokes or restores the cosmetics an
/// order covers. Events we do not act on are acknowledged, not retried.
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	headers: HeaderMap,
	body: Bytes,
) -> StatusCode {
	if let Err(error) = verify(
		state.paynow.webhook_secret.as_bytes(),
		&headers,
		&body,
		Utc::now().timestamp_millis(),
	) {
		warn!("Rejected PayNow webhook: {error}");
		return StatusCode::UNAUTHORIZED;
	}

	let envelope: WebhookEnvelope = match serde_json::from_slice(&body) {
		Ok(envelope) => envelope,
		Err(error) => {
			warn!("Unable to parse PayNow webhook body: {error}");
			return StatusCode::BAD_REQUEST;
		}
	};

	// Decoded only once the type is known, so an unhandled event cannot fail
	// to parse.
	let outcome = match envelope.event_type.as_str() {
		"ON_ORDER_COMPLETED" => match decode(&envelope) {
			Ok(order) => handle_order(&state, &envelope.event_id, order).await,
			Err(status) => return status,
		},
		"ON_REFUND" => match decode(&envelope) {
			Ok(payment) => handle_refund(&state, &envelope.event_id, payment).await,
			Err(status) => return status,
		},
		"ON_CHARGEBACK" => match decode(&envelope) {
			Ok(payment) => handle_chargeback(&state, &envelope.event_id, payment).await,
			Err(status) => return status,
		},
		"ON_CHARGEBACK_CLOSED" => match decode(&envelope) {
			Ok(payment) => {
				handle_chargeback_closed(&state, &envelope.event_id, payment).await
			}
			Err(status) => return status,
		},
		event @ (SUBSCRIPTION_ACTIVATED | SUBSCRIPTION_RENEWED | SUBSCRIPTION_CANCELED) => {
			match decode(&envelope) {
				Ok(subscription) => {
					handle_subscription(&state, &envelope.event_id, event, subscription).await
				}
				Err(status) => return status,
			}
		}
		other => {
			debug!(event = other, "Ignoring PayNow webhook");
			return StatusCode::OK;
		}
	};

	match outcome {
		Ok(Some((grants, revoked))) => {
			broadcast(&state, grants, revoked).await;
			StatusCode::OK
		}
		Ok(None) => StatusCode::OK,
		// A 500 makes PayNow retry, which is right for a database failure.
		Err(error) => {
			warn!(event = %envelope.event_type, "Unable to process PayNow webhook: {error}");
			StatusCode::INTERNAL_SERVER_ERROR
		}
	}
}

fn decode<T: serde::de::DeserializeOwned>(
	envelope: &WebhookEnvelope,
) -> Result<T, StatusCode> {
	serde_json::from_value(envelope.body.clone()).map_err(|error| {
		warn!(event = %envelope.event_type, "Unable to decode PayNow webhook body: {error}");
		StatusCode::BAD_REQUEST
	})
}

type Handled = Result<Option<(Grants, bool)>, DbErr>;

const SUBSCRIPTION_ACTIVATED: &str = "ON_SUBSCRIPTION_ACTIVATED";
const SUBSCRIPTION_RENEWED: &str = "ON_SUBSCRIPTION_RENEWED";
const SUBSCRIPTION_CANCELED: &str = "ON_SUBSCRIPTION_CANCELED";

async fn handle_order(state: &ApiState, event_id: &str, order: Order) -> Handled {
	if !order.status.eq_ignore_ascii_case("completed") {
		debug!(order = %order.id, status = %order.status, "Ignoring non-completed order");
		return Ok(None);
	}

	let metadata = order
		.checkout
		.as_ref()
		.map(|checkout| checkout.metadata.clone())
		.unwrap_or_default();
	let order_customer = order.customer.as_ref().and_then(|customer| customer.uuid());

	let Some(player) = metadata
		.get("player")
		.and_then(|value| Uuid::parse_str(value).ok())
		.or(order_customer)
	else {
		warn!(order = %order.id, "Completed order has no player to grant to");
		return Ok(None);
	};
	let buyer = metadata
		.get("buyer")
		.and_then(|value| Uuid::parse_str(value).ok())
		.or(order_customer)
		.unwrap_or(player);

	// The backend's pricing and PayNow's disagreeing, or a sale or coupon
	// that drifted between the two.
	if let Some(quoted) = metadata
		.get("quoted_discount")
		.and_then(|value| value.parse::<i64>().ok())
		&& quoted != order.discount_amount
	{
		warn!(
			order = %order.id,
			quoted,
			charged = order.discount_amount,
			"PayNow took off a different discount than the backend quoted"
		);
	}

	let referral = metadata.get("referral").cloned();

	let charge = OrderCharge::from(&order);
	// Not "now": a delayed retry must not shorten a subscription cycle.
	let completed_at = charge.completed_at.unwrap_or_else(Utc::now);
	let subscription = subscription_of(&order).map(|(id, line)| {
		(
			id.to_owned(),
			line.product_id.clone(),
			Interval::parse(
				line.subscription_interval_value,
				line.subscription_interval_scale.as_deref(),
			),
		)
	});
	let currency = order.currency.clone().unwrap_or_else(|| "usd".to_string());
	let order_id = order.id.clone();
	let order_type = order.kind.clone();
	let event_id = event_id.to_string();
	// Every sale and coupon PayNow applied, including on orders placed on its
	// own store rather than through the backend.
	let promotions: Vec<String> = order
		.applied_coupons
		.iter()
		.map(|coupon| coupon.coupon_id.clone())
		.chain(order.lines.iter().filter_map(|line| line.sale_id.clone()))
		.collect::<std::collections::HashSet<_>>()
		.into_iter()
		.collect();

	let grants = run(state, move |txn| {
		Box::pin(async move {
			if !claim_event(txn, &event_id, "ON_ORDER_COMPLETED").await? {
				return Ok(None);
			}

			let user = User::get_or_create(txn, player).await?;
			let buyer_id = if buyer == player {
				None
			} else {
				Some(User::get_or_create(txn, buyer).await?.id)
			};

			let transaction = Transaction::get_or_create_order(
				txn,
				TransactionProvider::Paynow,
				user.id,
				buyer_id,
				&order_id,
				serde_json::json!({
					"order_id": order_id,
					"order_type": order_type,
					"checkout_metadata": metadata.clone()
				}),
				charge,
				referral,
			)
			.await?;

			if let Some((subscription_id, product_id, interval)) = subscription {
				let linked = subscriptions::link_order(
					txn,
					&subscription_id,
					user.id,
					&product_id,
					interval,
					completed_at,
				)
				.await?;
				Transaction::update_many()
					.col_expr(transaction::Column::SubscriptionId, Expr::value(linked.id))
					.filter(transaction::Column::Id.eq(transaction.id))
					.exec(txn)
					.await?;
			}

			let grants = grant::grant_lines(
				txn,
				GrantContext {
					player,
					transaction: &transaction,
					currency,
					completed_at,
				},
				&order.lines,
			)
			.await?;

			// Counted here rather than at checkout: an abandoned basket must
			// not burn a single-use code.
			for discount_id in pricing::by_paynow_ids(txn, &promotions).await? {
				pricing::redeem(
					txn,
					discount_id,
					buyer_id.unwrap_or(user.id),
					Some(transaction.id),
				)
				.await?;
			}

			Ok(Some(grants))
		})
	})
	.await?;

	let Some(grants) = grants else {
		return Ok(None);
	};

	info!(
		"Granted PayNow order for {} player(s): {} cosmetics, {} emotes",
		grants.len(),
		grants.values().map(|g| g.cosmetic_ids.len()).sum::<usize>(),
		grants.values().map(|g| g.emote_ids.len()).sum::<usize>(),
	);

	Ok(Some((grants, false)))
}

async fn handle_refund(state: &ApiState, event_id: &str, payment: Payment) -> Handled {
	let Some(transaction) = find_transaction(state, payment.order_id.as_deref()).await?
	else {
		return Ok(None);
	};

	let outstanding = TransactionLine::find()
		.filter(transaction_line::Column::TransactionId.eq(transaction.id))
		.filter(transaction_line::Column::ReturnedAt.is_null())
		.all(&state.database)
		.await?;

	let refunded_total = payment.refunded_total().max(0);
	let newly_refunded = (refunded_total - transaction.refunded_minor).max(0);

	// Costs a round trip, so only when the amount leaves room for doubt.
	let order = if newly_refunded
		>= outstanding.iter().map(|line| line.total_minor).sum::<i64>()
	{
		None
	} else {
		match state
			.paynow
			.client
			.order(&transaction_order_id(&transaction))
			.await
		{
			Ok(order) => Some(order),
			Err(error) => {
				warn!("Unable to read the refunded order back from PayNow: {error}");
				None
			}
		}
	};

	// Stated outright when the whole payment went back.
	let fully_refunded = payment.refund_status.as_deref().is_some_and(|status| {
		["refunded", "full", "fully_refunded"]
			.iter()
			.any(|known| status.eq_ignore_ascii_case(known))
	});

	let attribution = if fully_refunded {
		Attribution::Full
	} else {
		attribute(order.as_ref(), &outstanding, newly_refunded)
	};
	let (line_ids, status) = match attribution {
		Attribution::Full => (
			outstanding.iter().map(|line| line.id).collect::<Vec<_>>(),
			TransactionStatus::Refunded,
		),
		Attribution::Lines(line_ids) => (line_ids, TransactionStatus::Refunded),
		Attribution::Undecidable => {
			warn!(
				order = %transaction_order_id(&transaction),
				amount = newly_refunded,
				"Partial refund could not be attributed to order lines; ownership left intact"
			);
			(Vec::new(), TransactionStatus::PartiallyRefunded)
		}
	};

	let refunded_at = payment.refunded_at.unwrap_or_else(Utc::now);
	let event_id = event_id.to_string();
	let transaction_id = transaction.id;
	let buyer_id = transaction.buyer.unwrap_or(transaction.player_id);

	let grants = run(state, move |txn| {
		Box::pin(async move {
			if !claim_event(txn, &event_id, "ON_REFUND").await? {
				return Ok(None);
			}

			let grants =
				grant::revoke_lines(txn, &line_ids, refunded_at, status.clone()).await?;

			let remaining = TransactionLine::find()
				.filter(transaction_line::Column::TransactionId.eq(transaction_id))
				.filter(transaction_line::Column::ReturnedAt.is_null())
				.count(txn)
				.await?;

			let transaction_status =
				if remaining == 0 && status == TransactionStatus::Refunded {
					TransactionStatus::Refunded
				} else {
					TransactionStatus::PartiallyRefunded
				};

			finish_refund(
				txn,
				transaction_id,
				transaction_status,
				refunded_total,
				refunded_at,
			)
			.await?;
			bump_counter(txn, buyer_id, user::Column::RefundCount, 1).await?;

			Ok(Some(grants))
		})
	})
	.await?;

	// Refunding does not stop PayNow billing, and re-granting, the next cycle.
	if grants.is_some() {
		stop_subscription(state, transaction.subscription_id).await;
	}

	Ok(grants.map(|grants| (grants, true)))
}

async fn handle_chargeback(
	state: &ApiState,
	event_id: &str,
	payment: Payment,
) -> Handled {
	let Some(transaction) = find_transaction(state, payment.order_id.as_deref()).await?
	else {
		return Ok(None);
	};

	let charged_back_at = payment.chargeback_at.unwrap_or_else(Utc::now);
	let event_id = event_id.to_string();
	let transaction_id = transaction.id;
	let subscription_id = transaction.subscription_id;
	let buyer_id = transaction.buyer.unwrap_or(transaction.player_id);

	let grants = run(state, move |txn| {
		Box::pin(async move {
			if !claim_event(txn, &event_id, "ON_CHARGEBACK").await? {
				return Ok(None);
			}

			let line_ids = grant::outstanding_line_ids(txn, transaction_id).await?;
			let grants = grant::revoke_lines(
				txn,
				&line_ids,
				charged_back_at,
				TransactionStatus::Chargeback,
			)
			.await?;

			let mut update = transaction::ActiveModel {
				id: ActiveValue::Unchanged(transaction_id),
				..Default::default()
			};
			update.status = Set(TransactionStatus::Chargeback);
			update.charged_back_at = Set(Some(charged_back_at.fixed_offset()));
			update.update(txn).await?;

			// A chargeback says something different about a buyer.
			bump_counter(txn, buyer_id, user::Column::ChargebackCount, 1).await?;

			Ok(Some(grants))
		})
	})
	.await?;

	if grants.is_some() {
		stop_subscription(state, subscription_id).await;
	}

	Ok(grants.map(|grants| (grants, true)))
}

async fn handle_chargeback_closed(
	state: &ApiState,
	event_id: &str,
	payment: Payment,
) -> Handled {
	if !payment
		.chargeback_status
		.as_deref()
		.is_some_and(|status| status.eq_ignore_ascii_case("won"))
	{
		debug!(
			status = ?payment.chargeback_status,
			"Chargeback closed without being won; nothing to restore"
		);
		return Ok(None);
	}

	let Some(transaction) = find_transaction(state, payment.order_id.as_deref()).await?
	else {
		return Ok(None);
	};

	let event_id = event_id.to_string();
	let buyer_id = transaction.buyer.unwrap_or(transaction.player_id);
	let restored_status = if transaction.refunded_minor > 0 {
		TransactionStatus::PartiallyRefunded
	} else {
		TransactionStatus::Completed
	};

	let grants = run(state, move |txn| {
		Box::pin(async move {
			if !claim_event(txn, &event_id, "ON_CHARGEBACK_CLOSED").await? {
				return Ok(None);
			}

			let grants = grant::restore_transaction(txn, &transaction).await?;

			let mut update: transaction::ActiveModel = transaction.into();
			update.status = Set(restored_status);
			update.charged_back_at = Set(None);
			update.update(txn).await?;

			bump_counter(txn, buyer_id, user::Column::ChargebackCount, -1).await?;

			Ok(Some(grants))
		})
	})
	.await?;

	Ok(grants.map(|grants| (grants, false)))
}

/// Mirrors PayNow's view of a subscription. Grants come from its orders, so
/// nothing is granted or revoked here.
async fn handle_subscription(
	state: &ApiState,
	event_id: &str,
	event_type: &str,
	body: PayNowSubscription,
) -> Handled {
	let Some(player) = body
		.checkout
		.as_ref()
		.and_then(|checkout| checkout.metadata.get("player"))
		.and_then(|value| Uuid::parse_str(value).ok())
		.or_else(|| body.customer.as_ref().and_then(Customer::uuid))
	else {
		warn!(subscription = %body.id, "PayNow subscription has no player");
		return Ok(None);
	};

	let event_id = event_id.to_string();
	let canceled = event_type == SUBSCRIPTION_CANCELED;
	let event_type = event_type.to_string();
	run(state, move |txn| {
		Box::pin(async move {
			if !claim_event(txn, &event_id, &event_type).await? {
				return Ok(None);
			}

			let user = User::get_or_create(txn, player).await?;
			let bundle_id = subscriptions::bundle_of(txn, &body.product_id).await?;
			let mirrored = subscriptions::mirror(
				txn,
				mirror_of(body, user.id, bundle_id, canceled, Utc::now()),
			)
			.await?;
			debug!(
				subscription = ?mirrored.provider_subscription_id,
				status = %mirrored.status,
				"Mirrored PayNow subscription"
			);

			Ok(Some(()))
		})
	})
	.await?;

	Ok(None)
}

/// The subscription an order pays a cycle of, and the line that bills it.
fn subscription_of(order: &Order) -> Option<(&str, &OrderLine)> {
	let line = order
		.lines
		.iter()
		.find(|line| line.subscription_id.is_some())?;
	let id = order
		.subscription_id
		.as_deref()
		.or(line.subscription_id.as_deref())?;
	Some((id, line))
}

fn mirror_of(
	body: PayNowSubscription,
	player_id: i32,
	bundle_id: Option<i32>,
	canceled: bool,
	now: DateTime<Utc>,
) -> Mirror {
	let canceled_at = parse_time(body.canceled_at.as_deref());
	let (canceled_at, cancel_at_period_end) = if canceled {
		(canceled_at.or(Some(now.fixed_offset())), body.cancel_at_period_end)
	} else {
		// It billed or started, so nothing is pending any more.
		(canceled_at, Some(body.cancel_at_period_end.unwrap_or(false)))
	};

	Mirror {
		provider_subscription_id: body.id,
		player_id,
		bundle_id,
		product_id: body.product_id,
		status: body.status,
		billing_cycle_sequence: body.billing_cycle_sequence,
		current_period_start: parse_time(body.current_period_start.as_deref()),
		current_period_end: parse_time(body.current_period_end.as_deref()),
		cancel_at_period_end,
		canceled_at,
		cancel_reason: body.cancel_reason,
	}
}

/// Best effort, after the commit: a failure only leaves the subscription
/// billing, which an admin can still cancel.
async fn stop_subscription(state: &ApiState, subscription_id: Option<i32>) {
	let Some(id) = subscription_id else {
		return;
	};
	let row = match Subscription::find_by_id(id).one(&state.database).await {
		Ok(Some(row)) if row.status != subscriptions::CANCELED => row,
		Ok(_) => return,
		Err(error) => {
			warn!(subscription = id, "Unable to load the subscription to cancel: {error}");
			return;
		}
	};

	let provider_id = row.provider_subscription_id.clone();
	match subscriptions::cancel(&state.database, &state.paynow.client, row, false).await {
		Ok(_) => info!(
			subscription = ?provider_id,
			"Cancelled a refunded or disputed subscription"
		),
		Err(error) => warn!(
			subscription = ?provider_id,
			"Unable to cancel a refunded or disputed subscription: {error}"
		),
	}
}

/// False when already handled. Kept inside the caller's transaction so a
/// failed grant rolls the claim back and PayNow's retry is not swallowed.
async fn claim_event(
	txn: &impl ConnectionTrait,
	event_id: &str,
	event_type: &str,
) -> Result<bool, DbErr> {
	let inserted = PaynowWebhookEvent::insert(paynow_webhook_event::ActiveModel {
		event_id: Set(event_id.to_string()),
		event_type: Set(event_type.to_string()),
		received_at: ActiveValue::NotSet,
	})
	.on_conflict(
		OnConflict::column(paynow_webhook_event::Column::EventId)
			.do_nothing()
			.to_owned(),
	)
	.exec_without_returning(txn)
	.await?;

	if inserted == 0 {
		debug!(event_id, "Ignoring redelivered PayNow webhook");
	}

	Ok(inserted > 0)
}

async fn find_transaction(
	state: &ApiState,
	order_id: Option<&str>,
) -> Result<Option<transaction::Model>, DbErr> {
	let Some(order_id) = order_id else {
		warn!("PayNow payment event has no order id");
		return Ok(None);
	};

	let found = Transaction::find()
		.filter(transaction::Column::ProviderTransactionId.eq(order_id))
		.one(&state.database)
		.await?;

	if found.is_none() {
		debug!(
			order = order_id,
			"PayNow payment event is for an unknown order"
		);
	}

	Ok(found)
}

fn transaction_order_id(transaction: &transaction::Model) -> String {
	transaction
		.provider_transaction_id
		.clone()
		.unwrap_or_default()
}

async fn finish_refund(
	txn: &impl ConnectionTrait,
	transaction_id: i32,
	status: TransactionStatus,
	refunded_minor: i64,
	refunded_at: chrono::DateTime<Utc>,
) -> Result<(), DbErr> {
	let mut update = transaction::ActiveModel {
		id: ActiveValue::Unchanged(transaction_id),
		..Default::default()
	};
	update.status = Set(status);
	update.refunded_minor = Set(refunded_minor);
	update.refunded_at = Set(Some(refunded_at.fixed_offset()));
	update.update(txn).await?;

	Ok(())
}

async fn bump_counter(
	txn: &impl ConnectionTrait,
	user_id: i32,
	column: user::Column,
	delta: i32,
) -> Result<(), DbErr> {
	let expression = if delta >= 0 {
		Expr::col(column).add(delta)
	} else {
		Expr::cust_with_expr("GREATEST($1 - 1, 0)", Expr::col(column))
	};

	User::update_many()
		.col_expr(column, expression)
		.filter(user::Column::Id.eq(user_id))
		.exec(txn)
		.await?;

	Ok(())
}

/// Runs `body` in one database transaction, flattening the nested error.
pub(super) async fn run<F, T>(state: &ApiState, body: F) -> Result<Option<T>, DbErr>
where
	F: for<'c> FnOnce(
			&'c sea_orm::DatabaseTransaction,
		) -> std::pin::Pin<
			Box<dyn std::future::Future<Output = Result<Option<T>, DbErr>> + Send + 'c>,
		> + Send,
	T: Send,
{
	state
		.database
		.transaction::<_, Option<T>, DbErr>(body)
		.await
		.map_err(|error| match error {
			TransactionError::Connection(error) => error,
			TransactionError::Transaction(error) => error,
		})
}

pub(super) async fn broadcast(state: &ApiState, grants: Grants, revoked: bool) {
	if revoked {
		let cosmetics = grants
			.iter()
			.map(|(player, grant)| (*player, grant.cosmetic_ids.clone()))
			.collect();
		unequip_revoked(state, &cosmetics).await;
	}

	for (player, grant) in grants {
		send_to_owner_connections(&state.realtime, player, || {
			ClientBoundPacket::OwnershipUpdated {
				player,
				cosmetic_ids: grant.cosmetic_ids.clone(),
				emote_ids: grant.emote_ids.clone(),
				revoked,
			}
		})
		.await;
	}
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, from_value, json};

	use super::*;

	fn order(value: Value) -> Order {
		from_value(value).expect("webhook order parses")
	}

	fn subscription(value: Value) -> PayNowSubscription {
		from_value(value).expect("webhook subscription parses")
	}

	fn at(value: &str) -> DateTime<Utc> {
		value.parse().expect("fixture is a valid date")
	}

	#[test]
	fn a_renewal_order_names_its_subscription() {
		let renewal = order(json!({
			"id": "o2",
			"status": "completed",
			"subscription_id": "s1",
			"lines": [{ "id": "l2", "product_id": "p1", "subscription_id": "s1" }],
		}));
		let (id, line) = subscription_of(&renewal).expect("a subscription order");
		assert_eq!((id, line.product_id.as_str()), ("s1", "p1"));

		let one_time = order(json!({
			"id": "o1",
			"status": "completed",
			"lines": [{ "id": "l1", "product_id": "p2" }],
		}));
		assert!(subscription_of(&one_time).is_none());
	}

	#[test]
	fn a_renewal_clears_a_pending_cancellation() {
		let renewed = subscription(json!({
			"id": "s1",
			"status": "active",
			"billing_cycle_sequence": 2,
			"product_id": "p1",
		}));
		let mirror = mirror_of(renewed, 7, Some(3), false, at("2026-02-01T00:00:05Z"));
		assert_eq!(mirror.cancel_at_period_end, Some(false));
		assert_eq!(mirror.canceled_at, None);
	}

	#[test]
	fn a_cancellation_is_dated_even_when_paynow_leaves_it_out() {
		let now = at("2026-02-10T00:00:00Z");
		let bare = subscription(json!({
			"id": "s1",
			"status": "canceled",
			"billing_cycle_sequence": 2,
			"product_id": "p1",
			"current_period_end": "not a date",
		}));
		let mirror = mirror_of(bare, 7, None, true, now);
		assert_eq!(mirror.canceled_at, Some(now.fixed_offset()));
		// Unknown, so whatever is stored stays.
		assert_eq!(mirror.cancel_at_period_end, None);
		assert_eq!(mirror.current_period_end, None);

		let dated = subscription(json!({
			"id": "s1",
			"status": "canceled",
			"product_id": "p1",
			"canceled_at": "2026-02-09T12:00:00Z",
			"cancel_at_period_end": true,
		}));
		let mirror = mirror_of(dated, 7, None, true, now);
		assert_eq!(mirror.canceled_at, Some(at("2026-02-09T12:00:00Z").fixed_offset()));
		assert_eq!(mirror.cancel_at_period_end, Some(true));
	}
}
