use std::{
	collections::{HashMap, HashSet},
	net::IpAddr,
};

use aide::{OperationIo, operation::OperationInput, transform::TransformOperation};
use axum::{
	Json,
	extract::{FromRequestParts, State},
	http::{StatusCode, request::Parts},
	response::{IntoResponse, Response},
};
use axum_client_ip::ClientIp;
use chrono::Utc;
use entities::{
	player_owned_cosmetic, prelude::*, referral, sea_orm_active_enums::TransactionProvider,
	tags_cosmetic, user,
};
use schemars::JsonSchema;
use sea_orm::{DbErr, prelude::*};
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use super::{
	grant::{GrantContext, grant_lines},
	resolve::{Product, dedupe},
	webhook::{broadcast, run},
};
use crate::{
	api::{
		ApiState,
		buyer::BuyerRegion,
		rate_limit::address_key,
		v0::account::NotImpersonated,
	},
	database::{DatabaseTransactionExt, DatabaseUserExt, OrderCharge},
	paynow::{
		Customer, PayNowError,
		checkouts::NewCheckout,
		models::{CreateCheckoutLine, OrderLine},
	},
	store::{
		pricing::{
			Quote, RegionalPrices, Rule, Sellable, live_rules, normalise_code, quote, redeem,
		},
		product_settings::{self, Key, Settings},
		subscriptions,
	},
};

/// Wrapped so aide leaves it out of the OpenAPI document. `None` when the
/// configured source cannot produce one: a sale is not worth failing over a
/// rate limit that cannot be applied.
pub(super) struct BuyerIp(Option<IpAddr>);

impl OperationInput for BuyerIp {
	fn operation_input(
		_ctx: &mut aide::generate::GenContext,
		_operation: &mut aide::openapi::Operation,
	) {
	}
}

impl FromRequestParts<ApiState> for BuyerIp {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState,
	) -> Result<Self, Self::Rejection> {
		Ok(Self(
			ClientIp::from_request_parts(parts, state)
				.await
				.map(|ClientIp(ip)| ip)
				.inspect_err(|_| {
					warn!("Unable to resolve the buyer's address; not rate limiting")
				})
				.ok(),
		))
	}
}

/// A basket larger than this is a bug or an attack, not a purchase.
const MAX_CHECKOUT_LINES: usize = 25;
/// Nobody legitimately stacks more codes than this, and PayNow rejects the
/// whole checkout if any one of them is invalid.
const MAX_PROMO_CODES: usize = 5;

#[derive(Debug, thiserror::Error, OperationIo)]
pub(super) enum CreateError {
	#[error("Unable to create checkout: {0}")]
	PayNow(#[from] PayNowError),
	#[error("PayNow did not return a checkout url")]
	MissingUrl,
	#[error("Player already owns {0}")]
	AlreadyOwned(String),
	#[error("Player is already subscribed to {0}")]
	AlreadySubscribed(String),
	#[error("A subscription has to be bought on its own")]
	SubscriptionNotAlone,
	#[error("Promo codes do not apply to subscriptions")]
	SubscriptionDiscount,
	#[error("No products were requested")]
	NoProducts,
	#[error("A checkout may contain at most {MAX_CHECKOUT_LINES} products")]
	TooManyProducts,
	#[error("Unknown product {0}")]
	UnknownProduct(String),
	#[error("At most {MAX_PROMO_CODES} promo codes may be applied")]
	TooManyPromoCodes,
	#[error("Unknown or expired promo code {0}")]
	UnknownPromoCode(String),
	#[error("Unknown creator code {0}")]
	UnknownReferral(String),
	#[error("{0} is not on sale right now")]
	NotAvailable(String),
	#[error("{0} cannot be gifted")]
	GiftingDisabled(String),
	#[error("The player does not own what {0} requires")]
	MissingRequirement(String),
	#[error("{0} is sold out")]
	SoldOut(String),
	#[error("The buyer has already bought {0} as many times as allowed")]
	LimitReached(String),
	#[error("{0}")]
	RejectedByProvider(String),
	#[error("Too many checkout attempts, try again in a minute")]
	RateLimited,
	#[error("Unable to check existing ownership: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for CreateError {
	fn into_response(self) -> axum::response::Response {
		crate::api::error_response(
			match self {
				CreateError::PayNow(_) => StatusCode::BAD_GATEWAY,
				CreateError::MissingUrl | CreateError::Database(_) => {
					StatusCode::INTERNAL_SERVER_ERROR
				}
				CreateError::AlreadyOwned(_)
				| CreateError::AlreadySubscribed(_)
				| CreateError::SoldOut(_)
				| CreateError::LimitReached(_) => StatusCode::CONFLICT,
				CreateError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
				CreateError::NoProducts
				| CreateError::TooManyProducts
				| CreateError::UnknownProduct(_)
				| CreateError::TooManyPromoCodes
				| CreateError::UnknownPromoCode(_)
				| CreateError::UnknownReferral(_)
				| CreateError::NotAvailable(_)
				| CreateError::GiftingDisabled(_)
				| CreateError::SubscriptionNotAlone
				| CreateError::SubscriptionDiscount
				| CreateError::MissingRequirement(_)
				| CreateError::RejectedByProvider(_) => StatusCode::BAD_REQUEST,
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CreateRequest {
	/// The Minecraft UUID of the receiving player
	player: Uuid,
	/// The Minecraft UUID of the buyer, None if player == buyer
	buyer: Option<Uuid>,
	/// The storefront product ids to charge for, one checkout line each
	products: Vec<String>,
	/// Promo codes to apply. An invalid one fails the whole checkout, so the
	/// buyer is told which.
	#[serde(default)]
	promo_codes: Vec<String>,
	/// A creator code, from the buyer or a tracked link's `ref`. Its coupon,
	/// if any, applies on its own.
	#[serde(default)]
	referral: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CreateResponse {
	/// The hosted checkout page url to redirect the buyer to, or the return
	/// url when the basket was free and granted straight away
	url: String,
	/// True when the basket was free and already granted, so there is nothing
	/// to open
	completed: bool,
}

pub fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("createCheckout")
		.summary("Create a checkout")
		.description(concat!(
			"Creates a hosted checkout for one or more cosmetics/emotes using ",
			"the store product ids returned from the cosmetic and bundle view ",
			"endpoints. Responds 409 naming the cosmetics if the receiving ",
			"player already owns any of them or a product is sold out or at the ",
			"buyer's limit, and 400 if a product id does not resolve to an ",
			"enabled cosmetic or bundle, is outside its sale window, cannot be ",
			"gifted, needs a cosmetic the player lacks, or a promo code or ",
			"creator code is rejected. A basket that totals nothing after ",
			"discounts is granted immediately without a hosted checkout, and ",
			"the return url is sent back instead with `completed` set. A ",
			"subscription must be bought alone, not as a gift and without ",
			"discounts; 409 when the player already has it renewing."
		))
		.tag("checkout")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_: NotImpersonated,
	BuyerIp(ip): BuyerIp,
	buyer_region: BuyerRegion,
	Json(request): Json<CreateRequest>,
) -> Result<Json<CreateResponse>, CreateError> {
	let CreateRequest {
		player,
		products,
		buyer,
		promo_codes,
		referral,
	} = request;
	let buyer = buyer.unwrap_or(player);

	enforce_rate_limit(&state, ip).await?;

	let promo_codes = dedupe(
		promo_codes
			.into_iter()
			.map(|code| code.trim().to_owned())
			.filter(|code| !code.is_empty())
			.collect(),
	);
	if promo_codes.len() > MAX_PROMO_CODES {
		return Err(CreateError::TooManyPromoCodes);
	}

	let referral = find_referral(&state, referral.as_deref()).await?;

	let products = dedupe(products);
	if products.is_empty() {
		return Err(CreateError::NoProducts);
	}
	if products.len() > MAX_CHECKOUT_LINES {
		return Err(CreateError::TooManyProducts);
	}

	let resolved =
		super::resolve::resolve_products(&state.database, &products, true).await?;

	// An unresolvable line would still be charged, then grant nothing.
	for product_id in &products {
		if !resolved.contains_key(product_id) {
			return Err(CreateError::UnknownProduct(product_id.clone()));
		}
	}

	let keys: Vec<Key> = resolved.values().map(Product::key).collect();
	let settings = product_settings::load(&state.database, &keys).await?;

	let basket: Vec<(String, bool)> = products
		.iter()
		.filter_map(|id| resolved.get(id))
		.map(|product| (product.name(), is_subscription(product, &settings)))
		.collect();
	let subscription = subscription_rules(&basket, buyer != player, !promo_codes.is_empty())?;
	// Renewing extends what it grants, so owning it is no reason to refuse.
	if subscription {
		reject_already_subscribed(&state, player, &resolved).await?;
	} else {
		let cosmetics: Vec<_> = resolved
			.values()
			.flat_map(Product::cosmetics)
			.cloned()
			.collect();
		reject_already_owned(&state, player, &cosmetics).await?;
	}

	enforce_settings(&state, &products, &resolved, &settings, player, buyer).await?;

	// Priced here, not at PayNow: the sales and coupons are ours, and the
	// buyer has to be charged the number the store showed them.
	let BuyerRegion { country, region } = buyer_region;
	let region_id = region.as_ref().map(|region| region.id.clone());
	let prices = RegionalPrices::load(&state.database, region, &keys).await?;
	let applied = apply_discounts(
		&state,
		&products,
		&resolved,
		&settings,
		&prices,
		&promo_codes,
		// PayNow's coupons are not usable on a subscription.
		referral
			.as_ref()
			.and_then(|(_, coupon)| coupon.as_deref())
			.filter(|_| !subscription),
		buyer,
	)
	.await?;

	let referral = referral.map(|(code, _)| code);
	let mut metadata = HashMap::from([
		("player".to_string(), player.to_string()),
		("buyer".to_string(), buyer.to_string()),
		("products".to_string(), products.join(",")),
		(
			"quoted_discount".to_string(),
			applied.quote.discount_minor.to_string(),
		),
	]);
	if let Some(code) = &referral {
		metadata.insert("referral".to_string(), code.clone());
	}
	if let Some(region) = region_id {
		metadata.insert("region".to_string(), region);
	}
	if let Some(country) = &country {
		metadata.insert("country".to_string(), country.clone());
	}

	if applied.quote.total_minor == 0 && !subscription {
		return grant_free(&state, player, buyer, applied.quote, metadata, referral).await;
	}

	let buyer_customer = customer_id(&state, buyer).await?;
	let player_customer = if buyer == player {
		buyer_customer.clone()
	} else {
		customer_id(&state, player).await?
	};

	let lines = products
		.iter()
		.map(|product_id| CreateCheckoutLine {
			product_id: product_id.clone(),
			quantity: 1,
			// The checkout's customer is who pays; the line's is who receives.
			gift_to_customer_id: (buyer != player).then(|| player_customer.clone()),
			subscription: subscription.then_some(true),
		})
		.collect();

	let session = state
		.paynow
		.client
		.create_checkout(NewCheckout {
			customer_id: &buyer_customer,
			lines,
			// Sales apply on their own; codes have to be passed.
			promo_codes: applied.codes,
			return_url: &state.paynow.return_url,
			cancel_url: &state.paynow.cancel_url,
			metadata,
			customer: Customer {
				ip,
				country: country.as_deref(),
			},
		})
		.await
		// Everything else was validated first, so PayNow blaming the request
		// means a code the buyer can correct.
		.map_err(|error| match error.message() {
			Some(message) if error.is_client_error() => {
				CreateError::RejectedByProvider(message.to_owned())
			}
			_ => CreateError::PayNow(error),
		})?;

	session
		.url
		.map(|url| {
			Json(CreateResponse {
				url,
				completed: false,
			})
		})
		.ok_or(CreateError::MissingUrl)
}

/// Granted here the way the webhook grants a paid order, as a Polyfrost
/// checkout so limits, stock and analytics still count it.
async fn grant_free(
	state: &ApiState,
	player: Uuid,
	buyer: Uuid,
	quote: Quote,
	metadata: HashMap<String, String>,
	referral: Option<String>,
) -> Result<Json<CreateResponse>, CreateError> {
	let order_id = Uuid::now_v7().to_string();
	let now = Utc::now();
	let lines: Vec<OrderLine> = quote
		.lines
		.iter()
		.enumerate()
		.map(|(index, line)| OrderLine {
			id: format!("{order_id}-{index}"),
			product_id: line.product_id.clone(),
			quantity: 1,
			price: line.list_minor,
			discount_amount: line.discount_minor,
			..Default::default()
		})
		.collect();
	let discount_ids: HashSet<i32> = quote
		.lines
		.iter()
		.flat_map(|line| &line.applied)
		.map(|applied| applied.discount_id)
		.collect();

	let grants = run(state, move |txn| {
		Box::pin(async move {
			let user = User::get_or_create(txn, player).await?;
			let buyer_id = if buyer == player {
				None
			} else {
				Some(User::get_or_create(txn, buyer).await?.id)
			};

			let transaction = Transaction::get_or_create_order(
				txn,
				TransactionProvider::Polyfrost,
				user.id,
				buyer_id,
				&order_id,
				serde_json::json!({
					"order_id": order_id,
					"checkout_metadata": metadata,
				}),
				OrderCharge {
					amount_minor: Some(0),
					currency: Some(quote.currency.clone()),
					discount_minor: Some(quote.discount_minor),
					subtotal_minor: Some(0),
					tax_minor: Some(0),
					ordered_at: Some(now),
					completed_at: Some(now),
					..Default::default()
				},
				referral,
			)
			.await?;

			let grants = grant_lines(
				txn,
				GrantContext {
					player,
					transaction: &transaction,
					currency: quote.currency,
					completed_at: now,
				},
				&lines,
			)
			.await?;

			for discount_id in discount_ids {
				redeem(txn, discount_id, buyer_id.unwrap_or(user.id), Some(transaction.id))
					.await?;
			}

			Ok(Some(grants))
		})
	})
	.await?;

	if let Some(grants) = grants {
		broadcast(state, grants, false).await;
	}

	Ok(Json(CreateResponse {
		url: state.paynow.return_url.clone(),
		completed: true,
	}))
}

/// The endpoint is unauthenticated and creates a storefront customer as a
/// side effect, so one address cannot be allowed to hammer it.
async fn enforce_rate_limit(
	state: &ApiState,
	ip: Option<IpAddr>,
) -> Result<(), CreateError> {
	let Some(ip) = ip else {
		return Ok(());
	};

	match state.checkout_limit.check(address_key(ip)).await {
		Some(_) => Err(CreateError::RateLimited),
		None => Ok(()),
	}
}

/// The code as stored, and its coupon's code if it has one.
async fn find_referral(
	state: &ApiState,
	code: Option<&str>,
) -> Result<Option<(String, Option<String>)>, CreateError> {
	let Some(code) = code.map(normalise_code).filter(|code| !code.is_empty()) else {
		return Ok(None);
	};

	let Some((referral, discount)) = Referral::find_by_id(&code)
		.filter(referral::Column::Enabled.eq(true))
		.find_also_related(Discount)
		.one(&state.database)
		.await?
	else {
		return Err(CreateError::UnknownReferral(code));
	};

	Ok(Some((
		referral.code,
		discount.and_then(|discount| discount.code),
	)))
}

async fn reject_already_owned(
	state: &ApiState,
	player: Uuid,
	cosmetics: &[entities::cosmetic::Model],
) -> Result<(), CreateError> {
	if cosmetics.is_empty() {
		return Ok(());
	}

	let Some(user) = User::find()
		.filter(user::Column::MinecraftUuid.eq(player))
		.one(&state.database)
		.await?
	else {
		return Ok(());
	};

	let owned: Vec<i32> = PlayerOwnedCosmetic::find()
		.filter(player_owned_cosmetic::Column::PlayerId.eq(user.id))
		// A rental can be extended or bought outright.
		.filter(player_owned_cosmetic::Column::ExpiresAt.is_null())
		.filter(
			player_owned_cosmetic::Column::CosmeticId
				.is_in(cosmetics.iter().map(|cosmetic| cosmetic.id)),
		)
		.all(&state.database)
		.await?
		.into_iter()
		.map(|owned| owned.cosmetic_id)
		.collect();

	if owned.is_empty() {
		return Ok(());
	}

	Err(CreateError::AlreadyOwned(
		cosmetics
			.iter()
			.filter(|cosmetic| owned.contains(&cosmetic.id))
			.map(super::resolve::display_name)
			.collect::<Vec<_>>()
			.join(", "),
	))
}

fn is_subscription(product: &Product, settings: &HashMap<Key, Settings>) -> bool {
	settings
		.get(&product.key())
		.is_some_and(|settings| settings.model.subscription_months.is_some())
}

/// Whether the basket of (name, is subscription) buys a subscription, which
/// must be bought alone, for oneself, with no promo codes.
fn subscription_rules(
	basket: &[(String, bool)],
	gift: bool,
	promo_codes: bool,
) -> Result<bool, CreateError> {
	let Some((name, _)) = basket.iter().find(|(_, subscription)| *subscription) else {
		return Ok(false);
	};
	if basket.len() > 1 {
		return Err(CreateError::SubscriptionNotAlone);
	}
	if gift {
		return Err(CreateError::GiftingDisabled(name.clone()));
	}
	if promo_codes {
		return Err(CreateError::SubscriptionDiscount);
	}
	Ok(true)
}

/// A subscription that is ending can be bought again.
async fn reject_already_subscribed(
	state: &ApiState,
	player: Uuid,
	resolved: &HashMap<String, Product>,
) -> Result<(), CreateError> {
	let Some(player_id) = user_id(state, player).await? else {
		return Ok(());
	};
	for product in resolved.values() {
		if let Key::Bundle(bundle_id) = product.key()
			&& subscriptions::renewing(&state.database, player_id, bundle_id).await?
		{
			return Err(CreateError::AlreadySubscribed(product.name()));
		}
	}
	Ok(())
}

/// Stock is checked, not reserved: it is virtual, so a rare oversell by a
/// racing checkout costs nothing.
async fn enforce_settings(
	state: &ApiState,
	product_ids: &[String],
	resolved: &HashMap<String, Product>,
	settings: &HashMap<Key, Settings>,
	player: Uuid,
	buyer: Uuid,
) -> Result<(), CreateError> {
	if settings.is_empty() {
		return Ok(());
	}

	let now = Utc::now().fixed_offset();
	let sold = product_settings::sold(&state.database, settings).await?;
	let player_id = user_id(state, player).await?;
	let buyer_id = if buyer == player {
		player_id
	} else {
		user_id(state, buyer).await?
	};

	let owned: HashSet<i32> = match player_id {
		Some(id) if settings.values().any(|s| !s.requirements.is_empty()) => {
			PlayerOwnedCosmetic::find()
				.filter(player_owned_cosmetic::Column::PlayerId.eq(id))
				.all(&state.database)
				.await?
				.into_iter()
				.map(|row| row.cosmetic_id)
				.collect()
		}
		_ => HashSet::new(),
	};

	for product in product_ids.iter().filter_map(|id| resolved.get(id)) {
		let key = product.key();
		let Some(settings) = settings.get(&key) else {
			continue;
		};
		let model = &settings.model;

		if !settings.is_available(now) {
			return Err(CreateError::NotAvailable(product.name()));
		}
		if model.gifting_disabled && buyer != player {
			return Err(CreateError::GiftingDisabled(product.name()));
		}
		if !settings.requirements_met(&owned) {
			return Err(CreateError::MissingRequirement(product.name()));
		}
		if model
			.stock_limit
			.is_some_and(|limit| sold.get(&key).copied().unwrap_or(0) >= i64::from(limit))
		{
			return Err(CreateError::SoldOut(product.name()));
		}
		if let (Some(limit), Some(buyer_id)) = (model.customer_limit, buyer_id)
			&& product_settings::bought_by(&state.database, key, model, buyer_id).await?
				>= u64::try_from(limit).unwrap_or(0)
		{
			return Err(CreateError::LimitReached(product.name()));
		}
	}

	Ok(())
}

async fn user_id(state: &ApiState, player: Uuid) -> Result<Option<i32>, CreateError> {
	Ok(User::find()
		.filter(user::Column::MinecraftUuid.eq(player))
		.one(&state.database)
		.await?
		.map(|user| user.id))
}

/// Cached on the user row so a repeat checkout skips the lookup.
async fn customer_id(state: &ApiState, player: Uuid) -> Result<String, CreateError> {
	let username = User::find()
		.filter(user::Column::MinecraftUuid.eq(player))
		.one(&state.database)
		.await?
		.and_then(|user| user.username);

	// Not cached: a stored id outlives its customer or a store switch, and
	// PayNow then rejects the checkout with "customer not found".
	let customer = state
		.paynow
		.client
		.get_or_create_customer(player, username.as_deref())
		.await?;

	Ok(customer.id)
}

/// What a basket's discounts resolved to: the ids to record once the order
/// completes, and the codes PayNow needs to charge the same total.
struct AppliedDiscounts {
	/// As PayNow knows them.
	codes: Vec<String>,
	/// What PayNow should charge, checked against the order it reports.
	quote: Quote,
}

/// Quotes the basket against our own sales and coupons.
#[expect(clippy::too_many_arguments, reason = "the whole basket")]
async fn apply_discounts(
	state: &ApiState,
	product_ids: &[String],
	resolved: &HashMap<String, Product>,
	settings: &HashMap<Key, Settings>,
	prices: &RegionalPrices,
	codes: &[String],
	referral_coupon: Option<&str>,
	buyer: Uuid,
) -> Result<AppliedDiscounts, CreateError> {
	let buyer_id = user_id(state, buyer).await?;

	let wanted: Vec<String> = codes
		.iter()
		.cloned()
		.chain(referral_coupon.map(str::to_owned))
		.collect();
	let mut live =
		live_rules(&state.database, &wanted, buyer_id, Utc::now().into()).await?;

	// A code that matched nothing is the buyer's typo, or a campaign that has
	// ended. Either way they should be told, not silently charged full price.
	// One PayNow does not carry cannot be charged there either.
	let honoured: HashSet<String> = live
		.iter()
		.filter(|discount| discount.model.paynow_id.is_some())
		.filter_map(|discount| discount.model.code.clone())
		.collect();
	let mut paynow_codes = Vec::with_capacity(codes.len());
	for code in codes {
		let code = normalise_code(code);
		if !honoured.contains(&code) {
			return Err(CreateError::UnknownPromoCode(code));
		}
		paynow_codes.push(code);
	}

	// Unlike a typed code, a lapsed referral coupon must not cost the sale.
	if let Some(code) = referral_coupon
		&& honoured.contains(code)
		&& !paynow_codes.iter().any(|known| known == code)
	{
		paynow_codes.push(code.to_owned());
	}
	live.retain(|discount| {
		discount
			.model
			.code
			.as_ref()
			.is_none_or(|code| paynow_codes.contains(code))
	});

	let tags = tags_by_cosmetic(state, resolved).await?;
	let lines: Vec<Sellable> = product_ids
		.iter()
		.filter_map(|product_id| {
			let product = resolved.get(product_id)?;
			// A bundle carries no tags of its own on PayNow, so none here.
			let tags: Vec<i32> = match product {
				Product::Bundle { .. } => Vec::new(),
				_ => product
					.cosmetics()
					.iter()
					.filter_map(|cosmetic| tags.get(&cosmetic.id))
					.flatten()
					.copied()
					.collect(),
			};

			let coupons_disabled = settings
				.get(&product.key())
				.is_some_and(|settings| settings.model.coupons_disabled);

			let mut line = product.sellable(product_id, &tags, coupons_disabled, prices);
			line.discounts_disabled = is_subscription(product, settings);
			Some(line)
		})
		.collect();

	let rules: Vec<Rule> = live.iter().map(|discount| discount.rule.clone()).collect();
	Ok(AppliedDiscounts {
		codes: paynow_codes,
		quote: quote(&lines, &rules, CHECKOUT_CURRENCY),
	})
}

/// Tag ids per cosmetic, for the rules that target a tag.
async fn tags_by_cosmetic(
	state: &ApiState,
	resolved: &HashMap<String, Product>,
) -> Result<HashMap<i32, Vec<i32>>, CreateError> {
	let ids: Vec<i32> = resolved
		.values()
		.flat_map(Product::cosmetics)
		.map(|cosmetic| cosmetic.id)
		.collect();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}

	let mut tags: HashMap<i32, Vec<i32>> = HashMap::new();
	for row in TagsCosmetic::find()
		.filter(tags_cosmetic::Column::CosmeticId.is_in(ids))
		.all(&state.database)
		.await?
	{
		tags.entry(row.cosmetic_id).or_default().push(row.tag_id);
	}

	Ok(tags)
}

/// The store sells in one currency; `provision-paynow` refuses to run against
/// a store that does not.
const CHECKOUT_CURRENCY: &str = "usd";

#[cfg(test)]
mod tests {
	use super::*;

	fn basket(lines: &[(&str, bool)]) -> Vec<(String, bool)> {
		lines
			.iter()
			.map(|(name, subscription)| ((*name).to_owned(), *subscription))
			.collect()
	}

	#[test]
	fn a_subscription_is_bought_alone_for_oneself_undiscounted() {
		let plan = basket(&[("Plus", true)]);
		assert!(matches!(subscription_rules(&plan, false, false), Ok(true)));
		assert!(matches!(
			subscription_rules(&basket(&[("Cape", false), ("Hat", false)]), true, true),
			Ok(false)
		));
		assert!(matches!(
			subscription_rules(&basket(&[("Plus", true), ("Cape", false)]), false, false),
			Err(CreateError::SubscriptionNotAlone)
		));
		assert!(matches!(
			subscription_rules(&plan, true, false),
			Err(CreateError::GiftingDisabled(name)) if name == "Plus"
		));
		assert!(matches!(
			subscription_rules(&plan, false, true),
			Err(CreateError::SubscriptionDiscount)
		));
	}
}
