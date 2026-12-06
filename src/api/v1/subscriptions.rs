//! Subscriptions as PayNow last reported them, and those staff granted.

use std::collections::HashMap;

use aide::{
	OperationIo,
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
	response::{IntoResponse, Response},
};
use entities::{
	bundles, cosmetic, ownership_grant,
	prelude::*,
	sea_orm_active_enums::{OwnershipEventKind, TransactionProvider},
	subscription, transaction,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
	TransactionTrait,
	prelude::{DateTimeWithTimeZone, Expr},
	sea_query::Query as SubQuery,
};
use serde::{Deserialize, Serialize};

use crate::{
	api::{
		ApiState, error_response,
		permissions::{Require, RequireAny, perm},
		v0::{
			account::AuthenticatedPlayer,
			cosmetics::grant::{notify, split_emotes},
			websocket::unequip_revoked,
		},
		v1::store::{PlayerRef, find_by_name_or_uuid, players_by_id},
	},
	database::record_ownership_events,
	paynow::{PayNowError, models::PortalFlow},
	store::{
		ownership::{self, Settled},
		subscriptions::{self, CANCELED, CancelError},
	},
	utils::pagination::{MAX_PAGE_SIZE, default_page, default_page_size},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum SubscriptionError {
	#[error("No such subscription")]
	NotFound,
	#[error("No player by that name or id")]
	UnknownPlayer,
	#[error("The subscription is already canceled")]
	AlreadyCanceled,
	#[error("Staff granted this subscription, so there is nothing to manage")]
	StaffGranted,
	#[error("PayNow did not return a portal url")]
	MissingUrl,
	#[error("{0}")]
	PayNow(#[from] PayNowError),
	#[error(transparent)]
	Cancel(#[from] CancelError),
	#[error("Database error: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for SubscriptionError {
	fn into_response(self) -> Response {
		let status = match &self {
			Self::NotFound | Self::UnknownPlayer => StatusCode::NOT_FOUND,
			Self::AlreadyCanceled | Self::StaffGranted => StatusCode::CONFLICT,
			// PayNow refusing, say a subscription it already ended.
			Self::PayNow(error) | Self::Cancel(CancelError::PayNow(error))
				if error.is_client_error() =>
			{
				StatusCode::CONFLICT
			}
			Self::PayNow(_) | Self::Cancel(CancelError::PayNow(_)) | Self::MissingUrl => {
				StatusCode::BAD_GATEWAY
			}
			Self::Cancel(CancelError::Database(_)) | Self::Database(_) => {
				StatusCode::INTERNAL_SERVER_ERROR
			}
		};
		error_response(status, self)
	}
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/subscriptions", get_with(self::mine, self::mine_doc))
		.api_route(
			"/subscriptions/{id}/manage",
			post_with(self::manage, self::manage_doc),
		)
		.api_route("/admin/subscriptions", get_with(self::list, self::list_doc))
		.api_route(
			"/admin/subscriptions/{id}/cancel",
			post_with(self::cancel, self::cancel_doc),
		)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct SubscriptionView {
	id: i32,
	/// Null for one staff granted, which PayNow never bills.
	provider_subscription_id: Option<String>,
	/// The plan, a bundle. Null if it was deleted.
	bundle_id: Option<i32>,
	bundle_name: Option<String>,
	product_id: String,
	/// PayNow's status, verbatim: `created`, `active` or `canceled`.
	status: String,
	/// Which billing cycle it is on, from 1.
	billing_cycle_sequence: i32,
	current_period_start: Option<DateTimeWithTimeZone>,
	current_period_end: Option<DateTimeWithTimeZone>,
	/// Whether it will bill again, at `renews_at`.
	renews: bool,
	renews_at: Option<DateTimeWithTimeZone>,
	/// Set once it will not renew.
	ends_at: Option<DateTimeWithTimeZone>,
	cancel_at_period_end: bool,
	canceled_at: Option<DateTimeWithTimeZone>,
	cancel_reason: Option<String>,
	created_at: DateTimeWithTimeZone,
	updated_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct AdminSubscription {
	player: Option<PlayerRef>,
	#[serde(flatten)]
	subscription: SubscriptionView,
}

/// In the order given, with their bundles' names.
pub(super) async fn views(
	db: &impl ConnectionTrait,
	rows: Vec<subscription::Model>,
) -> Result<Vec<SubscriptionView>, DbErr> {
	let names: HashMap<i32, String> = Bundles::find()
		.filter(bundles::Column::Id.is_in(rows.iter().filter_map(|row| row.bundle_id)))
		.all(db)
		.await?
		.into_iter()
		.map(|bundle| (bundle.id, bundle.name))
		.collect();

	Ok(rows
		.into_iter()
		.map(|row| {
			let renews = subscriptions::will_renew(&row);
			SubscriptionView {
				bundle_name: row.bundle_id.and_then(|id| names.get(&id).cloned()),
				renews,
				renews_at: row.current_period_end.filter(|_| renews),
				ends_at: row.current_period_end.filter(|_| !renews),
				id: row.id,
				provider_subscription_id: row.provider_subscription_id,
				bundle_id: row.bundle_id,
				product_id: row.product_id,
				status: row.status,
				billing_cycle_sequence: row.billing_cycle_sequence,
				current_period_start: row.current_period_start,
				current_period_end: row.current_period_end,
				cancel_at_period_end: row.cancel_at_period_end,
				canceled_at: row.canceled_at,
				cancel_reason: row.cancel_reason,
				created_at: row.created_at,
				updated_at: row.updated_at,
			}
		})
		.collect())
}

pub(super) async fn of_player(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<Vec<SubscriptionView>, DbErr> {
	let rows = Subscription::find()
		.filter(subscription::Column::PlayerId.eq(player_id))
		.order_by_desc(subscription::Column::Id)
		.all(db)
		.await?;
	views(db, rows).await
}

fn mine_doc(op: TransformOperation) -> TransformOperation {
	op.id("listMySubscriptions")
		.summary("List my subscriptions")
		.description(
			"The caller's subscriptions, newest first, with whether each renews \
			 and when, or when its paid period ends.",
		)
		.tag("subscriptions")
}

#[tracing::instrument(level = "debug", skip(state))]
async fn mine(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<Vec<SubscriptionView>>, SubscriptionError> {
	Ok(Json(of_player(&state.database, player.id).await?))
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ManageAction {
	Cancel,
	UpdatePaymentMethod,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ManageRequest {
	action: ManageAction,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ManageResponse {
	/// PayNow's hosted page to send the player to.
	url: String,
}

fn manage_doc(op: TransformOperation) -> TransformOperation {
	op.id("manageMySubscription")
		.summary("Manage a subscription")
		.description(
			"Opens a PayNow portal session to `cancel` one of the caller's \
			 subscriptions or `update_payment_method`, and returns its url.",
		)
		.tag("subscriptions")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No such subscription of the caller's")
		})
}

#[tracing::instrument(level = "debug", skip(state))]
async fn manage(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Path(id): Path<i32>,
	Json(request): Json<ManageRequest>,
) -> Result<Json<ManageResponse>, SubscriptionError> {
	let row = Subscription::find_by_id(id)
		.filter(subscription::Column::PlayerId.eq(player.id))
		.one(&state.database)
		.await?
		.ok_or(SubscriptionError::NotFound)?;

	let client = &state.paynow.client;
	let customer = client
		.get_or_create_customer(player.minecraft_uuid, player.username.as_deref())
		.await?;
	let subscription_id = row
		.provider_subscription_id
		.as_deref()
		.ok_or(SubscriptionError::StaffGranted)?;
	let flow = match request.action {
		ManageAction::Cancel => PortalFlow::SubscriptionCancel { subscription_id },
		ManageAction::UpdatePaymentMethod => {
			PortalFlow::SubscriptionPaymentMethodUpdate { subscription_id }
		}
	};
	let session = client
		.create_portal_session(&customer.id, flow, &state.paynow.return_url)
		.await?;

	session
		.url
		.map(|url| Json(ManageResponse { url }))
		.ok_or(SubscriptionError::MissingUrl)
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListQuery {
	#[serde(default = "default_page")]
	page: u64,
	#[serde(default = "default_page_size")]
	nb: u64,
	/// A UUID or username.
	#[serde(default)]
	player: Option<String>,
	/// PayNow's status: `created`, `active` or `canceled`.
	#[serde(default)]
	status: Option<String>,
	#[serde(default)]
	bundle_id: Option<i32>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ListResponse {
	subscriptions: Vec<AdminSubscription>,
	total_items: u64,
	total_pages: u64,
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminSubscriptions")
		.summary("List subscriptions")
		.description(
			"Every subscription, newest first, with its player. `player` narrows \
			 it to one player by UUID or username; `status` and `bundle_id` \
			 narrow it further. Requires `VIEW_ORDERS`.",
		)
		.tag("subscriptions")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player by that name or id")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::VIEW_ORDERS }>,
	Query(query): Query<ListQuery>,
) -> Result<Json<ListResponse>, SubscriptionError> {
	let db = &state.database;
	let mut select = Subscription::find().order_by_desc(subscription::Column::Id);
	if let Some(status) = query.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
		select = select.filter(subscription::Column::Status.eq(status));
	}
	if let Some(bundle_id) = query.bundle_id {
		select = select.filter(subscription::Column::BundleId.eq(bundle_id));
	}
	if let Some(player) = query
		.player
		.as_deref()
		.map(str::trim)
		.filter(|player| !player.is_empty())
	{
		let user = find_by_name_or_uuid(&state, player)
			.await?
			.ok_or(SubscriptionError::UnknownPlayer)?;
		select = select.filter(subscription::Column::PlayerId.eq(user.id));
	}

	let paginator = select.paginate(db, query.nb.clamp(1, MAX_PAGE_SIZE));
	let totals = paginator.num_items_and_pages().await?;
	let rows = paginator.fetch_page(query.page.max(1) - 1).await?;
	let player_ids: Vec<i32> = rows.iter().map(|row| row.player_id).collect();

	Ok(Json(ListResponse {
		subscriptions: with_players(db, &player_ids, views(db, rows).await?).await?,
		total_items: totals.number_of_items,
		total_pages: totals.number_of_pages,
	}))
}

async fn with_players(
	db: &impl ConnectionTrait,
	player_ids: &[i32],
	views: Vec<SubscriptionView>,
) -> Result<Vec<AdminSubscription>, DbErr> {
	let players = players_by_id(db, player_ids.iter().copied()).await?;

	Ok(player_ids
		.iter()
		.zip(views)
		.map(|(player_id, subscription)| AdminSubscription {
			player: players.get(player_id).cloned(),
			subscription,
		})
		.collect())
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CancelRequest {
	/// True keeps it running until the paid period ends.
	at_period_end: bool,
}

fn cancel_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminCancelSubscription")
		.summary("Cancel a subscription")
		.description(
			"Cancels a subscription at PayNow, now or at the end of the paid \
			 period. Paid access is kept; refund the order to take it back. A \
			 staff-granted one canceled now loses what it granted. Requires \
			 `MANAGE_STORE` or `MANAGE_PLAYERS`.",
		)
		.tag("subscriptions")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No such subscription")
		})
		.response_with::<{ StatusCode::CONFLICT.as_u16() }, String, _>(|res| {
			res.description("Already canceled, or PayNow refused")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn cancel(
	State(state): State<ApiState>,
	_auth: RequireAny<{ perm::MANAGE_STORE | perm::MANAGE_PLAYERS }>,
	Path(id): Path<i32>,
	Json(request): Json<CancelRequest>,
) -> Result<Json<AdminSubscription>, SubscriptionError> {
	let db = &state.database;
	let row = Subscription::find_by_id(id)
		.one(db)
		.await?
		.ok_or(SubscriptionError::NotFound)?;
	if row.status == CANCELED {
		return Err(SubscriptionError::AlreadyCanceled);
	}

	let row = if row.provider_subscription_id.is_none() && !request.at_period_end {
		end_staff_grant(&state, row).await?
	} else {
		subscriptions::cancel(db, &state.paynow.client, row, request.at_period_end).await?
	};
	let player_ids = [row.player_id];
	with_players(db, &player_ids, views(db, vec![row]).await?)
		.await?
		.pop()
		.map(Json)
		.ok_or(SubscriptionError::NotFound)
}

/// Ends a staff-granted subscription now and takes back what it gave, as
/// nothing was paid for it.
async fn end_staff_grant(
	state: &ApiState,
	row: subscription::Model,
) -> Result<subscription::Model, SubscriptionError> {
	let player_id = row.player_id;
	let txn = state.database.begin().await?;
	ownership::lock_players(&txn, [player_id]).await?;
	let moved = OwnershipGrant::update_many()
		.col_expr(ownership_grant::Column::Active, Expr::value(false))
		.filter(ownership_grant::Column::PlayerId.eq(player_id))
		.filter(ownership_grant::Column::Active.eq(true))
		.filter(
			ownership_grant::Column::TransactionId.in_subquery(
				SubQuery::select()
					.column(transaction::Column::Id)
					.from(transaction::Entity)
					.and_where(transaction::Column::SubscriptionId.eq(row.id))
					.to_owned(),
			),
		)
		.exec_with_returning(&txn)
		.await?;
	let ids: Vec<i32> = moved.iter().map(|grant| grant.cosmetic_id).collect();
	let gone: Vec<i32> = ownership::settle(&txn, player_id, &ids)
		.await?
		.into_iter()
		.filter(|(_, settled)| *settled == Settled::Removed)
		.map(|(id, _)| id)
		.collect();
	record_ownership_events(
		&txn,
		player_id,
		&gone,
		OwnershipEventKind::Revoked,
		TransactionProvider::AdminGrant,
		None,
		None,
		None,
	)
	.await?;
	let row = subscriptions::cancel(&txn, &state.paynow.client, row, false).await?;
	txn.commit().await?;

	if !gone.is_empty()
		&& let Some(player) = User::find_by_id(player_id).one(&state.database).await?
	{
		let cosmetics = Cosmetic::find()
			.filter(cosmetic::Column::Id.is_in(gone))
			.all(&state.database)
			.await?;
		let (cosmetic_ids, emote_ids) = split_emotes(cosmetics.iter());
		let uuid = player.minecraft_uuid;
		unequip_revoked(state, &HashMap::from([(uuid, cosmetic_ids.clone())])).await;
		notify(state, uuid, &cosmetic_ids, &emote_ids, true).await;
	}
	Ok(row)
}
