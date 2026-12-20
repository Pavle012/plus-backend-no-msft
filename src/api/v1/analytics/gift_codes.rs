use std::{
	collections::{BTreeMap, HashMap},
	sync::LazyLock,
	time::Duration,
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
};
use chrono::{Days, NaiveDate, TimeDelta, Utc};
use entities::{gift_code_group, prelude::*};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
	ActiveEnum, DatabaseConnection, DbBackend, DbErr, EntityTrait, FromQueryResult, Statement,
	Value, prelude::DateTimeWithTimeZone,
};
use serde::Serialize;
use uuid::Uuid;

use super::{
	AnalyticsError, AnalyticsPeriod, MAX_SERIES_DAYS, PrivateAnalyticsAuth, end_exclusive,
	resolve_series_bounds,
};
use crate::{
	api::{
		ApiState,
		permissions::{self, Require, perm},
	},
	database::{PURCHASE_PROVIDERS, SALE_STATUSES},
	utils::time::start_of_day,
};

const PURCHASE_WINDOW_DAYS: i32 = 30;
const SHORT_WINDOW_DAYS: i32 = 7;
const SHARED_ADDRESS_ACCOUNTS: i64 = 3;
const SHARED_ADDRESS_PLAYERS: i64 = 10;
const GUESSER_ATTEMPTS: i64 = 20;
const LEAKED_CODE_PLAYERS: i64 = 3;
const FAST_REDEMPTION_SECONDS: i64 = 300;
const LIST_LIMIT: i64 = 50;
const MASK_MIN_LENGTH: usize = 6;
const CLIENT_LIMIT: i64 = 20;
const COUNTRY_LIMIT: i64 = 30;
const BLOCKED_OUTCOMES: &str = "'used_up', 'already_redeemed', 'group_limit'";

const CACHED_FOR: Duration = Duration::from_secs(5 * 60);

type RecipientKey = (Option<String>, Option<String>);

/// What a response shows depends on the caller, so what they may see has to be
/// part of the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ReportKey {
	start: NaiveDate,
	end: NaiveDate,
	show_revenue: bool,
	show_codes: bool,
}

static REPORTS: LazyLock<Cache<ReportKey, GiftCodesResponse>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(64)
		.time_to_live(CACHED_FOR)
		.build()
});
/// By group and whether revenue is shown.
static GROUPS: LazyLock<Cache<(i32, bool), GroupDetail>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(256)
		.time_to_live(CACHED_FOR)
		.build()
});

#[derive(Debug, Default, Clone, Copy, Serialize, JsonSchema)]
pub(super) struct Outcomes {
	redeemed: i64,
	unknown_code: i64,
	disabled: i64,
	ended: i64,
	not_started: i64,
	already_redeemed: i64,
	group_limit: i64,
	used_up: i64,
	rate_limited: i64,
	error: i64,
}

impl Outcomes {
	fn add(&mut self, outcome: &str, count: i64) {
		let slot = match outcome {
			"redeemed" => &mut self.redeemed,
			"unknown_code" => &mut self.unknown_code,
			"disabled" => &mut self.disabled,
			"ended" => &mut self.ended,
			"not_started" => &mut self.not_started,
			"already_redeemed" => &mut self.already_redeemed,
			"group_limit" => &mut self.group_limit,
			"used_up" => &mut self.used_up,
			"rate_limited" => &mut self.rate_limited,
			"error" => &mut self.error,
			_ => return,
		};
		*slot += count;
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct DayOutcomes {
	day: NaiveDate,
	#[serde(flatten)]
	outcomes: Outcomes,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Money {
	currency: String,
	amount_minor: i64,
}

#[derive(Debug, Default, Clone, Serialize, JsonSchema)]
pub(super) struct Totals {
	attempts: i64,
	redemptions: i64,
	redeemers: i64,
	new_redeemers: i64,
	failed_attempts: i64,
	cost_usd: f64,
	cosmetics_granted: i64,
	coupons_issued: i64,
	external_rewards_issued: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct RecipientStats {
	recipient_kind: Option<String>,
	recipient: Option<String>,
	groups: i64,
	codes: i64,
	redeemed_codes: i64,
	redemptions: i64,
	redeemers: i64,
	purchasers_30d: i64,
	revenue_30d: Option<Vec<Money>>,
	cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct GroupStats {
	id: i32,
	name: String,
	prefix: Option<String>,
	recipient_kind: String,
	recipient: Option<String>,
	codes: i64,
	exported_codes: i64,
	redeemed_codes: i64,
	redemptions: i64,
	redemption_rate: Option<f64>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Player {
	uuid: Uuid,
	username: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct SharedAddress {
	address: String,
	accounts: i64,
	redemptions: i64,
	groups: i64,
	first_at: DateTimeWithTimeZone,
	last_at: DateTimeWithTimeZone,
	players: Vec<Player>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Guesser {
	player: Player,
	unknown_attempts: i64,
	rate_limited: i64,
	last_at: DateTimeWithTimeZone,
}

#[derive(Debug, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct LeakedCode {
	code_id: i32,
	code: String,
	group_id: Option<i32>,
	group_name: Option<String>,
	#[serde(skip)]
	#[schemars(skip)]
	group_prefix: Option<String>,
	blocked_attempts: i64,
	distinct_players: i64,
	last_at: DateTimeWithTimeZone,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct FastRedemption {
	code_id: i32,
	code: String,
	group_id: Option<i32>,
	group_name: Option<String>,
	player: Player,
	exported_at: DateTimeWithTimeZone,
	redeemed_at: DateTimeWithTimeZone,
	seconds: f64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Suspicious {
	shared_addresses: Vec<SharedAddress>,
	guessers: Vec<Guesser>,
	leaked_codes: Vec<LeakedCode>,
	fast_redemptions: Vec<FastRedemption>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct GiftCodesResponse {
	start: NaiveDate,
	end: NaiveDate,
	totals: Totals,
	outcomes: Outcomes,
	attempts_per_day: Vec<DayOutcomes>,
	by_recipient: Vec<RecipientStats>,
	groups: Vec<GroupStats>,
	suspicious: Suspicious,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct GroupInfo {
	id: i32,
	name: String,
	prefix: Option<String>,
	recipient_kind: String,
	recipient: Option<String>,
	notes: Option<String>,
	created_at: DateTimeWithTimeZone,
	starts_at: Option<DateTimeWithTimeZone>,
	ends_at: Option<DateTimeWithTimeZone>,
	max_redemptions: Option<i32>,
	one_per_player: bool,
}

#[derive(Debug, Default, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct Funnel {
	codes: i64,
	exported_codes: i64,
	redeemed_codes: i64,
	redemptions: i64,
	redemption_rate: Option<f64>,
	exported_redemption_rate: Option<f64>,
}

#[derive(Debug, Default, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct Timing {
	first_redemption_at: Option<DateTimeWithTimeZone>,
	last_redemption_at: Option<DateTimeWithTimeZone>,
	hours_to_first_redemption: Option<f64>,
	median_hours_export_to_redeem: Option<f64>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct DayRedemptions {
	day: NaiveDate,
	redemptions: i64,
	redeemers: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum AgeBucket {
	SameDay,
	UnderWeek,
	UnderMonth,
	UnderYear,
	Older,
}

impl AgeBucket {
	const ALL: [Self; 5] = [
		Self::SameDay,
		Self::UnderWeek,
		Self::UnderMonth,
		Self::UnderYear,
		Self::Older,
	];

	fn key(self) -> &'static str {
		match self {
			Self::SameDay => "same_day",
			Self::UnderWeek => "under_week",
			Self::UnderMonth => "under_month",
			Self::UnderYear => "under_year",
			Self::Older => "older",
		}
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct AccountAge {
	bucket: AgeBucket,
	players: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ClientPlayers {
	client_version: Option<String>,
	in_game: Option<bool>,
	players: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct CountryPlayers {
	country: Option<String>,
	players: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct AfterRedeeming {
	redeemers: i64,
	purchasers_7d: i64,
	purchasers_30d: i64,
	revenue_7d: Option<Vec<Money>>,
	revenue_30d: Option<Vec<Money>>,
	eligible_7d: i64,
	retained_7d: i64,
	retention_7d_rate: Option<f64>,
	eligible_30d: i64,
	retained_30d: i64,
	retention_30d_rate: Option<f64>,
}

#[derive(Debug, Default, Clone, Serialize, JsonSchema)]
pub(super) struct GroupCost {
	cosmetics_usd: f64,
	cosmetics_granted: i64,
	coupons_issued: i64,
	external_rewards_issued: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct GroupExport {
	exported_at: DateTimeWithTimeZone,
	by: Option<Player>,
	rows: i64,
	completed: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct GroupDetail {
	group: GroupInfo,
	funnel: Funnel,
	timing: Timing,
	redemptions_per_day: Vec<DayRedemptions>,
	outcomes: Outcomes,
	account_age: Vec<AccountAge>,
	clients: Vec<ClientPlayers>,
	countries: Vec<CountryPlayers>,
	after: AfterRedeeming,
	cost: GroupCost,
	exports: Vec<GroupExport>,
}

#[derive(Debug, FromQueryResult)]
struct OutcomeRow {
	day: NaiveDate,
	outcome: String,
	attempts: i64,
}

#[derive(Debug, Default, FromQueryResult)]
struct RedemptionTotals {
	redemptions: i64,
	redeemers: i64,
	new_redeemers: i64,
}

#[derive(Debug, FromQueryResult)]
struct RecipientRedemptions {
	recipient_kind: Option<String>,
	recipient: Option<String>,
	redemptions: i64,
	redeemers: i64,
}

#[derive(Debug, FromQueryResult)]
struct RecipientCodes {
	recipient_kind: Option<String>,
	recipient: Option<String>,
	groups: i64,
	codes: i64,
	redeemed_codes: i64,
}

#[derive(Debug, FromQueryResult)]
struct CostRow {
	recipient_kind: Option<String>,
	recipient: Option<String>,
	cosmetics_usd: f64,
	cosmetics_granted: i64,
	coupons_issued: i64,
	external_rewards_issued: i64,
}

#[derive(Debug, FromQueryResult)]
struct PurchaseRow {
	recipient_kind: Option<String>,
	recipient: Option<String>,
	currency: Option<String>,
	purchasers: i64,
	amount_minor: i64,
}

#[derive(Debug, FromQueryResult)]
struct SharedRow {
	ip_hash: String,
	accounts: i64,
	redemptions: i64,
	groups: i64,
	first_at: DateTimeWithTimeZone,
	last_at: DateTimeWithTimeZone,
	uuid: Uuid,
	username: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct GuesserRow {
	uuid: Uuid,
	username: Option<String>,
	unknown_attempts: i64,
	rate_limited: i64,
	last_at: DateTimeWithTimeZone,
}

#[derive(Debug, FromQueryResult)]
struct FastRow {
	code_id: i32,
	code: String,
	group_id: Option<i32>,
	group_name: Option<String>,
	group_prefix: Option<String>,
	uuid: Uuid,
	username: Option<String>,
	exported_at: DateTimeWithTimeZone,
	redeemed_at: DateTimeWithTimeZone,
	seconds: f64,
}

#[derive(Debug, FromQueryResult)]
struct CountRow {
	key: String,
	players: i64,
}

#[derive(Debug, FromQueryResult)]
struct DayRow {
	day: NaiveDate,
	redemptions: i64,
	redeemers: i64,
}

#[derive(Debug, FromQueryResult)]
struct OutcomeCount {
	outcome: String,
	attempts: i64,
}

#[derive(Debug, Default, FromQueryResult)]
struct RetentionRow {
	redeemers: i64,
	eligible_7d: i64,
	retained_7d: i64,
	retention_7d_rate: Option<f64>,
	eligible_30d: i64,
	retained_30d: i64,
	retention_30d_rate: Option<f64>,
}

#[derive(Debug, FromQueryResult)]
struct ExportRow {
	exported_at: DateTimeWithTimeZone,
	uuid: Option<Uuid>,
	username: Option<String>,
	rows: i64,
	completed: bool,
}

struct Scope {
	filter: &'static str,
	values: Vec<Value>,
}

pub(super) fn gift_codes_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsGiftCodes")
		.summary("Get gift code analytics")
		.description(
			"Gift code redemptions, attempts and signs of abuse for the UTC days from \
			 `start` to `end`, which default like `/analytics/daily`.\n\n\
			 Every redeem call is one attempt, including the ones that work. \
			 `failed_attempts` are the attempts that did not redeem. `redeemers` are \
			 distinct players with a redemption, and `new_redeemers` are the ones whose \
			 first login was less than 24 hours before a redemption, or after it. \
			 `cost_usd` adds up the base price of each cosmetic granted, once per \
			 redemption. Coupons and external rewards are counted, not priced.\n\n\
			 `by_recipient` groups codes by who they were made for. Codes outside a \
			 group have a null `recipient_kind`. Its `groups`, `codes` and \
			 `redeemed_codes` are all-time; everything else counts redemptions in the \
			 period. A purchaser paid for an order in the 30 days after their first \
			 redemption for that recipient in the period. `revenue_30d` is what those \
			 orders took per currency, minus refunds, without charged-back orders. \
			 `groups` lists the 50 groups with the most redemptions in the period. \
			 Its `redemption_rate` is the share of a group's codes redeemed at least \
			 once.\n\n\
			 `suspicious` lists at most 50 of each. `shared_addresses` are addresses \
			 that 3 or more accounts redeemed from, shown as the first 12 characters of \
			 a salted hash, with up to 10 of those accounts. `guessers` tried 20 or \
			 more codes that do not exist. `leaked_codes` were turned away from 3 or \
			 more players because they were used up, already redeemed, or over the \
			 group limit. `fast_redemptions` were redeemed within 5 minutes of the \
			 code's first export. Their codes are masked, all but the prefix and \
			 last 2 characters, without `MANAGE_EVENTS`.\n\nRevenue is null \
			 without `VIEW_REVENUE`. Results are cached for five minutes. \
			 Requires `VIEW_ANALYTICS`.",
		)
		.tag("analytics")
}

pub(super) fn gift_code_group_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsGiftCodeGroup")
		.summary("Get one gift code group's analytics")
		.description(
			"How one group of gift codes did since it was made.\n\n\
			 `funnel`: `redemption_rate` is the share of codes redeemed at least once, \
			 and `exported_redemption_rate` the same share among exported codes. Both \
			 are null without codes. `timing`: `hours_to_first_redemption` counts from \
			 when the group was made, and `median_hours_export_to_redeem` is the median \
			 time from a code's first export to its first redemption, over codes \
			 exported before they were redeemed.\n\n\
			 `redemptions_per_day` covers every UTC day from the group's creation to \
			 today, or to its end if that is earlier, at most the last 1000 days. \
			 `outcomes` counts every redeem attempt on the group's codes. \
			 `account_age`, `clients` and `countries` count players, and account age is \
			 the time from their first login to their first redemption in the group.\n\n\
			 `after` follows each player from their first redemption in the group. A \
			 purchaser paid for an order in the 7 or 30 days after it, and revenue is \
			 what those orders took per currency, minus refunds, without charged-back \
			 orders. A player is retained for 7 days when they played on one of the 7 \
			 UTC days after the day they redeemed, and for 30 days when they played on \
			 day 8 to 30. Only players whose window has fully passed are eligible, and \
			 rates are null without any.\n\n\
			 `cost` adds up the base price of each cosmetic granted, once per \
			 redemption. `exports` lists the latest 50.\n\nRevenue is null without \
			 `VIEW_REVENUE`. Results are cached for five minutes. \
			 Requires `VIEW_ANALYTICS`.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state, granted))]
pub(super) async fn gift_codes_endpoint(
	State(state): State<ApiState>,
	Require(_, granted): PrivateAnalyticsAuth,
	Query(period): Query<AnalyticsPeriod>,
) -> Result<Json<GiftCodesResponse>, AnalyticsError> {
	let (start, end) = resolve_series_bounds(period.validate()?, Utc::now().date_naive())?;
	let key = ReportKey {
		start,
		end,
		show_revenue: permissions::has(granted, perm::VIEW_REVENUE),
		show_codes: permissions::has(granted, perm::MANAGE_EVENTS),
	};

	Ok(Json(
		REPORTS
			.try_get_with(key, load_report(&state.database, key))
			.await?,
	))
}

async fn load_report(
	db: &DatabaseConnection,
	key: ReportKey,
) -> Result<GiftCodesResponse, DbErr> {
	let ReportKey {
		start,
		end,
		show_revenue,
		show_codes,
	} = key;
	let bounds = || -> Vec<Value> { vec![start_of_day(start).into(), end_exclusive(end).into()] };
	let scope = Scope {
		filter: "r.redeemed_at >= $1 AND r.redeemed_at < $2",
		values: bounds(),
	};

	let mut outcomes = Outcomes::default();
	let mut attempts = 0;
	let mut per_day: BTreeMap<NaiveDate, Outcomes> = start
		.iter_days()
		.take_while(|day| *day <= end)
		.map(|day| (day, Outcomes::default()))
		.collect();
	for row in OutcomeRow::find_by_statement(statement(
		"SELECT (attempted_at AT TIME ZONE 'UTC')::date AS day, outcome, count(*) AS attempts \
		 FROM gift_code_attempt WHERE attempted_at >= $1 AND attempted_at < $2 \
		 GROUP BY 1, 2",
		bounds(),
	))
	.all(db)
	.await?
	{
		attempts += row.attempts;
		outcomes.add(&row.outcome, row.attempts);
		if let Some(day) = per_day.get_mut(&row.day) {
			day.add(&row.outcome, row.attempts);
		}
	}

	let redemptions = RedemptionTotals::find_by_statement(statement(
		format!(
			"SELECT count(*) AS redemptions, count(DISTINCT r.user_id) AS redeemers, \
			 count(DISTINCT r.user_id) FILTER ( \
			     WHERE u.first_login_at >= r.redeemed_at - interval '24 hours' \
			 ) AS new_redeemers \
			 FROM gift_code_redemption r JOIN \"user\" u ON u.id = r.user_id \
			 WHERE {}",
			scope.filter
		),
		scope.values.clone(),
	))
	.one(db)
	.await?
	.unwrap_or_default();

	let costs = costs(db, &scope).await?;
	let mut totals = Totals {
		attempts,
		redemptions: redemptions.redemptions,
		redeemers: redemptions.redeemers,
		new_redeemers: redemptions.new_redeemers,
		failed_attempts: attempts - outcomes.redeemed,
		..Totals::default()
	};
	for cost in &costs {
		totals.cost_usd += cost.cosmetics_usd;
		totals.cosmetics_granted += cost.cosmetics_granted;
		totals.coupons_issued += cost.coupons_issued;
		totals.external_rewards_issued += cost.external_rewards_issued;
	}

	let by_recipient = by_recipient(db, &scope, costs, show_revenue).await?;
	let groups = top_groups(db, &scope).await?;
	let suspicious = suspicious(db, &scope, bounds(), show_codes).await?;

	Ok(GiftCodesResponse {
		start,
		end,
		totals,
		outcomes,
		attempts_per_day: per_day
			.into_iter()
			.map(|(day, outcomes)| DayOutcomes { day, outcomes })
			.collect(),
		by_recipient,
		groups,
		suspicious,
	})
}

#[tracing::instrument(level = "debug", skip(state, granted))]
pub(super) async fn gift_code_group_endpoint(
	State(state): State<ApiState>,
	Require(_, granted): PrivateAnalyticsAuth,
	Path(id): Path<i32>,
) -> Result<Json<GroupDetail>, AnalyticsError> {
	let db = &state.database;
	let group = GiftCodeGroup::find_by_id(id)
		.one(db)
		.await?
		.ok_or(AnalyticsError::NotFound)?;
	let show_revenue = permissions::has(granted, perm::VIEW_REVENUE);

	Ok(Json(
		GROUPS
			.try_get_with((id, show_revenue), load_group(db, group, show_revenue))
			.await?,
	))
}

async fn load_group(
	db: &DatabaseConnection,
	group: gift_code_group::Model,
	show_revenue: bool,
) -> Result<GroupDetail, DbErr> {
	let id = group.id;
	let today = Utc::now().date_naive();
	let scope = Scope {
		filter: "r.group_id = $1",
		values: vec![id.into()],
	};

	let funnel = Funnel::find_by_statement(statement(
		"SELECT codes, exported_codes, redeemed_codes, redemptions, \
		 CASE WHEN codes > 0 THEN redeemed_codes::float8 / codes END AS redemption_rate, \
		 CASE WHEN exported_codes > 0 THEN exported_redeemed::float8 / exported_codes END \
		     AS exported_redemption_rate \
		 FROM ( \
		     SELECT count(*) AS codes, \
		            count(*) FILTER (WHERE first_exported_at IS NOT NULL) AS exported_codes, \
		            count(*) FILTER (WHERE redemptions > 0) AS redeemed_codes, \
		            count(*) FILTER ( \
		                WHERE redemptions > 0 AND first_exported_at IS NOT NULL \
		            ) AS exported_redeemed, \
		            coalesce(sum(redemptions), 0)::bigint AS redemptions \
		     FROM gift_code WHERE group_id = $1 \
		 ) c",
		[id.into()],
	))
	.one(db)
	.await?
	.unwrap_or_default();

	let timing = Timing::find_by_statement(statement(
		"SELECT min(r.redeemed_at) AS first_redemption_at, \
		 max(r.redeemed_at) AS last_redemption_at, \
		 (extract(epoch FROM min(r.redeemed_at) - $2) / 3600)::float8 \
		     AS hours_to_first_redemption, \
		 ( \
		     SELECT (percentile_cont(0.5) WITHIN GROUP ( \
		         ORDER BY extract(epoch FROM f.first_at - c.first_exported_at)::float8 \
		     ) / 3600)::float8 \
		     FROM ( \
		         SELECT gift_code_id, min(redeemed_at) AS first_at \
		         FROM gift_code_redemption WHERE group_id = $1 GROUP BY gift_code_id \
		     ) f \
		     JOIN gift_code c ON c.id = f.gift_code_id \
		     WHERE c.first_exported_at IS NOT NULL AND c.first_exported_at <= f.first_at \
		 ) AS median_hours_export_to_redeem \
		 FROM gift_code_redemption r WHERE r.group_id = $1",
		[id.into(), group.created_at.into()],
	))
	.one(db)
	.await?
	.unwrap_or_default();

	let redemptions_per_day = redemptions_per_day(db, &group, today).await?;

	let mut outcomes = Outcomes::default();
	for row in OutcomeCount::find_by_statement(statement(
		"SELECT outcome, count(*) AS attempts FROM gift_code_attempt \
		 WHERE group_id = $1 GROUP BY outcome",
		[id.into()],
	))
	.all(db)
	.await?
	{
		outcomes.add(&row.outcome, row.attempts);
	}

	let ages: HashMap<String, i64> = CountRow::find_by_statement(statement(
		"SELECT CASE \
		     WHEN u.first_login_at IS NULL THEN 'older' \
		     WHEN a.at - u.first_login_at < interval '1 day' THEN 'same_day' \
		     WHEN a.at - u.first_login_at < interval '7 days' THEN 'under_week' \
		     WHEN a.at - u.first_login_at < interval '30 days' THEN 'under_month' \
		     WHEN a.at - u.first_login_at < interval '365 days' THEN 'under_year' \
		     ELSE 'older' \
		 END AS key, count(*) AS players \
		 FROM ( \
		     SELECT user_id, min(redeemed_at) AS at FROM gift_code_redemption \
		     WHERE group_id = $1 GROUP BY user_id \
		 ) a JOIN \"user\" u ON u.id = a.user_id \
		 GROUP BY 1",
		[id.into()],
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.key, row.players))
	.collect();
	let account_age = AgeBucket::ALL
		.into_iter()
		.map(|bucket| AccountAge {
			bucket,
			players: ages.get(bucket.key()).copied().unwrap_or_default(),
		})
		.collect();

	let clients = ClientPlayers::find_by_statement(statement(
		format!(
			"SELECT client_version, in_game, count(DISTINCT user_id) AS players \
			 FROM gift_code_redemption WHERE group_id = $1 \
			 GROUP BY client_version, in_game \
			 ORDER BY players DESC, client_version NULLS LAST, in_game NULLS LAST \
			 LIMIT {CLIENT_LIMIT}"
		),
		[id.into()],
	))
	.all(db)
	.await?;
	let countries = CountryPlayers::find_by_statement(statement(
		format!(
			"SELECT country, count(DISTINCT user_id) AS players \
			 FROM gift_code_redemption WHERE group_id = $1 \
			 GROUP BY country ORDER BY players DESC, country NULLS LAST \
			 LIMIT {COUNTRY_LIMIT}"
		),
		[id.into()],
	))
	.all(db)
	.await?;

	let retention = RetentionRow::find_by_statement(statement(
		format!(
			"WITH anchors AS ( \
			     SELECT user_id, (min(redeemed_at) AT TIME ZONE 'UTC')::date AS day \
			     FROM gift_code_redemption WHERE group_id = $1 GROUP BY user_id \
			 ), counted AS ( \
			     SELECT count(*) AS redeemers, \
			            count(*) FILTER (WHERE a.day + {short} < $2) AS eligible_7d, \
			            count(*) FILTER ( \
			                WHERE a.day + {short} < $2 AND EXISTS ( \
			                    SELECT 1 FROM daily_playtime p WHERE p.player_id = a.user_id \
			                    AND p.day BETWEEN a.day + 1 AND a.day + {short} \
			                ) \
			            ) AS retained_7d, \
			            count(*) FILTER (WHERE a.day + {long} < $2) AS eligible_30d, \
			            count(*) FILTER ( \
			                WHERE a.day + {long} < $2 AND EXISTS ( \
			                    SELECT 1 FROM daily_playtime p WHERE p.player_id = a.user_id \
			                    AND p.day BETWEEN a.day + {long_from} AND a.day + {long} \
			                ) \
			            ) AS retained_30d \
			     FROM anchors a \
			 ) \
			 SELECT redeemers, eligible_7d, retained_7d, \
			 CASE WHEN eligible_7d > 0 THEN retained_7d::float8 / eligible_7d END \
			     AS retention_7d_rate, \
			 eligible_30d, retained_30d, \
			 CASE WHEN eligible_30d > 0 THEN retained_30d::float8 / eligible_30d END \
			     AS retention_30d_rate \
			 FROM counted",
			short = SHORT_WINDOW_DAYS,
			long = PURCHASE_WINDOW_DAYS,
			long_from = SHORT_WINDOW_DAYS + 1,
		),
		[id.into(), today.into()],
	))
	.one(db)
	.await?
	.unwrap_or_default();

	let (purchasers_7d, revenue_7d) =
		purchase_totals(purchases_after(db, &scope, SHORT_WINDOW_DAYS).await?);
	let (purchasers_30d, revenue_30d) =
		purchase_totals(purchases_after(db, &scope, PURCHASE_WINDOW_DAYS).await?);
	let after = AfterRedeeming {
		redeemers: retention.redeemers,
		purchasers_7d,
		purchasers_30d,
		revenue_7d: show_revenue.then_some(revenue_7d),
		revenue_30d: show_revenue.then_some(revenue_30d),
		eligible_7d: retention.eligible_7d,
		retained_7d: retention.retained_7d,
		retention_7d_rate: retention.retention_7d_rate,
		eligible_30d: retention.eligible_30d,
		retained_30d: retention.retained_30d,
		retention_30d_rate: retention.retention_30d_rate,
	};

	let mut cost = GroupCost::default();
	for row in costs(db, &scope).await? {
		cost.cosmetics_usd += row.cosmetics_usd;
		cost.cosmetics_granted += row.cosmetics_granted;
		cost.coupons_issued += row.coupons_issued;
		cost.external_rewards_issued += row.external_rewards_issued;
	}

	let exports = ExportRow::find_by_statement(statement(
		format!(
			"SELECT e.exported_at, u.minecraft_uuid AS uuid, u.username, e.rows, \
			 e.completed_at IS NOT NULL AS completed \
			 FROM gift_code_export e LEFT JOIN \"user\" u ON u.id = e.user_id \
			 WHERE e.group_id = $1 ORDER BY e.exported_at DESC, e.id DESC \
			 LIMIT {LIST_LIMIT}"
		),
		[id.into()],
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| GroupExport {
		exported_at: row.exported_at,
		by: row.uuid.map(|uuid| Player {
			uuid,
			username: row.username,
		}),
		rows: row.rows,
		completed: row.completed,
	})
	.collect();

	Ok(GroupDetail {
		group: GroupInfo {
			id: group.id,
			name: group.name,
			prefix: group.prefix,
			recipient_kind: group.recipient_kind,
			recipient: group.recipient,
			notes: group.notes,
			created_at: group.created_at,
			starts_at: group.starts_at,
			ends_at: group.ends_at,
			max_redemptions: group.max_redemptions,
			one_per_player: group.one_per_player,
		},
		funnel,
		timing,
		redemptions_per_day,
		outcomes,
		account_age,
		clients,
		countries,
		after,
		cost,
		exports,
	})
}

fn statement(sql: impl Into<String>, values: impl IntoIterator<Item = Value>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn sql_list<T: ActiveEnum<Value = String>>(values: &[T]) -> String {
	values
		.iter()
		.map(|value| format!("'{}'", value.to_value()))
		.collect::<Vec<_>>()
		.join(", ")
}

async fn costs(db: &DatabaseConnection, scope: &Scope) -> Result<Vec<CostRow>, DbErr> {
	CostRow::find_by_statement(statement(
		format!(
			"WITH scoped AS ( \
			     SELECT r.gift_code_id, r.user_id, r.granted, g.recipient_kind, g.recipient \
			     FROM gift_code_redemption r \
			     LEFT JOIN gift_code_group g ON g.id = r.group_id \
			     WHERE {filter} \
			 ), entries AS ( \
			     SELECT s.gift_code_id, s.user_id, s.recipient_kind, s.recipient, \
			            e.value AS entry \
			     FROM scoped s \
			     CROSS JOIN LATERAL jsonb_array_elements( \
			         CASE WHEN jsonb_typeof(s.granted) = 'array' THEN s.granted \
			         ELSE '[]'::jsonb END \
			     ) e \
			 ), cosmetics AS ( \
			     SELECT DISTINCT n.gift_code_id, n.user_id, n.recipient_kind, n.recipient, \
			            c.value::int AS cosmetic_id \
			     FROM entries n \
			     CROSS JOIN LATERAL jsonb_array_elements_text( \
			         CASE WHEN jsonb_typeof(n.entry -> 'cosmetic_ids') = 'array' \
			         THEN n.entry -> 'cosmetic_ids' ELSE '[]'::jsonb END \
			         || CASE WHEN jsonb_typeof(n.entry -> 'emote_ids') = 'array' \
			         THEN n.entry -> 'emote_ids' ELSE '[]'::jsonb END \
			     ) c \
			     WHERE n.entry ->> 'type' = 'cosmetic' \
			 ) \
			 SELECT recipient_kind, recipient, \
			        coalesce(sum(usd), 0)::float8 AS cosmetics_usd, \
			        coalesce(sum(cosmetics), 0)::bigint AS cosmetics_granted, \
			        coalesce(sum(coupons), 0)::bigint AS coupons_issued, \
			        coalesce(sum(externals), 0)::bigint AS external_rewards_issued \
			 FROM ( \
			     SELECT x.recipient_kind, x.recipient, \
			            coalesce(co.base_price, 0)::float8 AS usd, 1 AS cosmetics, \
			            0 AS coupons, 0 AS externals \
			     FROM cosmetics x LEFT JOIN cosmetic co ON co.id = x.cosmetic_id \
			     UNION ALL \
			     SELECT recipient_kind, recipient, 0, 0, \
			            (entry ->> 'type' = 'coupon')::int, \
			            (entry ->> 'type' = 'external')::int \
			     FROM entries WHERE entry ->> 'type' IN ('coupon', 'external') \
			 ) t \
			 GROUP BY recipient_kind, recipient",
			filter = scope.filter,
		),
		scope.values.clone(),
	))
	.all(db)
	.await
}

async fn purchases_after(
	db: &DatabaseConnection,
	scope: &Scope,
	days: i32,
) -> Result<Vec<PurchaseRow>, DbErr> {
	let mut values = scope.values.clone();
	values.push(days.into());
	PurchaseRow::find_by_statement(statement(
		format!(
			"WITH anchors AS ( \
			     SELECT g.recipient_kind, g.recipient, r.user_id, min(r.redeemed_at) AS at \
			     FROM gift_code_redemption r \
			     LEFT JOIN gift_code_group g ON g.id = r.group_id \
			     WHERE {filter} \
			     GROUP BY g.recipient_kind, g.recipient, r.user_id \
			 ), bought AS ( \
			     SELECT a.recipient_kind, a.recipient, a.user_id, t.currency, \
			            t.amount_minor, t.refunded_minor, t.charged_back_at \
			     FROM anchors a \
			     JOIN \"transaction\" t ON ( \
			         t.buyer = a.user_id OR (t.buyer IS NULL AND t.player_id = a.user_id) \
			     ) \
			     WHERE t.provider IN ({providers}) AND t.status IN ({statuses}) \
			       AND coalesce(t.completed_at, t.created_at) > a.at \
			       AND coalesce(t.completed_at, t.created_at) \
			           <= a.at + make_interval(days => ${days}) \
			 ) \
			 SELECT recipient_kind, recipient, NULL::text AS currency, \
			        count(DISTINCT user_id) AS purchasers, 0::bigint AS amount_minor \
			 FROM bought GROUP BY recipient_kind, recipient \
			 UNION ALL \
			 SELECT recipient_kind, recipient, currency, 0::bigint, \
			        sum(amount_minor - refunded_minor)::bigint \
			 FROM bought \
			 WHERE charged_back_at IS NULL AND amount_minor IS NOT NULL \
			   AND currency IS NOT NULL \
			 GROUP BY recipient_kind, recipient, currency \
			 ORDER BY currency NULLS FIRST",
			filter = scope.filter,
			providers = sql_list(&PURCHASE_PROVIDERS),
			statuses = sql_list(&SALE_STATUSES),
			days = values.len(),
		),
		values,
	))
	.all(db)
	.await
}

fn purchase_totals(rows: Vec<PurchaseRow>) -> (i64, Vec<Money>) {
	let mut purchasers = 0;
	let mut revenue = Vec::new();
	for row in rows {
		match row.currency {
			Some(currency) => revenue.push(Money {
				currency,
				amount_minor: row.amount_minor,
			}),
			None => purchasers += row.purchasers,
		}
	}
	(purchasers, revenue)
}

fn recipient_stats(
	stats: &mut HashMap<RecipientKey, RecipientStats>,
	key: RecipientKey,
	show_revenue: bool,
) -> &mut RecipientStats {
	stats.entry(key.clone()).or_insert_with(|| RecipientStats {
		recipient_kind: key.0,
		recipient: key.1,
		groups: 0,
		codes: 0,
		redeemed_codes: 0,
		redemptions: 0,
		redeemers: 0,
		purchasers_30d: 0,
		revenue_30d: show_revenue.then(Vec::new),
		cost_usd: 0.0,
	})
}

async fn by_recipient(
	db: &DatabaseConnection,
	scope: &Scope,
	costs: Vec<CostRow>,
	show_revenue: bool,
) -> Result<Vec<RecipientStats>, DbErr> {
	let mut stats: HashMap<RecipientKey, RecipientStats> = HashMap::new();
	for row in RecipientCodes::find_by_statement(statement(
		"SELECT g.recipient_kind, g.recipient, count(DISTINCT g.id) AS groups, \
		 count(c.id) AS codes, count(c.id) FILTER (WHERE c.redemptions > 0) AS redeemed_codes \
		 FROM gift_code_group g LEFT JOIN gift_code c ON c.group_id = g.id \
		 GROUP BY g.recipient_kind, g.recipient \
		 UNION ALL \
		 SELECT NULL::text, NULL::text, 0::bigint, count(*), \
		 count(*) FILTER (WHERE redemptions > 0) \
		 FROM gift_code WHERE group_id IS NULL HAVING count(*) > 0",
		[],
	))
	.all(db)
	.await?
	{
		let recipient = recipient_stats(
			&mut stats,
			(row.recipient_kind, row.recipient),
			show_revenue,
		);
		recipient.groups = row.groups;
		recipient.codes = row.codes;
		recipient.redeemed_codes = row.redeemed_codes;
	}

	for row in RecipientRedemptions::find_by_statement(statement(
		format!(
			"SELECT g.recipient_kind, g.recipient, count(*) AS redemptions, \
			 count(DISTINCT r.user_id) AS redeemers \
			 FROM gift_code_redemption r LEFT JOIN gift_code_group g ON g.id = r.group_id \
			 WHERE {} GROUP BY g.recipient_kind, g.recipient",
			scope.filter
		),
		scope.values.clone(),
	))
	.all(db)
	.await?
	{
		let recipient = recipient_stats(
			&mut stats,
			(row.recipient_kind, row.recipient),
			show_revenue,
		);
		recipient.redemptions = row.redemptions;
		recipient.redeemers = row.redeemers;
	}

	for row in costs {
		recipient_stats(
			&mut stats,
			(row.recipient_kind, row.recipient),
			show_revenue,
		)
		.cost_usd = row.cosmetics_usd;
	}

	for row in purchases_after(db, scope, PURCHASE_WINDOW_DAYS).await? {
		let recipient = recipient_stats(
			&mut stats,
			(row.recipient_kind, row.recipient),
			show_revenue,
		);
		match row.currency {
			Some(currency) => {
				if let Some(revenue) = &mut recipient.revenue_30d {
					revenue.push(Money {
						currency,
						amount_minor: row.amount_minor,
					});
				}
			}
			None => recipient.purchasers_30d += row.purchasers,
		}
	}

	let mut stats: Vec<RecipientStats> = stats.into_values().collect();
	stats.sort_by(|a, b| {
		b.redemptions
			.cmp(&a.redemptions)
			.then(b.codes.cmp(&a.codes))
			.then_with(|| a.recipient_kind.cmp(&b.recipient_kind))
			.then_with(|| a.recipient.cmp(&b.recipient))
	});
	Ok(stats)
}

async fn top_groups(db: &DatabaseConnection, scope: &Scope) -> Result<Vec<GroupStats>, DbErr> {
	GroupStats::find_by_statement(statement(
		format!(
			"WITH recent AS ( \
			     SELECT r.group_id, count(*) AS redemptions FROM gift_code_redemption r \
			     WHERE r.group_id IS NOT NULL AND {filter} GROUP BY r.group_id \
			 ), top AS ( \
			     SELECT g.id, g.name, g.prefix, g.recipient_kind, g.recipient, g.created_at, \
			            coalesce(recent.redemptions, 0) AS redemptions \
			     FROM gift_code_group g LEFT JOIN recent ON recent.group_id = g.id \
			     ORDER BY redemptions DESC, g.created_at DESC, g.id DESC \
			     LIMIT {LIST_LIMIT} \
			 ) \
			 SELECT top.id, top.name, top.prefix, top.recipient_kind, top.recipient, \
			        c.codes, c.exported_codes, c.redeemed_codes, top.redemptions, \
			        CASE WHEN c.codes > 0 THEN c.redeemed_codes::float8 / c.codes END \
			            AS redemption_rate \
			 FROM top CROSS JOIN LATERAL ( \
			     SELECT count(*) AS codes, \
			            count(*) FILTER (WHERE first_exported_at IS NOT NULL) AS exported_codes, \
			            count(*) FILTER (WHERE redemptions > 0) AS redeemed_codes \
			     FROM gift_code WHERE group_id = top.id \
			 ) c \
			 ORDER BY top.redemptions DESC, top.created_at DESC, top.id DESC",
			filter = scope.filter,
		),
		scope.values.clone(),
	))
	.all(db)
	.await
}

async fn suspicious(
	db: &DatabaseConnection,
	scope: &Scope,
	bounds: Vec<Value>,
	show_codes: bool,
) -> Result<Suspicious, DbErr> {
	let mut shared_addresses: Vec<(String, SharedAddress)> = Vec::new();
	for row in SharedRow::find_by_statement(statement(
		format!(
			"WITH scoped AS ( \
			     SELECT r.ip_hash, r.user_id, r.group_id, r.redeemed_at \
			     FROM gift_code_redemption r \
			     WHERE r.ip_hash IS NOT NULL AND {filter} \
			 ), hot AS ( \
			     SELECT ip_hash, count(DISTINCT user_id) AS accounts, count(*) AS redemptions, \
			            count(DISTINCT group_id) AS groups, min(redeemed_at) AS first_at, \
			            max(redeemed_at) AS last_at \
			     FROM scoped GROUP BY ip_hash \
			     HAVING count(DISTINCT user_id) >= {SHARED_ADDRESS_ACCOUNTS} \
			     ORDER BY accounts DESC, redemptions DESC, ip_hash \
			     LIMIT {LIST_LIMIT} \
			 ), players AS ( \
			     SELECT s.ip_hash, s.user_id, row_number() OVER ( \
			         PARTITION BY s.ip_hash ORDER BY min(s.redeemed_at), s.user_id \
			     ) AS n \
			     FROM scoped s JOIN hot h ON h.ip_hash = s.ip_hash \
			     GROUP BY s.ip_hash, s.user_id \
			 ) \
			 SELECT h.ip_hash, h.accounts, h.redemptions, h.groups, h.first_at, h.last_at, \
			        u.minecraft_uuid AS uuid, u.username \
			 FROM hot h \
			 JOIN players p ON p.ip_hash = h.ip_hash AND p.n <= {SHARED_ADDRESS_PLAYERS} \
			 JOIN \"user\" u ON u.id = p.user_id \
			 ORDER BY h.accounts DESC, h.redemptions DESC, h.ip_hash, p.n",
			filter = scope.filter,
		),
		scope.values.clone(),
	))
	.all(db)
	.await?
	{
		let player = Player {
			uuid: row.uuid,
			username: row.username,
		};
		match shared_addresses.last_mut() {
			Some((hash, address)) if *hash == row.ip_hash => address.players.push(player),
			_ => shared_addresses.push((
				row.ip_hash.clone(),
				SharedAddress {
					address: row.ip_hash.chars().take(12).collect(),
					accounts: row.accounts,
					redemptions: row.redemptions,
					groups: row.groups,
					first_at: row.first_at,
					last_at: row.last_at,
					players: vec![player],
				},
			)),
		}
	}

	let guessers = GuesserRow::find_by_statement(statement(
		format!(
			"SELECT u.minecraft_uuid AS uuid, u.username, a.unknown_attempts, \
			 a.rate_limited, a.last_at \
			 FROM ( \
			     SELECT user_id, \
			            count(*) FILTER (WHERE outcome = 'unknown_code') AS unknown_attempts, \
			            count(*) FILTER (WHERE outcome = 'rate_limited') AS rate_limited, \
			            max(attempted_at) AS last_at \
			     FROM gift_code_attempt WHERE attempted_at >= $1 AND attempted_at < $2 \
			     GROUP BY user_id \
			     HAVING count(*) FILTER (WHERE outcome = 'unknown_code') \
			         >= {GUESSER_ATTEMPTS} \
			     ORDER BY unknown_attempts DESC, last_at DESC \
			     LIMIT {LIST_LIMIT} \
			 ) a JOIN \"user\" u ON u.id = a.user_id \
			 ORDER BY a.unknown_attempts DESC, a.last_at DESC"
		),
		bounds.clone(),
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| Guesser {
		player: Player {
			uuid: row.uuid,
			username: row.username,
		},
		unknown_attempts: row.unknown_attempts,
		rate_limited: row.rate_limited,
		last_at: row.last_at,
	})
	.collect();

	let mut leaked_codes = LeakedCode::find_by_statement(statement(
		format!(
			"SELECT c.id AS code_id, c.code, c.group_id, g.name AS group_name, \
			 g.prefix AS group_prefix, l.blocked_attempts, l.distinct_players, l.last_at \
			 FROM ( \
			     SELECT gift_code_id, count(*) AS blocked_attempts, \
			            count(DISTINCT user_id) AS distinct_players, \
			            max(attempted_at) AS last_at \
			     FROM gift_code_attempt \
			     WHERE attempted_at >= $1 AND attempted_at < $2 \
			       AND gift_code_id IS NOT NULL AND outcome IN ({BLOCKED_OUTCOMES}) \
			     GROUP BY gift_code_id \
			     HAVING count(DISTINCT user_id) >= {LEAKED_CODE_PLAYERS} \
			     ORDER BY distinct_players DESC, blocked_attempts DESC, last_at DESC \
			     LIMIT {LIST_LIMIT} \
			 ) l \
			 JOIN gift_code c ON c.id = l.gift_code_id \
			 LEFT JOIN gift_code_group g ON g.id = c.group_id \
			 ORDER BY l.distinct_players DESC, l.blocked_attempts DESC, l.last_at DESC"
		),
		bounds,
	))
	.all(db)
	.await?;
	if !show_codes {
		for row in &mut leaked_codes {
			row.code = masked(&row.code, row.group_prefix.as_deref());
		}
	}

	let fast_redemptions = FastRow::find_by_statement(statement(
		format!(
			"SELECT c.id AS code_id, c.code, c.group_id, g.name AS group_name, \
			 g.prefix AS group_prefix, u.minecraft_uuid AS uuid, u.username, c.first_exported_at AS exported_at, \
			 r.redeemed_at, \
			 extract(epoch FROM r.redeemed_at - c.first_exported_at)::float8 AS seconds \
			 FROM gift_code_redemption r \
			 JOIN gift_code c ON c.id = r.gift_code_id \
			 LEFT JOIN gift_code_group g ON g.id = c.group_id \
			 JOIN \"user\" u ON u.id = r.user_id \
			 WHERE {filter} AND c.first_exported_at IS NOT NULL \
			   AND r.redeemed_at >= c.first_exported_at \
			   AND r.redeemed_at \
			       < c.first_exported_at + make_interval(secs => {FAST_REDEMPTION_SECONDS}) \
			 ORDER BY r.redeemed_at DESC \
			 LIMIT {LIST_LIMIT}",
			filter = scope.filter,
		),
		scope.values.clone(),
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| FastRedemption {
		code_id: row.code_id,
		code: if show_codes {
			row.code
		} else {
			masked(&row.code, row.group_prefix.as_deref())
		},
		group_id: row.group_id,
		group_name: row.group_name,
		player: Player {
			uuid: row.uuid,
			username: row.username,
		},
		exported_at: row.exported_at,
		redeemed_at: row.redeemed_at,
		seconds: row.seconds,
	})
	.collect();

	Ok(Suspicious {
		shared_addresses: shared_addresses
			.into_iter()
			.map(|(_, address)| address)
			.collect(),
		guessers,
		leaked_codes,
		fast_redemptions,
	})
}

fn masked(code: &str, group_prefix: Option<&str>) -> String {
	let (prefix, random) = group_prefix
		.and_then(|prefix| Some((prefix, code.strip_prefix(prefix)?.strip_prefix('-')?)))
		.map_or((None, code), |(prefix, random)| (Some(prefix), random));
	let length = random.chars().count();
	let shown = if length > MASK_MIN_LENGTH { 2 } else { 0 };
	let hidden: String = random
		.chars()
		.enumerate()
		.map(|(index, character)| {
			if index + shown < length {
				'\u{2022}'
			} else {
				character
			}
		})
		.collect();
	match prefix {
		Some(prefix) => format!("{prefix}-{hidden}"),
		None => hidden,
	}
}

async fn redemptions_per_day(
	db: &DatabaseConnection,
	group: &gift_code_group::Model,
	today: NaiveDate,
) -> Result<Vec<DayRedemptions>, DbErr> {
	let mut last = today;
	if let Some(ends_at) = group.ends_at {
		last = last.min((ends_at - TimeDelta::microseconds(1)).naive_utc().date());
	}
	let created = group.created_at.naive_utc().date();
	let first = last
		.checked_sub_days(Days::new((MAX_SERIES_DAYS - 1).unsigned_abs()))
		.map_or(created, |floor| created.max(floor));
	if first > last {
		return Ok(Vec::new());
	}

	let mut days: BTreeMap<NaiveDate, DayRedemptions> = first
		.iter_days()
		.take_while(|day| *day <= last)
		.map(|day| {
			(
				day,
				DayRedemptions {
					day,
					redemptions: 0,
					redeemers: 0,
				},
			)
		})
		.collect();
	for row in DayRow::find_by_statement(statement(
		"SELECT (redeemed_at AT TIME ZONE 'UTC')::date AS day, count(*) AS redemptions, \
		 count(DISTINCT user_id) AS redeemers \
		 FROM gift_code_redemption \
		 WHERE group_id = $1 AND redeemed_at >= $2 AND redeemed_at < $3 \
		 GROUP BY 1",
		[
			group.id.into(),
			start_of_day(first).into(),
			end_exclusive(last).into(),
		],
	))
	.all(db)
	.await?
	{
		days.insert(
			row.day,
			DayRedemptions {
				day: row.day,
				redemptions: row.redemptions,
				redeemers: row.redeemers,
			},
		);
	}
	Ok(days.into_values().collect())
}
