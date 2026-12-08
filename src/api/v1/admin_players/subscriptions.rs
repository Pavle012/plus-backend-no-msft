use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{
	bundles_cosmetics, cosmetic,
	prelude::*,
	product_settings,
	sea_orm_active_enums::{OwnershipEventKind, TransactionProvider, TransactionStatus},
	subscription, transaction,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait,
	prelude::DateTimeWithTimeZone,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{AdminPlayerError, ManagePlayers, ViewPlayers, find_player};
use crate::{
	api::{
		ApiState,
		v0::cosmetics::grant::{notify, split_emotes},
		v1::subscriptions::{SubscriptionView, of_player, views},
	},
	database::record_ownership_events,
	store::{
		ownership::{self, Settled, Term},
		subscriptions::{ACTIVE, Interval},
	},
};

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerSubscriptions")
		.summary("List a player's subscriptions")
		.description(
			"The player's subscriptions, newest first, as PayNow last reported \
			 them or as staff granted them, with whether each renews. Requires \
			 `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Path(uuid): Path<Uuid>,
) -> Result<Json<Vec<SubscriptionView>>, AdminPlayerError> {
	let player = find_player(&state.database, uuid).await?;
	Ok(Json(of_player(&state.database, player.id).await?))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CreateRequest {
	/// A subscription plan: a bundle with `subscription_months`.
	bundle_id: i32,
	/// Defaults to now. May be in the past, never the future.
	starts_at: Option<DateTimeWithTimeZone>,
}

pub(super) fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminCreatePlayerSubscription")
		.summary("Give a player a subscription")
		.description(
			"Grants the player one period of a subscription plan from `starts_at`, \
			 as a paid cycle would, without billing or telling PayNow. It never \
			 renews; canceling it now takes back what it granted. Requires \
			 `MANAGE_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No such player or bundle")
		})
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("Not a plan, or a period in the future or already over")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn create(
	State(state): State<ApiState>,
	_auth: ManagePlayers,
	Path(uuid): Path<Uuid>,
	Json(body): Json<CreateRequest>,
) -> Result<Json<SubscriptionView>, AdminPlayerError> {
	let db = &state.database;
	let player = find_player(db, uuid).await?;
	let bundle = Bundles::find_by_id(body.bundle_id)
		.one(db)
		.await?
		.ok_or(AdminPlayerError::Missing("No such bundle"))?;
	let interval = ProductSettings::find()
		.filter(product_settings::Column::BundleId.eq(bundle.id))
		.one(db)
		.await?
		.and_then(|settings| settings.subscription_months)
		.and_then(Interval::months)
		.ok_or(AdminPlayerError::Invalid("That bundle is not a subscription plan"))?;
	let now = Utc::now();
	let start = body.starts_at.map_or(now, |at| at.to_utc());
	if start > now {
		return Err(AdminPlayerError::Invalid("A subscription cannot start in the future"));
	}
	let end = interval
		.after(start)
		.filter(|end| *end > now)
		.ok_or(AdminPlayerError::Invalid("That period is already over"))?
		.fixed_offset();

	let txn = db.begin().await?;
	let row = subscription::ActiveModel {
		provider_subscription_id: Set(None),
		player_id: Set(player.id),
		bundle_id: Set(Some(bundle.id)),
		product_id: Set(bundle.store_product_id.unwrap_or_default()),
		status: Set(ACTIVE.to_owned()),
		billing_cycle_sequence: Set(1),
		current_period_start: Set(Some(start.fixed_offset())),
		current_period_end: Set(Some(end)),
		..Default::default()
	}
	.insert(&txn)
	.await?;
	let order = transaction::ActiveModel {
		player_id: Set(player.id),
		provider: Set(TransactionProvider::AdminGrant),
		status: Set(TransactionStatus::Completed),
		raw_metadata: Set(json!({ "reason": "admin_subscription" })),
		subscription_id: Set(Some(row.id)),
		completed_at: Set(Some(now.fixed_offset())),
		..Default::default()
	}
	.insert(&txn)
	.await?;

	let cosmetic_ids: Vec<i32> = BundlesCosmetics::find()
		.filter(bundles_cosmetics::Column::BundleId.eq(bundle.id))
		.all(&txn)
		.await?
		.into_iter()
		.map(|row| row.cosmetic_id)
		.collect();
	ownership::record(
		&txn,
		player.id,
		&cosmetic_ids,
		TransactionProvider::AdminGrant,
		Some(order.id),
		None,
		Term::Until(end),
	)
	.await?;
	let mut granted = Vec::new();
	for (id, settled) in ownership::settle(&txn, player.id, &cosmetic_ids).await? {
		if let Settled::Added(held) | Settled::Changed(held) = settled {
			record_ownership_events(
				&txn,
				player.id,
				&[id],
				OwnershipEventKind::Granted,
				TransactionProvider::AdminGrant,
				Some(order.id),
				None,
				held.expires_at(),
			)
			.await?;
			granted.push(id);
		}
	}
	txn.commit().await?;

	if !granted.is_empty() {
		let cosmetics = Cosmetic::find()
			.filter(cosmetic::Column::Id.is_in(granted))
			.all(db)
			.await?;
		let (cosmetic_ids, emote_ids) = split_emotes(cosmetics.iter());
		notify(&state, uuid, &cosmetic_ids, &emote_ids, false).await;
	}

	views(db, vec![row])
		.await?
		.pop()
		.map(Json)
		.ok_or(AdminPlayerError::Missing("No such subscription"))
}
