use std::{
	collections::{BTreeMap, HashMap, HashSet},
	sync::LazyLock,
	time::Duration,
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
};
use chrono::{NaiveDate, Utc};
use entities::{
	bundles, discount, prelude::*, sea_orm_active_enums::TransactionStatus, transaction,
	transaction_line,
};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, Condition, DatabaseConnection, DbErr, EntityTrait, FromQueryResult,
	QueryFilter as _, QuerySelect as _, QueryTrait as _,
	prelude::{DateTimeWithTimeZone, Json as JsonValue},
	sea_query::Expr,
};
use serde::Serialize;
use serde_json::from_value;

use super::{
	AnalyticsError, AnalyticsPeriod, booked_at, end_exclusive, item_names, purchases,
	resolve_series_bounds,
};
use crate::{
	api::{
		ApiState,
		permissions::{Require, perm},
	},
	paynow::models::AppliedCoupon,
	utils::time::start_of_day,
};

static ORDERS: LazyLock<Cache<(NaiveDate, NaiveDate), OrdersResponse>> =
	LazyLock::new(|| {
		Cache::builder()
			.max_capacity(64)
			.time_to_live(Duration::from_secs(5 * 60))
			.build()
	});

#[derive(Debug, Clone, FromQueryResult)]
struct OrderRow {
	id: i32,
	player_id: i32,
	buyer: Option<i32>,
	status: TransactionStatus,
	amount_minor: Option<i64>,
	discount_minor: Option<i64>,
	tax_minor: Option<i64>,
	refunded_minor: i64,
	refunded_at: Option<DateTimeWithTimeZone>,
	charged_back_at: Option<DateTimeWithTimeZone>,
	billing_country: Option<String>,
	referral_code: Option<String>,
	applied_coupons: Option<JsonValue>,
	booked_at: DateTimeWithTimeZone,
}

impl OrderRow {
	fn payer(&self) -> i32 {
		self.buyer.unwrap_or(self.player_id)
	}

	fn is_gift(&self) -> bool {
		self.buyer.is_some_and(|buyer| buyer != self.player_id)
	}
}

#[derive(Debug, Clone, FromQueryResult)]
struct LineRow {
	transaction_id: i32,
	product_id: String,
	product_name: Option<String>,
	bundle_id: Option<i32>,
	cosmetic_group_id: Option<i32>,
	cosmetic_id: Option<i32>,
	quantity: i32,
	discount_minor: i64,
	total_minor: i64,
	returned_minor: i64,
	returned_at: Option<DateTimeWithTimeZone>,
	sale_id: Option<String>,
}

/// Bundle, cosmetic group, standalone cosmetic, and the store's product id
/// for a line none of them matched.
type ProductKey = (Option<i32>, Option<i32>, Option<i32>, Option<String>);

impl LineRow {
	/// What was sold: a bundle wins over the group, the group over a cosmetic.
	fn product(&self) -> ProductKey {
		match (self.bundle_id, self.cosmetic_group_id, self.cosmetic_id) {
			(Some(id), _, _) => (Some(id), None, None, None),
			(None, Some(id), _) => (None, Some(id), None, None),
			(None, None, Some(id)) => (None, None, Some(id), None),
			(None, None, None) => (None, None, None, Some(self.product_id.clone())),
		}
	}
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub(super) struct OrderTotals {
	/// Orders booked in the period, free ones included.
	orders: i64,
	/// Orders with `amount_minor > 0`.
	paid_orders: i64,
	/// Orders with `amount_minor = 0`, e.g. a free instant checkout.
	free_orders: i64,
	/// Orders with no recorded amount; counted in `orders` but in neither split.
	unpriced_orders: i64,
	/// Orders whose buyer is not the receiving player.
	gift_orders: i64,
	/// Distinct buyers of `orders`.
	buyers: i64,
	/// Distinct buyers of `paid_orders`.
	paying_buyers: i64,
	/// Buyers whose first order ever is booked in the period.
	new_buyers: i64,
	/// Buyers in the period with two or more orders ever, up to the period's end.
	repeat_buyers: i64,
	/// Sum of `amount_minor` over `orders`, tax included.
	gross_minor: i64,
	/// Sum of `tax_minor` over `orders`; an order without one adds 0.
	tax_minor: i64,
	/// `gross_minor - tax_minor`.
	net_of_tax_minor: i64,
	/// Sum of `discount_minor` over `orders`.
	discount_minor: i64,
	/// Orders with money refunded, booked on `refunded_at`.
	refunds: i64,
	/// Sum of `refunded_minor` over `refunds`.
	refund_minor: i64,
	/// Orders disputed, booked on `charged_back_at`.
	chargebacks: i64,
	/// `amount_minor - refunded_minor` over `chargebacks`, so a part refunded
	/// first is not subtracted twice.
	chargeback_minor: i64,
	/// `gross_minor - refund_minor - chargeback_minor`, tax included.
	net_revenue_minor: i64,
	/// Gross of paid orders over `paid_orders`, rounded down. Null without any.
	average_paid_order_minor: Option<i64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub(super) struct OrderDay {
	day: NaiveDate,
	orders: i64,
	paid_orders: i64,
	free_orders: i64,
	/// Distinct buyers that day.
	buyers: i64,
	gross_minor: i64,
	tax_minor: i64,
	discount_minor: i64,
	refund_minor: i64,
	chargeback_minor: i64,
	net_revenue_minor: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct CountryOrders {
	/// ISO country from the billing address; null when the store had none.
	country: Option<String>,
	orders: i64,
	buyers: i64,
	gross_minor: i64,
	tax_minor: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct CouponOrders {
	/// PayNow's coupon id.
	coupon_id: String,
	/// Our discount mirrored to that coupon, when one still is.
	discount_id: Option<i32>,
	name: Option<String>,
	code: Option<String>,
	/// Orders in the period it was applied to.
	uses: i64,
	/// What it took off those orders.
	discount_minor: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct SaleOrders {
	/// PayNow's sale id.
	sale_id: String,
	discount_id: Option<i32>,
	name: Option<String>,
	/// Orders with at least one line priced by it.
	orders: i64,
	units: i64,
	/// Sum of those lines' `total_minor`.
	gross_minor: i64,
	/// Sum of those lines' `discount_minor`.
	discount_minor: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct CreatorCodeOrders {
	code: String,
	orders: i64,
	gross_minor: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct ProductOrders {
	/// Exactly one of the three ids is set, or none for a product we can no
	/// longer map, which is then told apart by `product_id`.
	bundle_id: Option<i32>,
	cosmetic_group_id: Option<i32>,
	cosmetic_id: Option<i32>,
	product_id: String,
	name: Option<String>,
	/// Orders in the period with a line for it.
	orders: i64,
	units: i64,
	/// Sum of those lines' `total_minor`.
	gross_minor: i64,
	/// Sum of `returned_minor` over its lines returned in the period, whenever
	/// they were sold.
	refunded_minor: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct OrdersResponse {
	start: NaiveDate,
	end: NaiveDate,
	totals: OrderTotals,
	days: Vec<OrderDay>,
	countries: Vec<CountryOrders>,
	coupons: Vec<CouponOrders>,
	sales: Vec<SaleOrders>,
	creator_codes: Vec<CreatorCodeOrders>,
	/// By `gross_minor`, highest first.
	products: Vec<ProductOrders>,
}

pub(super) fn orders_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsOrders")
		.summary("Get order analytics")
		.description(
			"Orders placed through a storefront (Stripe, PayNow, or the free \
			 instant checkout) whose status is completed, refunded, partially \
			 refunded or charged back. Admin grants, event rewards and in-game \
			 grants are not orders. `start` and `end` are inclusive UTC days and \
			 default like `/analytics/daily`.\n\n\
			 An order is booked on the UTC day it completed, or was created for \
			 rows that predate `completed_at`, and stays booked there if it is \
			 refunded later. A refund is booked on the day it was processed and \
			 a chargeback on the day it landed, so `net_revenue_minor` subtracts \
			 each once, in the period it happened. The buyer is whoever paid: \
			 the gifting player for a gift, else the receiving player.\n\n\
			 Breakdowns cover the orders booked in the period. Coupons come from \
			 PayNow's `applied_coupons` and sales from each line's `sale_id`, \
			 both matched to our discounts by their PayNow id. Products group \
			 lines by what was sold: a bundle, a cosmetic group, or a standalone \
			 cosmetic.\n\nAmounts are in minor units and not converted between \
			 currencies. Results are cached for five minutes. Requires \
			 `VIEW_ANALYTICS` and `VIEW_REVENUE`.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn orders_endpoint(
	State(state): State<ApiState>,
	_auth: Require<{ perm::VIEW_ANALYTICS | perm::VIEW_REVENUE }>,
	Query(period): Query<AnalyticsPeriod>,
) -> Result<Json<OrdersResponse>, AnalyticsError> {
	let (start, end) =
		resolve_series_bounds(period.validate()?, Utc::now().date_naive())?;

	Ok(Json(
		ORDERS
			.try_get_with((start, end), load(&state.database, start, end))
			.await?,
	))
}

async fn load(
	db: &DatabaseConnection,
	start: NaiveDate,
	end: NaiveDate,
) -> Result<OrdersResponse, DbErr> {
	let from = start_of_day(start);
	let until = end_exclusive(end);

	// Everything up to the period's end, so first and repeat orders are known.
	let orders = purchases()
		.filter(Expr::expr(booked_at()).lt(until))
		.select_only()
		.columns([
			transaction::Column::Id,
			transaction::Column::PlayerId,
			transaction::Column::Buyer,
			transaction::Column::Status,
			transaction::Column::AmountMinor,
			transaction::Column::DiscountMinor,
			transaction::Column::TaxMinor,
			transaction::Column::RefundedMinor,
			transaction::Column::RefundedAt,
			transaction::Column::ChargedBackAt,
			transaction::Column::BillingCountry,
			transaction::Column::ReferralCode,
			transaction::Column::AppliedCoupons,
		])
		.column_as(booked_at(), "booked_at")
		.into_model::<OrderRow>()
		.all(db)
		.await?;

	let relevant = purchases()
		.select_only()
		.column(transaction::Column::Id)
		.filter(
			Condition::any()
				.add(
					Expr::expr(booked_at())
						.gte(from)
						.and(Expr::expr(booked_at()).lt(until)),
				)
				.add(
					transaction::Column::RefundedAt
						.gte(from)
						.and(transaction::Column::RefundedAt.lt(until)),
				),
		)
		.into_query();
	let lines = TransactionLine::find()
		.filter(transaction_line::Column::TransactionId.in_subquery(relevant))
		.select_only()
		.columns([
			transaction_line::Column::TransactionId,
			transaction_line::Column::ProductId,
			transaction_line::Column::ProductName,
			transaction_line::Column::BundleId,
			transaction_line::Column::CosmeticGroupId,
			transaction_line::Column::CosmeticId,
			transaction_line::Column::Quantity,
			transaction_line::Column::DiscountMinor,
			transaction_line::Column::TotalMinor,
			transaction_line::Column::ReturnedMinor,
			transaction_line::Column::ReturnedAt,
			transaction_line::Column::SaleId,
		])
		.into_model::<LineRow>()
		.all(db)
		.await?;

	let mut report = aggregate(start, end, &orders, &lines);

	let paynow_ids: HashSet<&str> = report
		.coupons
		.iter()
		.map(|coupon| coupon.coupon_id.as_str())
		.chain(report.sales.iter().map(|sale| sale.sale_id.as_str()))
		.collect();
	let discounts: HashMap<String, discount::Model> = Discount::find()
		.filter(discount::Column::PaynowId.is_in(paynow_ids))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|row| Some((row.paynow_id.clone()?, row)))
		.collect();
	for coupon in &mut report.coupons {
		if let Some(row) = discounts.get(&coupon.coupon_id) {
			coupon.discount_id = Some(row.id);
			coupon.name = Some(row.name.clone());
			coupon.code.clone_from(&row.code);
		}
	}
	for sale in &mut report.sales {
		if let Some(row) = discounts.get(&sale.sale_id) {
			sale.discount_id = Some(row.id);
			sale.name = Some(row.name.clone());
		}
	}

	name_products(db, &mut report.products).await?;

	Ok(report)
}

/// Prefers the catalog's current name, else what the line was sold as.
async fn name_products(
	db: &DatabaseConnection,
	products: &mut [ProductOrders],
) -> Result<(), DbErr> {
	let bundle_names: HashMap<i32, String> = Bundles::find()
		.filter(bundles::Column::Id.is_in(products.iter().filter_map(|p| p.bundle_id)))
		.select_only()
		.columns([bundles::Column::Id, bundles::Column::Name])
		.into_tuple::<(i32, String)>()
		.all(db)
		.await?
		.into_iter()
		.collect();
	let (group_names, cosmetic_names) = item_names(
		db,
		products.iter().filter_map(|p| p.cosmetic_group_id),
		products.iter().filter_map(|p| p.cosmetic_id),
	)
	.await?;

	for product in products {
		let ids = (product.bundle_id, product.cosmetic_group_id, product.cosmetic_id);
		let current = match ids {
			(Some(id), _, _) => bundle_names.get(&id).cloned(),
			(None, Some(id), _) => group_names.get(&id).cloned(),
			(None, None, Some(id)) => cosmetic_names.get(&id).cloned().flatten(),
			(None, None, None) => None,
		};
		if current.is_some() {
			product.name = current;
		}
	}

	Ok(())
}

fn utc_date(at: DateTimeWithTimeZone) -> NaiveDate {
	at.naive_utc().date()
}

/// `orders` must hold every order booked up to `end`, and `lines` those of
/// orders booked or refunded in the period.
fn aggregate(
	start: NaiveDate,
	end: NaiveDate,
	orders: &[OrderRow],
	lines: &[LineRow],
) -> OrdersResponse {
	let in_period = |day: NaiveDate| day >= start && day <= end;
	let mut totals = OrderTotals::default();
	let mut days: BTreeMap<NaiveDate, OrderDay> = start
		.iter_days()
		.take_while(|day| *day <= end)
		.map(|day| (day, OrderDay { day, ..OrderDay::default() }))
		.collect();
	let mut day_buyers: HashSet<(NaiveDate, i32)> = HashSet::new();
	let mut buyers = HashSet::new();
	let mut paying_buyers = HashSet::new();
	// Per buyer: first order ever and how many up to `end`.
	let mut history: HashMap<i32, (NaiveDate, i64)> = HashMap::new();
	let mut countries: HashMap<Option<String>, (CountryOrders, HashSet<i32>)> =
		HashMap::new();
	let mut coupons: HashMap<String, CouponOrders> = HashMap::new();
	let mut codes: HashMap<String, CreatorCodeOrders> = HashMap::new();
	let mut booked = HashSet::new();
	let mut paid_gross = 0;

	for order in orders {
		let day = utc_date(order.booked_at);
		let payer = order.payer();
		let seen = history.entry(payer).or_insert((day, 0));
		seen.0 = seen.0.min(day);
		seen.1 += 1;

		if let Some(refunded_on) = order.refunded_at.map(utc_date)
			&& order.refunded_minor > 0
			&& in_period(refunded_on)
		{
			totals.refunds += 1;
			totals.refund_minor += order.refunded_minor;
			if let Some(point) = days.get_mut(&refunded_on) {
				point.refund_minor += order.refunded_minor;
			}
		}
		if let Some(charged_back_on) = order.charged_back_at.map(utc_date)
			&& order.status == TransactionStatus::Chargeback
			&& in_period(charged_back_on)
		{
			let lost = order.amount_minor.unwrap_or_default() - order.refunded_minor;
			totals.chargebacks += 1;
			totals.chargeback_minor += lost;
			if let Some(point) = days.get_mut(&charged_back_on) {
				point.chargeback_minor += lost;
			}
		}

		if !in_period(day) {
			continue;
		}
		booked.insert(order.id);
		let amount = order.amount_minor.unwrap_or_default();
		let tax = order.tax_minor.unwrap_or_default();
		let discount = order.discount_minor.unwrap_or_default();

		totals.orders += 1;
		match order.amount_minor {
			Some(0) => totals.free_orders += 1,
			Some(_) => {
				totals.paid_orders += 1;
				paid_gross += amount;
				paying_buyers.insert(payer);
			}
			None => totals.unpriced_orders += 1,
		}
		if order.is_gift() {
			totals.gift_orders += 1;
		}
		buyers.insert(payer);
		totals.gross_minor += amount;
		totals.tax_minor += tax;
		totals.discount_minor += discount;

		if let Some(point) = days.get_mut(&day) {
			point.orders += 1;
			match order.amount_minor {
				Some(0) => point.free_orders += 1,
				Some(_) => point.paid_orders += 1,
				None => {}
			}
			if day_buyers.insert((day, payer)) {
				point.buyers += 1;
			}
			point.gross_minor += amount;
			point.tax_minor += tax;
			point.discount_minor += discount;
		}

		let (country, country_buyers) = countries
			.entry(order.billing_country.clone())
			.or_insert_with(|| {
				(
					CountryOrders {
						country: order.billing_country.clone(),
						orders: 0,
						buyers: 0,
						gross_minor: 0,
						tax_minor: 0,
					},
					HashSet::new(),
				)
			});
		country.orders += 1;
		country.gross_minor += amount;
		country.tax_minor += tax;
		country_buyers.insert(payer);

		let applied: Vec<AppliedCoupon> = order
			.applied_coupons
			.clone()
			.and_then(|value| from_value(value).ok())
			.unwrap_or_default();
		let mut counted = HashSet::new();
		for coupon in applied {
			let entry =
				coupons.entry(coupon.coupon_id.clone()).or_insert_with(|| CouponOrders {
					coupon_id: coupon.coupon_id.clone(),
					discount_id: None,
					name: None,
					code: None,
					uses: 0,
					discount_minor: 0,
				});
			if counted.insert(coupon.coupon_id) {
				entry.uses += 1;
			}
			entry.discount_minor += coupon.usage_amount;
		}

		if let Some(code) = &order.referral_code {
			let entry = codes.entry(code.clone()).or_insert_with(|| CreatorCodeOrders {
				code: code.clone(),
				orders: 0,
				gross_minor: 0,
			});
			entry.orders += 1;
			entry.gross_minor += amount;
		}
	}

	totals.buyers = buyers.len().try_into().unwrap_or(i64::MAX);
	totals.paying_buyers = paying_buyers.len().try_into().unwrap_or(i64::MAX);
	for payer in &buyers {
		if let Some((first, count)) = history.get(payer) {
			if in_period(*first) {
				totals.new_buyers += 1;
			}
			if *count >= 2 {
				totals.repeat_buyers += 1;
			}
		}
	}
	totals.net_of_tax_minor = totals.gross_minor - totals.tax_minor;
	totals.net_revenue_minor =
		totals.gross_minor - totals.refund_minor - totals.chargeback_minor;
	totals.average_paid_order_minor = paid_gross.checked_div(totals.paid_orders);
	for point in days.values_mut() {
		point.net_revenue_minor =
			point.gross_minor - point.refund_minor - point.chargeback_minor;
	}

	let refunded_on: HashMap<i32, NaiveDate> = orders
		.iter()
		.filter_map(|order| Some((order.id, utc_date(order.refunded_at?))))
		.collect();
	let mut sales: HashMap<String, (SaleOrders, HashSet<i32>)> = HashMap::new();
	let mut products: HashMap<ProductKey, (ProductOrders, HashSet<i32>)> = HashMap::new();
	for line in lines {
		let sold = booked.contains(&line.transaction_id);
		let returned = line.returned_minor > 0
			&& line
				.returned_at
				.map(utc_date)
				.or_else(|| refunded_on.get(&line.transaction_id).copied())
				.is_some_and(in_period);
		if !sold && !returned {
			continue;
		}

		let key = line.product();
		let (product, product_orders) = products.entry(key.clone()).or_insert_with(|| {
			(
				ProductOrders {
					bundle_id: key.0,
					cosmetic_group_id: key.1,
					cosmetic_id: key.2,
					product_id: line.product_id.clone(),
					name: None,
					orders: 0,
					units: 0,
					gross_minor: 0,
					refunded_minor: 0,
				},
				HashSet::new(),
			)
		});
		if product.name.is_none() {
			product.name.clone_from(&line.product_name);
		}
		if returned {
			product.refunded_minor += line.returned_minor;
		}
		if !sold {
			continue;
		}

		let units = i64::from(line.quantity);
		product_orders.insert(line.transaction_id);
		product.units += units;
		product.gross_minor += line.total_minor;

		if let Some(sale_id) = &line.sale_id {
			let (sale, sale_orders) = sales.entry(sale_id.clone()).or_insert_with(|| {
				(
					SaleOrders {
						sale_id: sale_id.clone(),
						discount_id: None,
						name: None,
						orders: 0,
						units: 0,
						gross_minor: 0,
						discount_minor: 0,
					},
					HashSet::new(),
				)
			});
			sale_orders.insert(line.transaction_id);
			sale.units += units;
			sale.gross_minor += line.total_minor;
			sale.discount_minor += line.discount_minor;
		}
	}

	let count = |set: &HashSet<i32>| -> i64 { set.len().try_into().unwrap_or(i64::MAX) };
	let mut countries: Vec<CountryOrders> = countries
		.into_values()
		.map(|(mut country, buyers)| {
			country.buyers = count(&buyers);
			country
		})
		.collect();
	countries
		.sort_by(|a, b| b.gross_minor.cmp(&a.gross_minor).then(b.orders.cmp(&a.orders)));
	let mut coupons: Vec<CouponOrders> = coupons.into_values().collect();
	coupons
		.sort_by(|a, b| b.uses.cmp(&a.uses).then_with(|| a.coupon_id.cmp(&b.coupon_id)));
	let mut sales: Vec<SaleOrders> = sales
		.into_values()
		.map(|(mut sale, orders)| {
			sale.orders = count(&orders);
			sale
		})
		.collect();
	sales.sort_by(|a, b| {
		b.gross_minor
			.cmp(&a.gross_minor)
			.then_with(|| a.sale_id.cmp(&b.sale_id))
	});
	let mut creator_codes: Vec<CreatorCodeOrders> = codes.into_values().collect();
	creator_codes.sort_by(|a, b| {
		b.gross_minor
			.cmp(&a.gross_minor)
			.then_with(|| a.code.cmp(&b.code))
	});
	let mut products: Vec<ProductOrders> = products
		.into_values()
		.map(|(mut product, orders)| {
			product.orders = count(&orders);
			product
		})
		.collect();
	products.sort_by(|a, b| {
		b.gross_minor
			.cmp(&a.gross_minor)
			.then(b.units.cmp(&a.units))
			.then_with(|| a.product_id.cmp(&b.product_id))
	});

	OrdersResponse {
		start,
		end,
		totals,
		days: days.into_values().collect(),
		countries,
		coupons,
		sales,
		creator_codes,
		products,
	}
}

#[cfg(test)]
mod tests {
	use chrono::{NaiveDate, TimeZone, Utc};
	use entities::sea_orm_active_enums::TransactionStatus;
	use sea_orm::prelude::DateTimeWithTimeZone;
	use serde_json::json;

	use super::{LineRow, OrderRow, OrderTotals, aggregate};

	fn at(month: u32, day: u32) -> DateTimeWithTimeZone {
		Utc.with_ymd_and_hms(2026, month, day, 12, 0, 0)
			.single()
			.expect("valid time")
			.fixed_offset()
	}

	fn order(
		id: i32,
		player_id: i32,
		amount: Option<i64>,
		booked_at: DateTimeWithTimeZone,
	) -> OrderRow {
		OrderRow {
			id,
			player_id,
			buyer: None,
			status: TransactionStatus::Completed,
			amount_minor: amount,
			discount_minor: None,
			tax_minor: None,
			refunded_minor: 0,
			refunded_at: None,
			charged_back_at: None,
			billing_country: None,
			referral_code: None,
			applied_coupons: None,
			booked_at,
		}
	}

	fn line(transaction_id: i32, total: i64) -> LineRow {
		LineRow {
			transaction_id,
			product_id: format!("product-{transaction_id}"),
			product_name: None,
			bundle_id: None,
			cosmetic_group_id: None,
			cosmetic_id: None,
			quantity: 1,
			discount_minor: 0,
			total_minor: total,
			returned_minor: 0,
			returned_at: None,
			sale_id: None,
		}
	}

	#[test]
	fn books_sales_refunds_and_chargebacks_once_each() {
		let day = |day| NaiveDate::from_ymd_opt(2026, 12, day).expect("valid day");
		let orders = vec![
			// An earlier order makes player 1 a repeat, not a new, buyer.
			order(1, 1, Some(1000), at(11, 20)),
			OrderRow {
				discount_minor: Some(300),
				referral_code: Some("LYN".into()),
				billing_country: Some("DE".into()),
				applied_coupons: Some(json!([
					{ "coupon_id": "c1", "usage_amount": 300 }
				])),
				..order(2, 1, Some(2000), at(12, 1))
			},
			// A free gift from player 2 to player 3.
			OrderRow {
				buyer: Some(2),
				applied_coupons: Some(json!([
					{ "coupon_id": "c1", "usage_amount": 500 }
				])),
				..order(3, 3, Some(0), at(12, 2))
			},
			// Sold before the period, refunded in it.
			OrderRow {
				status: TransactionStatus::Refunded,
				refunded_minor: 1500,
				refunded_at: Some(at(12, 2)),
				..order(4, 4, Some(1500), at(11, 25))
			},
			OrderRow {
				status: TransactionStatus::PartiallyRefunded,
				tax_minor: Some(500),
				refunded_minor: 1000,
				refunded_at: Some(at(12, 3)),
				..order(5, 5, Some(3000), at(12, 3))
			},
			// Partly refunded earlier, then disputed: only the rest is lost.
			OrderRow {
				status: TransactionStatus::Chargeback,
				refunded_minor: 300,
				refunded_at: Some(at(11, 29)),
				charged_back_at: Some(at(12, 2)),
				..order(6, 6, Some(800), at(11, 28))
			},
			order(7, 2, None, at(12, 3)),
			// After the period: ignored.
			order(8, 9, Some(9999), at(12, 4)),
		];
		let lines = vec![
			LineRow {
				cosmetic_group_id: Some(10),
				cosmetic_id: Some(11),
				discount_minor: 200,
				sale_id: Some("s1".into()),
				..line(2, 2000)
			},
			LineRow {
				bundle_id: Some(7),
				returned_minor: 1000,
				..line(5, 3000)
			},
			LineRow {
				cosmetic_group_id: Some(10),
				returned_minor: 1500,
				returned_at: Some(at(12, 2)),
				..line(4, 1500)
			},
		];

		let report = aggregate(day(1), day(3), &orders, &lines);

		assert_eq!(report.totals, OrderTotals {
			orders: 4,
			paid_orders: 2,
			free_orders: 1,
			unpriced_orders: 1,
			gift_orders: 1,
			buyers: 3,
			paying_buyers: 2,
			new_buyers: 2,
			repeat_buyers: 2,
			gross_minor: 5000,
			tax_minor: 500,
			net_of_tax_minor: 4500,
			discount_minor: 300,
			refunds: 2,
			refund_minor: 2500,
			chargebacks: 1,
			chargeback_minor: 500,
			net_revenue_minor: 2000,
			average_paid_order_minor: Some(2500),
		});

		let net: Vec<_> = report
			.days
			.iter()
			.map(|point| (point.day, point.net_revenue_minor))
			.collect();
		assert_eq!(net, [(day(1), 2000), (day(2), -2000), (day(3), 2000)]);
		assert_eq!(report.days[2].buyers, 2);
		assert_eq!(
			report.days.iter().map(|point| point.net_revenue_minor).sum::<i64>(),
			report.totals.net_revenue_minor
		);

		assert_eq!(report.coupons.len(), 1);
		assert_eq!((report.coupons[0].uses, report.coupons[0].discount_minor), (2, 800));
		assert_eq!(report.creator_codes.len(), 1);
		let code = &report.creator_codes[0];
		assert_eq!((code.orders, code.gross_minor), (1, 2000));
		assert_eq!(report.sales.len(), 1);
		assert_eq!((report.sales[0].orders, report.sales[0].discount_minor), (1, 200));

		let products: Vec<_> = report
			.products
			.iter()
			.map(|p| {
				(
					p.bundle_id,
					p.cosmetic_group_id,
					p.cosmetic_id,
					p.units,
					p.gross_minor,
					p.refunded_minor,
				)
			})
			.collect();
		assert_eq!(products, [
			(Some(7), None, None, 1, 3000, 1000),
			(None, Some(10), None, 1, 2000, 1500),
		]);
	}
}
