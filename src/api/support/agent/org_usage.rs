use std::{
	collections::{BTreeMap, HashMap},
	fmt,
	time::Duration
};

use chrono::{DateTime, FixedOffset, NaiveDate, SecondsFormat, TimeDelta, Utc};
use entities::{prelude::*, support_agent_org_pulls, support_agent_org_usage};
use reqwest::{Client, ClientBuilder, StatusCode};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DatabaseConnection,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	Set,
	Statement,
	TransactionTrait,
	sea_query::OnConflict
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::time::{MissedTickBehavior, interval, sleep};

use crate::{
	api::{
		ApiState,
		support::{
			agent::pacing::midnight,
			screening::classifier::{API_VERSION, parse_keys},
			settings::SupportAgentSettings
		}
	},
	commands::ServeArgs
};

const USAGE_URL: &str = "https://api.anthropic.com/v1/organizations/analytics/usage";
const COST_URL: &str = "https://api.anthropic.com/v1/organizations/analytics/cost";
const ANALYTICS_BETA: &str = "analytics-usage-cost-2026-08-24";
const TIMEOUT: Duration = Duration::from_secs(30);
const START_DELAY: Duration = Duration::from_secs(5 * 60);
const TICK: Duration = Duration::from_secs(5 * 60);
const PULL_EVERY_MINUTES: i64 = 60;
const BACKOFF_MINUTES: i64 = 15;
const BACKOFF_MAX_MINUTES: i64 = 24 * 60;
const WINDOW_DAYS: i64 = 7;
const FIRST_WINDOW_DAYS: i64 = 31;
const EARLIEST_DAY: NaiveDate =
	NaiveDate::from_ymd_opt(2026, 1, 1).expect("a valid date");
const PAGE_LIMIT: &str = "1000";
const MAX_PAGES: usize = 50;
const MAX_ERROR: usize = 300;
const OTHER_MODEL: &str = "other";
const DIFF_MIN_USD: f64 = 0.01;
const DIFF_SHARE: f64 = 0.02;

#[derive(Clone)]
pub(in crate::api) struct UsagePuller {
	client: Client,
	keys: HashMap<String, String>
}

impl fmt::Debug for UsagePuller {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("UsagePuller")
			.field("organizations", &self.keys.keys().collect::<Vec<_>>())
			.finish()
	}
}

impl UsagePuller {
	pub(in crate::api) fn from_args(args: &ServeArgs) -> Self {
		Self {
			client: ClientBuilder::new()
				.https_only(true)
				.timeout(TIMEOUT)
				.build()
				.expect("Unable to build the usage report client"),
			keys: parse_keys(args.support_anthropic_admin_keys.expose())
		}
	}

	pub(in crate::api) fn organizations(
		&self,
		agent: &SupportAgentSettings
	) -> Vec<String> {
		agent
			.key_pool
			.iter()
			.filter(|key| self.keys.contains_key(&key.organization))
			.map(|key| key.organization.clone())
			.collect()
	}
}

#[derive(Debug, Deserialize)]
struct Page<T> {
	#[serde(default = "Vec::new")]
	data: Vec<T>,
	#[serde(default)]
	has_more: bool,
	next_page: Option<String>,
	data_refreshed_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Default, Deserialize)]
struct Group {
	model: Option<String>
}

#[derive(Debug, Default, Deserialize)]
struct CacheCreation {
	ephemeral_1h_input_tokens: Option<u64>,
	ephemeral_5m_input_tokens: Option<u64>
}

#[derive(Debug, Default, Deserialize)]
struct UsageMetrics {
	uncached_input_tokens: Option<u64>,
	cache_creation: Option<CacheCreation>,
	cache_read_input_tokens: Option<u64>,
	output_tokens: Option<u64>,
	requests: Option<u64>
}

#[derive(Debug, Deserialize)]
struct UsageRow {
	starting_at: DateTime<FixedOffset>,
	#[serde(default)]
	group: Group,
	#[serde(default)]
	usage: UsageMetrics
}

#[derive(Debug, Default, Deserialize)]
struct CostMetrics {
	amount: Option<String>,
	list_amount: Option<String>
}

#[derive(Debug, Deserialize)]
struct CostRow {
	starting_at: DateTime<FixedOffset>,
	#[serde(default)]
	group: Group,
	#[serde(default)]
	cost: CostMetrics
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Totals {
	uncached_input_tokens: u64,
	cache_creation_input_tokens: u64,
	cache_read_input_tokens: u64,
	output_tokens: u64,
	requests: u64,
	cost_usd: f64,
	list_cost_usd: f64
}

type Pulled = BTreeMap<(NaiveDate, String), Totals>;

fn timestamp(at: DateTime<Utc>) -> String {
	at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn bucket(starting_at: DateTime<FixedOffset>, group: &Group) -> (NaiveDate, String) {
	(
		starting_at.with_timezone(&Utc).date_naive(),
		group
			.model
			.as_deref()
			.map(str::trim)
			.filter(|model| !model.is_empty())
			.unwrap_or(OTHER_MODEL)
			.to_owned()
	)
}

fn cents_to_usd(raw: Option<&str>) -> f64 {
	raw.and_then(|value| value.trim().parse::<f64>().ok())
		.filter(|value| value.is_finite())
		.map_or(0.0, |cents| cents / 100.0)
}

fn add_usage(pulled: &mut Pulled, rows: Vec<UsageRow>) {
	for row in rows {
		let totals = pulled
			.entry(bucket(row.starting_at, &row.group))
			.or_default();
		let usage = row.usage;
		let creation = usage.cache_creation.unwrap_or_default();
		totals.uncached_input_tokens += usage.uncached_input_tokens.unwrap_or(0);
		totals.cache_creation_input_tokens +=
			creation.ephemeral_1h_input_tokens.unwrap_or(0)
				+ creation.ephemeral_5m_input_tokens.unwrap_or(0);
		totals.cache_read_input_tokens += usage.cache_read_input_tokens.unwrap_or(0);
		totals.output_tokens += usage.output_tokens.unwrap_or(0);
		totals.requests += usage.requests.unwrap_or(0);
	}
}

fn add_cost(pulled: &mut Pulled, rows: Vec<CostRow>) {
	for row in rows {
		let totals = pulled
			.entry(bucket(row.starting_at, &row.group))
			.or_default();
		totals.cost_usd += cents_to_usd(row.cost.amount.as_deref());
		totals.list_cost_usd += cents_to_usd(row.cost.list_amount.as_deref());
	}
}

fn earliest(
	left: Option<DateTime<FixedOffset>>,
	right: Option<DateTime<FixedOffset>>
) -> Option<DateTime<FixedOffset>> {
	match (left, right) {
		(Some(left), Some(right)) => Some(left.min(right)),
		(left, right) => left.or(right)
	}
}

async fn fetch<T: DeserializeOwned>(
	client: &Client,
	url: &str,
	key: &str,
	from: DateTime<Utc>,
	to: DateTime<Utc>
) -> Result<(Vec<T>, Option<DateTime<FixedOffset>>), String> {
	let mut restarted = false;
	let mut rows = Vec::new();
	let mut refreshed = None;
	let mut page: Option<String> = None;
	let mut pages = 0;
	loop {
		pages += 1;
		if pages > MAX_PAGES {
			return Err(format!("{url} had more than {MAX_PAGES} pages"));
		}
		let mut query = vec![
			("starting_at", timestamp(from)),
			("ending_at", timestamp(to)),
			("time_bucket_width", "1d".to_owned()),
			("group_by[]", "model".to_owned()),
			("order_by", "time".to_owned()),
			("order", "asc".to_owned()),
			("limit", PAGE_LIMIT.to_owned()),
		];
		if let Some(page) = &page {
			query.push(("page", page.clone()));
		}
		let response = client
			.get(url)
			.header("x-api-key", key)
			.header("anthropic-version", API_VERSION)
			.header("anthropic-beta", ANALYTICS_BETA)
			.query(&query)
			.send()
			.await
			.map_err(|error| format!("{url} is unreachable: {error}"))?;
		let status = response.status();
		if status == StatusCode::GONE && page.is_some() && !restarted {
			restarted = true;
			rows.clear();
			refreshed = None;
			page = None;
			continue;
		}
		if !status.is_success() {
			return Err(format!("{url} answered {status}"));
		}
		let body: Page<T> = response
			.json()
			.await
			.map_err(|error| format!("{url} sent an unreadable answer: {error}"))?;
		rows.extend(body.data);
		refreshed = earliest(refreshed, body.data_refreshed_at);
		match body.next_page.filter(|_| body.has_more) {
			Some(next) => page = Some(next),
			None => return Ok((rows, refreshed))
		}
	}
}

async fn pull(
	puller: &UsagePuller,
	key: &str,
	from: DateTime<Utc>,
	to: DateTime<Utc>
) -> Result<(Pulled, Option<DateTime<FixedOffset>>), String> {
	let (usage, usage_refreshed) =
		fetch::<UsageRow>(&puller.client, USAGE_URL, key, from, to).await?;
	let (cost, cost_refreshed) =
		fetch::<CostRow>(&puller.client, COST_URL, key, from, to).await?;
	let mut pulled = Pulled::new();
	add_usage(&mut pulled, usage);
	add_cost(&mut pulled, cost);
	let refreshed = match (usage_refreshed, cost_refreshed) {
		(Some(usage), Some(cost)) => Some(usage.min(cost)),
		_ => None
	};
	Ok((pulled, refreshed))
}

fn to_i64(value: u64) -> i64 { i64::try_from(value).unwrap_or(i64::MAX) }

async fn store(
	db: &DatabaseConnection,
	organization: &str,
	previous: Option<&support_agent_org_pulls::Model>,
	(from, to): (NaiveDate, NaiveDate),
	pulled: Pulled,
	refreshed: Option<DateTime<FixedOffset>>,
	now: DateTime<Utc>
) -> Result<(), DbErr> {
	let covered_from = previous.and_then(|pull| pull.covered_from);
	let txn = db.begin().await?;
	if refreshed.is_some() {
		SupportAgentOrgUsage::delete_many()
			.filter(support_agent_org_usage::Column::Organization.eq(organization))
			.filter(support_agent_org_usage::Column::Day.gte(from))
			.filter(support_agent_org_usage::Column::Day.lt(to))
			.exec(&txn)
			.await?;
		let rows: Vec<_> = pulled
			.into_iter()
			.map(
				|((day, model), totals)| support_agent_org_usage::ActiveModel {
					organization: Set(organization.to_owned()),
					day: Set(day),
					model: Set(model),
					uncached_input_tokens: Set(to_i64(totals.uncached_input_tokens)),
					cache_creation_input_tokens: Set(to_i64(
						totals.cache_creation_input_tokens
					)),
					cache_read_input_tokens: Set(to_i64(totals.cache_read_input_tokens)),
					output_tokens: Set(to_i64(totals.output_tokens)),
					requests: Set(to_i64(totals.requests)),
					cost_usd: Set(totals.cost_usd),
					list_cost_usd: Set(totals.list_cost_usd),
					pulled_at: Set(now.fixed_offset())
				}
			)
			.collect();
		if !rows.is_empty() {
			SupportAgentOrgUsage::insert_many(rows)
				.exec_without_returning(&txn)
				.await?;
		}
	}
	save_pull(&txn, support_agent_org_pulls::ActiveModel {
		organization: Set(organization.to_owned()),
		pulled_at: Set(Some(now.fixed_offset())),
		refreshed_at: Set(
			refreshed.or_else(|| previous.and_then(|pull| pull.refreshed_at))
		),
		covered_from: Set(match refreshed {
			Some(_) => Some(covered_from.map_or(from, |covered| covered.min(from))),
			None => covered_from
		}),
		failures: Set(0),
		retry_at: Set(None),
		error: Set(None),
		updated_at: Set(now.fixed_offset())
	})
	.await?;
	txn.commit().await
}

async fn save_pull(
	db: &impl ConnectionTrait,
	row: support_agent_org_pulls::ActiveModel
) -> Result<(), DbErr> {
	SupportAgentOrgPulls::insert(row)
		.on_conflict(
			OnConflict::column(support_agent_org_pulls::Column::Organization)
				.update_columns([
					support_agent_org_pulls::Column::PulledAt,
					support_agent_org_pulls::Column::RefreshedAt,
					support_agent_org_pulls::Column::CoveredFrom,
					support_agent_org_pulls::Column::Failures,
					support_agent_org_pulls::Column::RetryAt,
					support_agent_org_pulls::Column::Error,
					support_agent_org_pulls::Column::UpdatedAt
				])
				.to_owned()
		)
		.exec_without_returning(db)
		.await?;
	Ok(())
}

fn backoff(failures: i32) -> TimeDelta {
	let doublings = u32::try_from(failures.saturating_sub(1).clamp(0, 16)).unwrap_or(0);
	TimeDelta::minutes(
		BACKOFF_MINUTES
			.saturating_mul(1_i64 << doublings)
			.min(BACKOFF_MAX_MINUTES)
	)
}

async fn failed(
	db: &DatabaseConnection,
	organization: &str,
	previous: Option<&support_agent_org_pulls::Model>,
	error: &str,
	now: DateTime<Utc>
) -> Result<(), DbErr> {
	let failures = previous.map_or(0, |pull| pull.failures).saturating_add(1);
	save_pull(db, support_agent_org_pulls::ActiveModel {
		organization: Set(organization.to_owned()),
		pulled_at: Set(previous.and_then(|pull| pull.pulled_at)),
		refreshed_at: Set(previous.and_then(|pull| pull.refreshed_at)),
		covered_from: Set(previous.and_then(|pull| pull.covered_from)),
		failures: Set(failures),
		retry_at: Set(Some((now + backoff(failures)).fixed_offset())),
		error: Set(Some(error.chars().take(MAX_ERROR).collect())),
		updated_at: Set(now.fixed_offset())
	})
	.await
}

fn due(pull: Option<&support_agent_org_pulls::Model>, now: DateTime<Utc>) -> bool {
	let Some(pull) = pull else {
		return true;
	};
	if let Some(retry_at) = pull.retry_at {
		return retry_at <= now;
	}
	pull.pulled_at
		.is_none_or(|at| at + TimeDelta::minutes(PULL_EVERY_MINUTES) <= now)
}

async fn tick(state: &ApiState) -> Result<(), DbErr> {
	let puller = state.support_runtime.usage_puller();
	let settings = state.settings.get();
	let organizations = puller.organizations(&settings.support_agent);
	if organizations.is_empty() {
		return Ok(());
	}
	let db = &state.database;
	let pulls: HashMap<String, support_agent_org_pulls::Model> =
		SupportAgentOrgPulls::find()
			.filter(
				support_agent_org_pulls::Column::Organization
					.is_in(organizations.clone())
			)
			.all(db)
			.await?
			.into_iter()
			.map(|pull| (pull.organization.clone(), pull))
			.collect();
	for organization in organizations {
		let now = Utc::now();
		let previous = pulls.get(&organization);
		if !due(previous, now) {
			continue;
		}
		let Some(key) = puller.keys.get(&organization) else {
			continue;
		};
		let to = now.date_naive();
		let days = if previous.and_then(|pull| pull.covered_from).is_some() {
			WINDOW_DAYS
		} else {
			FIRST_WINDOW_DAYS
		};
		let from = (to - TimeDelta::days(days)).max(EARLIEST_DAY);
		if from >= to {
			continue;
		}
		let window = (
			midnight(from).with_timezone(&Utc),
			midnight(to).with_timezone(&Utc)
		);
		match pull(puller, key, window.0, window.1).await {
			Ok((pulled, refreshed)) => {
				store(
					db,
					&organization,
					previous,
					(from, to),
					pulled,
					refreshed,
					now
				)
				.await?;
			}
			Err(error) => {
				tracing::warn!(
					organization,
					error,
					"couldn't pull usage from the Usage and Cost API"
				);
				failed(db, &organization, previous, &error, now).await?;
			}
		}
	}
	Ok(())
}

pub(in crate::api) fn spawn_usage_pull(state: ApiState) {
	if state.support_runtime.usage_puller().keys.is_empty() {
		tracing::info!(
			"SUPPORT_ANTHROPIC_ADMIN_KEYS is unset, so organization usage isn't pulled \
			 from the Usage and Cost API"
		);
		return;
	}
	tokio::spawn(async move {
		sleep(START_DELAY).await;
		let mut ticks = interval(TICK);
		ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			ticks.tick().await;
			if let Err(error) = tick(&state).await {
				tracing::warn!(%error, "the organization usage pull failed a step");
			}
		}
	});
}

#[derive(Debug, FromQueryResult)]
struct DayCost {
	day: String,
	organization: String,
	cost_usd: f64
}

const REPORTED: &str = "SELECT to_char(date_trunc('day', created_at AT TIME ZONE \
                        'UTC'), 'YYYY-MM-DD') AS day, organization,
	COALESCE(sum(cost_usd), 0)::float8 AS cost_usd
	FROM support_agent_usage
	WHERE created_at >= $1 AND created_at < $2 AND organization = ANY($3::text[])
	GROUP BY 1, 2";

const PULLED: &str = "SELECT to_char(day, 'YYYY-MM-DD') AS day, organization,
	COALESCE(sum(cost_usd), 0)::float8 AS cost_usd
	FROM support_agent_org_usage
	WHERE day >= $1::date AND day < $2::date AND organization = ANY($3::text[])
	GROUP BY 1, 2";

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct Reconciliation {
	reported_usd: f64,
	pulled_usd: f64,
	organizations: Vec<OrganizationReconciliation>,
	days: Vec<DayReconciliation>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct OrganizationReconciliation {
	organization: String,
	reported_usd: f64,
	pulled_usd: f64,
	differs: bool,
	refreshed_at: Option<DateTime<FixedOffset>>,
	pulled_at: Option<DateTime<FixedOffset>>,
	error: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct DayReconciliation {
	day: String,
	organization: String,
	reported_usd: f64,
	pulled_usd: f64,
	complete: bool,
	differs: bool
}

fn differs(reported: f64, pulled: f64) -> bool {
	(pulled - reported).abs()
		> DIFF_MIN_USD.max(DIFF_SHARE * pulled.abs().max(reported.abs()))
}

fn day_range(from: DateTime<Utc>, to: DateTime<Utc>) -> (NaiveDate, NaiveDate) {
	let first = from.date_naive();
	let last = if midnight(to.date_naive()) == to.fixed_offset() {
		to.date_naive()
	} else {
		to.date_naive().succ_opt().unwrap_or(to.date_naive())
	};
	(first, last.max(first))
}

fn complete(day: &str, pull: Option<&support_agent_org_pulls::Model>) -> bool {
	let Some((refreshed, covered_from)) =
		pull.and_then(|pull| pull.refreshed_at.zip(pull.covered_from))
	else {
		return false;
	};
	NaiveDate::parse_from_str(day, "%Y-%m-%d")
		.ok()
		.filter(|day| *day >= covered_from)
		.and_then(|day| day.succ_opt())
		.is_some_and(|end| midnight(end) <= refreshed)
}

pub(in crate::api) async fn reconcile(
	db: &impl ConnectionTrait,
	organizations: Vec<String>,
	from: DateTime<Utc>,
	to: DateTime<Utc>
) -> Result<Option<Reconciliation>, DbErr> {
	if organizations.is_empty() {
		return Ok(None);
	}
	let (first, last) = day_range(from, to);
	let reported = DayCost::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		REPORTED,
		[
			midnight(first).into(),
			midnight(last).into(),
			organizations.clone().into()
		]
	))
	.all(db)
	.await?;
	let pulled = DayCost::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		PULLED,
		[first.into(), last.into(), organizations.clone().into()]
	))
	.all(db)
	.await?;
	let pulls: HashMap<String, support_agent_org_pulls::Model> =
		SupportAgentOrgPulls::find()
			.filter(
				support_agent_org_pulls::Column::Organization
					.is_in(organizations.clone())
			)
			.all(db)
			.await?
			.into_iter()
			.map(|pull| (pull.organization.clone(), pull))
			.collect();
	let mut merged: BTreeMap<(String, String), (f64, f64)> = BTreeMap::new();
	for row in reported {
		merged.entry((row.day, row.organization)).or_default().0 += row.cost_usd;
	}
	for row in pulled {
		merged.entry((row.day, row.organization)).or_default().1 += row.cost_usd;
	}
	let mut totals: HashMap<String, (f64, f64)> = HashMap::new();
	let mut reported_usd = 0.0;
	let mut pulled_usd = 0.0;
	let mut days = Vec::with_capacity(merged.len());
	for ((day, organization), (reported, pulled)) in merged {
		reported_usd += reported;
		pulled_usd += pulled;
		let complete = complete(&day, pulls.get(&organization));
		if complete {
			let entry = totals.entry(organization.clone()).or_default();
			entry.0 += reported;
			entry.1 += pulled;
		}
		days.push(DayReconciliation {
			differs: complete && differs(reported, pulled),
			day,
			organization,
			reported_usd: reported,
			pulled_usd: pulled,
			complete
		});
	}
	let organizations = organizations
		.iter()
		.map(|organization| {
			let (reported, pulled) =
				totals.get(organization).copied().unwrap_or_default();
			let pull = pulls.get(organization);
			OrganizationReconciliation {
				organization: organization.clone(),
				reported_usd: reported,
				pulled_usd: pulled,
				differs: differs(reported, pulled),
				refreshed_at: pull.and_then(|pull| pull.refreshed_at),
				pulled_at: pull.and_then(|pull| pull.pulled_at),
				error: pull.and_then(|pull| pull.error.clone())
			}
		})
		.collect();
	Ok(Some(Reconciliation {
		reported_usd,
		pulled_usd,
		organizations,
		days
	}))
}
