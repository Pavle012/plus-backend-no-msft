use std::collections::{BTreeSet, HashMap};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
};
use chrono::{NaiveDate, Utc};
use entities::{
	prelude::*, tracked_link_daily, tracked_link_hits, tracked_links, transaction,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, DatabaseConnection, EntityTrait, QueryFilter as _, QueryOrder as _,
	QuerySelect as _,
	prelude::DateTimeWithTimeZone,
	sea_query::{Alias, Expr},
};
use serde::{Deserialize, Serialize};

use super::{
	AnalyticsError, AnalyticsPeriod, PrivateAnalyticsAuth, booked_at, end_exclusive,
	purchases, resolve_series_bounds, utc_day,
};
use crate::{
	api::{
		ApiState,
		permissions::{self, Require, perm},
	},
	utils::time::start_of_day,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LinksQuery {
	#[serde(flatten)]
	period: AnalyticsPeriod,
	/// Only this link.
	slug: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LinksResponse {
	start: NaiveDate,
	end: NaiveDate,
	/// By `clicks`, most first.
	links: Vec<LinkPerformance>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LinkPerformance {
	slug: String,
	target_url: String,
	referral_code: Option<String>,
	created_at: DateTimeWithTimeZone,
	/// Distinct visitors ever, the link's own counter.
	unique_visitors: i64,
	clicks: i64,
	new_visitors: i64,
	code_orders: Option<i64>,
	code_revenue_minor: Option<i64>,
	days: Vec<LinkDay>,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct LinkDay {
	day: NaiveDate,
	/// Every non-bot follow.
	clicks: i64,
	/// Visitors following the link for the first time.
	new_visitors: i64,
	/// Orders booked that day with the link's creator code. Null without one.
	code_orders: Option<i64>,
	/// Their `amount_minor`. Null without a creator code or `VIEW_REVENUE`.
	code_revenue_minor: Option<i64>,
}

pub(super) fn links_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsLinks")
		.summary("Get tracked link performance")
		.description(
			"Each tracked link's traffic per UTC day, and its totals over the \
			 period. `start` and `end` default like `/analytics/daily`; `slug` \
			 narrows it to one link.\n\n`clicks` counts every non-bot follow, \
			 repeat visits included, and is only known from 2026-12-02; earlier \
			 days show 0. `new_visitors` counts first-time visitors on the day of \
			 their first visit.\n\nFor a link with a creator code, `code_orders` \
			 counts orders booked that day, like `/analytics/orders`, that used \
			 the code, wherever the buyer found it, so links sharing a code show \
			 the same orders. `code_revenue_minor` needs `VIEW_REVENUE`.\n\n\
			 Requires `VIEW_ANALYTICS`.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn links_endpoint(
	State(state): State<ApiState>,
	Require(_, granted): PrivateAnalyticsAuth,
	Query(query): Query<LinksQuery>,
) -> Result<Json<LinksResponse>, AnalyticsError> {
	let (start, end) =
		resolve_series_bounds(query.period.validate()?, Utc::now().date_naive())?;
	let slug = query.slug.map(|slug| slug.to_ascii_lowercase());
	let show_revenue = permissions::has(granted, perm::VIEW_REVENUE);

	Ok(Json(LinksResponse {
		start,
		end,
		links: link_performance(&state.database, start, end, slug, show_revenue).await?,
	}))
}

async fn link_performance(
	db: &DatabaseConnection,
	start: NaiveDate,
	end: NaiveDate,
	slug: Option<String>,
	show_revenue: bool,
) -> Result<Vec<LinkPerformance>, AnalyticsError> {
	let from = start_of_day(start);
	let until = end_exclusive(end);

	let mut links = TrackedLinks::find().order_by_asc(tracked_links::Column::Slug);
	let mut clicks = TrackedLinkDaily::find()
		.filter(tracked_link_daily::Column::Day.gte(start))
		.filter(tracked_link_daily::Column::Day.lte(end));
	let mut hits = TrackedLinkHits::find()
		.filter(tracked_link_hits::Column::CreatedAt.gte(from))
		.filter(tracked_link_hits::Column::CreatedAt.lt(until));
	if let Some(slug) = &slug {
		links = links.filter(tracked_links::Column::Slug.eq(slug));
		clicks = clicks.filter(tracked_link_daily::Column::Slug.eq(slug));
		hits = hits.filter(tracked_link_hits::Column::Slug.eq(slug));
	}
	let links = links.all(db).await?;
	if slug.is_some() && links.is_empty() {
		return Err(AnalyticsError::NotFound);
	}

	let mut series: HashMap<(String, NaiveDate), LinkDay> = HashMap::new();
	for row in clicks.all(db).await? {
		series.entry((row.slug, row.day)).or_default().clicks = row.clicks;
	}
	for (slug, day, visitors) in hits
		.select_only()
		.column(tracked_link_hits::Column::Slug)
		.column_as(utc_day(Expr::col(tracked_link_hits::Column::CreatedAt).into()), "day")
		.column_as(Expr::col(tracked_link_hits::Column::Slug).count(), "visitors")
		.group_by(tracked_link_hits::Column::Slug)
		.group_by(Expr::col(Alias::new("day")))
		.into_tuple::<(String, NaiveDate, i64)>()
		.all(db)
		.await?
	{
		series.entry((slug, day)).or_default().new_visitors = visitors;
	}

	let codes: BTreeSet<&str> = links
		.iter()
		.filter_map(|link| link.referral_code.as_deref())
		.collect();
	let mut orders: HashMap<(String, NaiveDate), (i64, i64)> = HashMap::new();
	if !codes.is_empty() {
		orders = purchases()
			.filter(transaction::Column::ReferralCode.is_in(codes))
			.filter(Expr::expr(booked_at()).gte(from))
			.filter(Expr::expr(booked_at()).lt(until))
			.select_only()
			.column(transaction::Column::ReferralCode)
			.column_as(utc_day(booked_at()), "day")
			.column_as(Expr::col(transaction::Column::Id).count(), "orders")
			.column_as(
				Expr::col(transaction::Column::AmountMinor)
					.sum()
					.cast_as(Alias::new("bigint")),
				"revenue",
			)
			.group_by(transaction::Column::ReferralCode)
			.group_by(Expr::col(Alias::new("day")))
			.into_tuple::<(String, NaiveDate, i64, Option<i64>)>()
			.all(db)
			.await?
			.into_iter()
			.map(|(code, day, count, revenue)| {
				((code, day), (count, revenue.unwrap_or_default()))
			})
			.collect();
	}

	let mut performance: Vec<LinkPerformance> = links
		.into_iter()
		.map(|link| {
			let days: Vec<LinkDay> = start
				.iter_days()
				.take_while(|day| *day <= end)
				.map(|day| {
					let mut point =
						series.remove(&(link.slug.clone(), day)).unwrap_or_default();
					point.day = day;
					if let Some(code) = &link.referral_code {
						let (count, revenue) =
							orders.get(&(code.clone(), day)).copied().unwrap_or_default();
						point.code_orders = Some(count);
						point.code_revenue_minor = show_revenue.then_some(revenue);
					}
					point
				})
				.collect();
			let has_code = link.referral_code.is_some();

			LinkPerformance {
				clicks: days.iter().map(|day| day.clicks).sum(),
				new_visitors: days.iter().map(|day| day.new_visitors).sum(),
				code_orders: has_code
					.then(|| days.iter().filter_map(|day| day.code_orders).sum()),
				code_revenue_minor: (has_code && show_revenue)
					.then(|| days.iter().filter_map(|day| day.code_revenue_minor).sum()),
				slug: link.slug,
				target_url: link.target_url,
				referral_code: link.referral_code,
				created_at: link.created_at,
				unique_visitors: link.clicks,
				days,
			}
		})
		.collect();
	performance.sort_by(|a, b| {
		b.clicks
			.cmp(&a.clicks)
			.then(b.new_visitors.cmp(&a.new_visitors))
	});

	Ok(performance)
}
