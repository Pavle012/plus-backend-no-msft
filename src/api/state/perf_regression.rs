
use std::{
	collections::{BTreeMap, BTreeSet, HashMap, HashSet},
	time::Duration,
};

use chrono::{NaiveDate, Timelike as _, Utc};
use entities::{perf_profile, perf_regression, perf_report, prelude::*};
use sea_orm::{
	ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbBackend, DbErr, EntityTrait,
	FromQueryResult, QueryFilter as _, Set, Statement, TransactionTrait as _,
	prelude::DateTimeWithTimeZone,
	sea_query::{Expr, OnConflict},
};
use tracing::{info, warn};

use super::perf_daily::{self, background, execute_in_background};
use crate::api::v1::SyncStorage;

const RUN_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Keeps the first run clear of the reconnects that follow a restart.
const FIRST_RUN_DELAY: Duration = Duration::from_secs(5 * 60);
/// UTC hours with the fewest players, for work that reads all of `perf_report`.
/// Longer than `RUN_INTERVAL`, or a day's runs could all miss it.
const QUIET_HOURS: std::ops::Range<u32> = 4..11;
const WINDOW_DAYS: i32 = 30;
pub(in crate::api) const RETENTION_DAYS: i32 = 14;
const ROLLUP_RETENTION_DAYS: i32 = 90;
const PROFILE_RETENTION_DAYS: i64 = 30;
const MIN_PAIRS: i32 = 20;
const MIN_SOLO_PAIRS: i32 = 10;
const MIN_CONTROL_PLAYERS: i64 = 10;
const PACK_CHUNK: usize = 10_000;
const PAIR_CHUNK: usize = 2_000;
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ALERT_LINES: usize = 15;
const MAX_ALERT_LEN: usize = 1900;
const MAX_BUNDLE_SHOWN: usize = 3;
const MIN_BUNDLE_OVERLAP: f64 = 0.9;
const UPDATE: &str = "update";

const METRICS: [(&str, f64); 3] = [("median_fps", 0.95), ("low1_fps", 0.92), ("low01_fps", 0.90)];

pub(super) fn spawn_perf_regression(database: DatabaseConnection, webhook: Option<String>) {
	tokio::spawn(async move {
		let http = reqwest::Client::new();
		let mut diffs = Diffs::new();
		let mut controls = ControlCache::new();
		let mut pruned_on = None;
		tokio::time::sleep(FIRST_RUN_DELAY).await;
		loop {
			let now = Utc::now();
			if QUIET_HOURS.contains(&now.hour()) && pruned_on != Some(now.date_naive()) {
				match prune_packs(&database).await {
					Ok(()) => pruned_on = Some(now.date_naive()),
					Err(error) => warn!("Unable to prune mod packs: {error}"),
				}
			}
			if let Err(error) = run(&database, &http, webhook.as_deref(), &mut diffs, &mut controls).await {
				warn!("Unable to check for performance regressions: {error}");
			}
			tokio::time::sleep(RUN_INTERVAL).await;
		}
	});
}

pub(super) fn spawn_profile_prune(database: DatabaseConnection, storage: SyncStorage) {
	tokio::spawn(async move {
		loop {
			if let Err(error) = prune_profiles(&database, &storage).await {
				warn!("Unable to prune spark profiles: {error}");
			}
			tokio::time::sleep(RUN_INTERVAL).await;
		}
	});
}

async fn prune_packs(database: &DatabaseConnection) -> Result<(), DbErr> {
	execute_in_background(
		database,
		Statement::from_string(
			DbBackend::Postgres,
			"DELETE FROM perf_pack p \
			 WHERE first_seen_at < now() - interval '1 day' \
			   AND NOT EXISTS (SELECT 1 FROM perf_report r WHERE r.pack_hash = p.pack_hash) \
			   AND NOT EXISTS (SELECT 1 FROM perf_player_day d WHERE d.pack_hash = p.pack_hash)",
		),
	)
	.await
}

async fn prune_profiles(database: &DatabaseConnection, storage: &SyncStorage) -> Result<(), DbErr> {
	let expired = PerfProfile::find()
		.filter(
			perf_profile::Column::CreatedAt
				.lt(Utc::now() - chrono::Duration::days(PROFILE_RETENTION_DAYS)),
		)
		.all(database)
		.await?;
	let mut removed = Vec::with_capacity(expired.len());
	for profile in expired {
		match storage.remove(&profile.s3_key).await {
			Ok(()) => removed.push(profile.id),
			Err(error) => warn!(key = profile.s3_key, "Unable to delete spark profile: {error}"),
		}
	}
	for ids in removed.chunks(PACK_CHUNK) {
		PerfProfile::delete_many()
			.filter(perf_profile::Column::Id.is_in(ids.iter().copied()))
			.exec(database)
			.await?;
	}
	Ok(())
}

#[derive(Debug, FromQueryResult)]
struct Cohort {
	minecraft_version: String,
	loader: String,
}

#[derive(Debug, Clone, FromQueryResult)]
struct PlayerDay {
	day: NaiveDate,
	player_id: i32,
	pack_hash: String,
	gpu: String,
	cpu: String,
	render_distance: i32,
	shaders: bool,
	server: String,
	first_seen: DateTimeWithTimeZone,
	last_seen: DateTimeWithTimeZone,
	median_fps: Option<f64>,
	low1_fps: f64,
	low01_fps: f64,
}

impl PlayerDay {
	fn metrics(&self) -> [Option<f64>; 3] {
		[self.median_fps, Some(self.low1_fps), Some(self.low01_fps)]
	}
}

type Diffs = HashMap<(String, String), Vec<Change>>;

type DayPair = (NaiveDate, NaiveDate);
/// Control groups by cohort, for day pairs that are over and cannot change.
/// Working them all out again takes minutes.
type ControlCache = HashMap<(String, String), HashMap<DayPair, Option<Control>>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Change {
	mod_id: String,
	from: String,
	to: String,
}

impl Change {
	fn kind(&self) -> &'static str {
		match (self.from.is_empty(), self.to.is_empty()) {
			(true, _) => "added",
			(_, true) => "removed",
			_ => UPDATE,
		}
	}
}

#[derive(Debug)]
struct Transition {
	player_id: i32,
	days: (NaiveDate, NaiveDate),
	changes: Vec<Change>,
	ratios: [Option<f64>; 3],
	adjusted: [Option<f64>; 3],
}

#[derive(Debug, Default)]
struct Evidence {
	all: [Vec<f64>; 3],
	solo: [Vec<f64>; 3],
	adjusted: [Vec<f64>; 3],
}

#[derive(Debug, FromQueryResult)]
struct Control {
	before_day: NaiveDate,
	after_day: NaiveDate,
	players: i64,
	median_players: i64,
	before_median_fps: Option<f64>,
	after_median_fps: Option<f64>,
	before_low1_fps: Option<f64>,
	after_low1_fps: Option<f64>,
	before_low01_fps: Option<f64>,
	after_low01_fps: Option<f64>,
}

impl Control {
	fn ratios(&self) -> [Option<f64>; 3] {
		let lows = self.players >= MIN_CONTROL_PLAYERS;
		[
			ratio(self.before_median_fps, self.after_median_fps)
				.filter(|_| self.median_players >= MIN_CONTROL_PLAYERS),
			ratio(self.before_low1_fps, self.after_low1_fps).filter(|_| lows),
			ratio(self.before_low01_fps, self.after_low01_fps).filter(|_| lows),
		]
	}
}

async fn run(
	database: &DatabaseConnection,
	http: &reqwest::Client,
	webhook: Option<&str>,
	diffs: &mut Diffs,
	controls: &mut ControlCache,
) -> Result<(), DbErr> {
	let started: DateTimeWithTimeZone = Utc::now().into();
	perf_daily::rollup(database).await?;
	perf_daily::player_rollup(database).await?;
	perf_daily::afk_rollup(database).await?;

	// Only versions that are new today: finding each version's first report
	// any other way reads the whole table.
	execute_in_background(
		database,
		Statement::from_string(
			DbBackend::Postgres,
			"INSERT INTO perf_release (client_version, first_seen) \
			 SELECT r.client_version, min(r.reported_at) FROM perf_report r \
			 WHERE r.reported_at >= now() - interval '1 day' \
			   AND NOT EXISTS (SELECT 1 FROM perf_release k \
			                   WHERE k.client_version = r.client_version) \
			 GROUP BY r.client_version \
			 HAVING (SELECT 1 FROM perf_report o \
			         WHERE o.client_version = r.client_version \
			           AND o.reported_at < now() - interval '1 day' LIMIT 1) IS NULL \
			 ON CONFLICT (client_version) DO NOTHING",
		),
	)
	.await?;
	PerfReport::delete_many()
		.filter(
			perf_report::Column::ReportedAt
				.lt(started - chrono::Duration::days(RETENTION_DAYS.into())),
		)
		.exec(database)
		.await?;
	database
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"DELETE FROM perf_player_day WHERE day < (now() AT TIME ZONE 'UTC')::date - $1",
			[ROLLUP_RETENTION_DAYS.into()],
		))
		.await?;

	let cohorts = Cohort::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT DISTINCT minecraft_version, loader FROM perf_player_day \
		 WHERE day > (now() AT TIME ZONE 'UTC')::date - $1",
		[WINDOW_DAYS.into()],
	))
	.all(database)
	.await?;

	let mut previous = std::mem::take(diffs);
	for cohort in cohorts {
		check_cohort(database, &cohort, started, &mut previous, diffs, controls).await?;
	}
	let stale = started - chrono::Duration::from_std(RUN_INTERVAL * 2).expect("interval fits");
	PerfRegression::delete_many()
		.filter(perf_regression::Column::UpdatedAt.lt(stale))
		.exec(database)
		.await?;

	if let Some(webhook) = webhook {
		notify(database, http, webhook).await?;
	}
	Ok(())
}

async fn check_cohort(
	database: &DatabaseConnection,
	cohort: &Cohort,
	started: DateTimeWithTimeZone,
	previous: &mut Diffs,
	diffs: &mut Diffs,
	control_cache: &mut ControlCache,
) -> Result<(), DbErr> {
	let rows = PlayerDay::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT * FROM ( \
		     SELECT day, player_id, pack_hash, gpu, cpu, render_distance, shaders, server, \
		            first_seen, last_seen, median_fps, low1_fps, low01_fps, \
		            min(pack_hash) OVER setup <> max(pack_hash) OVER setup AS changed \
		     FROM perf_player_day \
		     WHERE minecraft_version = $1 AND loader = $2 \
		       AND day > (now() AT TIME ZONE 'UTC')::date - $3 \
		     WINDOW setup AS (PARTITION BY player_id, gpu, cpu, render_distance, shaders, server) \
		 ) d WHERE changed",
		[
			cohort.minecraft_version.clone().into(),
			cohort.loader.clone().into(),
			WINDOW_DAYS.into(),
		],
	))
	.all(database)
	.await?;

	let steps = consecutive(&rows);
	let pairs: Vec<(String, String)> = steps
		.iter()
		.map(|(a, b)| (a.pack_hash.clone(), b.pack_hash.clone()))
		.collect();
	let missing = reuse(previous, diffs, &pairs);
	for chunk in missing.chunks(PAIR_CHUNK) {
		let hashes: Vec<String> = chunk
			.iter()
			.flat_map(|(a, b)| [a.clone(), b.clone()])
			.collect::<HashSet<_>>()
			.into_iter()
			.collect();
		let packs = load_packs(database, &hashes).await?;
		for (a, b) in chunk {
			if let (Some(before), Some(after)) = (packs.get(a), packs.get(b)) {
				diffs.insert((a.clone(), b.clone()), diff(before, after));
			}
		}
	}
	let mut transitions = steps
		.into_iter()
		.zip(&pairs)
		.filter_map(|((a, b), pair)| transition(a, b, diffs.get(pair)?))
		.collect::<Vec<_>>();
	let controls = control_cache
		.entry((cohort.minecraft_version.clone(), cohort.loader.clone()))
		.or_default();
	let wanted: HashSet<DayPair> = transitions.iter().map(|t| t.days).collect();
	let missing = missing_controls(controls, &wanted);
	let mut loaded = load_controls(database, cohort, &missing).await?;
	for days in missing {
		controls.insert(days, loaded.remove(&days));
	}
	for transition in &mut transitions {
		if let Some(Some(control)) = controls.get(&transition.days) {
			transition.adjusted = adjust(transition.ratios, control.ratios());
		}
	}
	let today = started.naive_utc().date();
	controls.retain(|(_, after), _| *after < today);

	for (changes, indices) in bundles(&transitions) {
		let evidence = attribute(&transitions, &indices, &changes);
		let primary = &changes[primary(&changes)];
		let bundle: Vec<String> = changes
			.iter()
			.filter(|c| *c != primary)
			.map(|c| c.mod_id.clone())
			.collect();
		for (index, (metric, threshold)) in METRICS.into_iter().enumerate() {
			let Some((ratio, pairs)) = median(&evidence.all[index]) else {
				continue;
			};
			let adjusted = median(&evidence.adjusted[index])
				.filter(|(_, n)| count(*n) >= MIN_PAIRS)
				.map(|(r, _)| r);
			if count(pairs) < MIN_PAIRS || !adjusted.is_some_and(|a| a < threshold) {
				continue;
			}
			record(database, perf_regression::ActiveModel {
				minecraft_version: Set(cohort.minecraft_version.clone()),
				loader: Set(cohort.loader.clone()),
				mod_id: Set(primary.mod_id.clone()),
				from_version: Set(primary.from.clone()),
				to_version: Set(primary.to.clone()),
				metric: Set(metric.to_owned()),
				pairs: Set(count(pairs)),
				ratio: Set(ratio),
				solo_pairs: Set(count(evidence.solo[index].len())),
				solo_ratio: Set(median(&evidence.solo[index]).map(|(r, _)| r)),
				kind: Set(primary.kind().to_owned()),
				bundle: Set(bundle.clone()),
				adjusted_ratio: Set(adjusted),
				updated_at: Set(started),
				..Default::default()
			})
			.await?;
		}
	}
	Ok(())
}

/// Forgets pairs no longer wanted, and returns the ones still to be loaded.
fn missing_controls(
	controls: &mut HashMap<DayPair, Option<Control>>,
	wanted: &HashSet<DayPair>,
) -> Vec<DayPair> {
	controls.retain(|days, _| wanted.contains(days));
	wanted
		.iter()
		.filter(|days| !controls.contains_key(days))
		.copied()
		.collect()
}

async fn load_controls(
	database: &DatabaseConnection,
	cohort: &Cohort,
	pairs: &[DayPair],
) -> Result<HashMap<DayPair, Control>, DbErr> {
	if pairs.is_empty() {
		return Ok(HashMap::new());
	}
	let (before, after): (Vec<NaiveDate>, Vec<NaiveDate>) = pairs.iter().copied().unzip();
	let txn = background(database).await?;
	let rows = Control::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"WITH pairs AS ( \
		     SELECT DISTINCT * FROM unnest($3::date[], $4::date[]) AS p(before_day, after_day) \
		 ), sides AS ( \
		     SELECT p.before_day, p.after_day, true AS before, d.player_id, d.pack_hash, d.gpu, \
		            d.cpu, d.render_distance, d.shaders, d.server, \
		            d.median_fps, d.low1_fps, d.low01_fps \
		     FROM pairs p JOIN perf_player_day d ON d.minecraft_version = $1 \
		      AND d.loader = $2 AND d.day = p.before_day \
		     UNION ALL \
		     SELECT p.before_day, p.after_day, false, d.player_id, d.pack_hash, d.gpu, \
		            d.cpu, d.render_distance, d.shaders, d.server, \
		            d.median_fps, d.low1_fps, d.low01_fps \
		     FROM pairs p JOIN perf_player_day d ON d.minecraft_version = $1 \
		      AND d.loader = $2 AND d.day = p.after_day \
		 ), unchanged AS ( \
		     SELECT before_day, after_day, player_id, \
		            max(median_fps) FILTER (WHERE before) AS before_median_fps, \
		            max(median_fps) FILTER (WHERE NOT before) AS after_median_fps, \
		            max(low1_fps) FILTER (WHERE before) AS before_low1_fps, \
		            max(low1_fps) FILTER (WHERE NOT before) AS after_low1_fps, \
		            max(low01_fps) FILTER (WHERE before) AS before_low01_fps, \
		            max(low01_fps) FILTER (WHERE NOT before) AS after_low01_fps \
		     FROM sides \
		     GROUP BY before_day, after_day, player_id, gpu, cpu, render_distance, shaders, server \
		     HAVING count(*) FILTER (WHERE before) = 1 AND count(*) FILTER (WHERE NOT before) = 1 \
		        AND min(pack_hash) = max(pack_hash) \
		 ), per_player AS ( \
		     SELECT before_day, after_day, \
		            percentile_cont(0.5) WITHIN GROUP (ORDER BY before_median_fps) \
		                FILTER (WHERE after_median_fps IS NOT NULL) AS before_median_fps, \
		            percentile_cont(0.5) WITHIN GROUP (ORDER BY after_median_fps) \
		                FILTER (WHERE before_median_fps IS NOT NULL) AS after_median_fps, \
		            percentile_cont(0.5) WITHIN GROUP (ORDER BY before_low1_fps) AS before_low1_fps, \
		            percentile_cont(0.5) WITHIN GROUP (ORDER BY after_low1_fps) AS after_low1_fps, \
		            percentile_cont(0.5) WITHIN GROUP (ORDER BY before_low01_fps) AS before_low01_fps, \
		            percentile_cont(0.5) WITHIN GROUP (ORDER BY after_low01_fps) AS after_low01_fps \
		     FROM unchanged GROUP BY before_day, after_day, player_id \
		 ) \
		 SELECT before_day, after_day, count(*) AS players, \
		        count(*) FILTER (WHERE before_median_fps IS NOT NULL \
		                           AND after_median_fps IS NOT NULL) AS median_players, \
		        percentile_cont(0.5) WITHIN GROUP (ORDER BY before_median_fps) \
		            FILTER (WHERE after_median_fps IS NOT NULL) AS before_median_fps, \
		        percentile_cont(0.5) WITHIN GROUP (ORDER BY after_median_fps) \
		            FILTER (WHERE before_median_fps IS NOT NULL) AS after_median_fps, \
		        percentile_cont(0.5) WITHIN GROUP (ORDER BY before_low1_fps) AS before_low1_fps, \
		        percentile_cont(0.5) WITHIN GROUP (ORDER BY after_low1_fps) AS after_low1_fps, \
		        percentile_cont(0.5) WITHIN GROUP (ORDER BY before_low01_fps) AS before_low01_fps, \
		        percentile_cont(0.5) WITHIN GROUP (ORDER BY after_low01_fps) AS after_low01_fps \
		 FROM per_player GROUP BY before_day, after_day",
		[
			cohort.minecraft_version.clone().into(),
			cohort.loader.clone().into(),
			before.into(),
			after.into(),
		],
	))
	.all(&txn)
	.await?;
	txn.commit().await?;
	Ok(rows.into_iter().map(|c| ((c.before_day, c.after_day), c)).collect())
}

fn count(n: usize) -> i32 {
	i32::try_from(n).unwrap_or(i32::MAX)
}

fn ratio(before: Option<f64>, after: Option<f64>) -> Option<f64> {
	match (before, after) {
		(Some(before), Some(after)) if before > 0.0 => Some(after / before),
		_ => None,
	}
}

fn consecutive(rows: &[PlayerDay]) -> Vec<(&PlayerDay, &PlayerDay)> {
	let mut setups: HashMap<_, Vec<&PlayerDay>> = HashMap::new();
	for row in rows {
		setups
			.entry((row.player_id, &row.gpu, &row.cpu, row.render_distance, row.shaders, &row.server))
			.or_default()
			.push(row);
	}
	setups
		.into_values()
		.flat_map(|mut days| {
			days.sort_by_key(|d| d.first_seen);
			switches(&days)
		})
		.collect()
}

fn switches<'a>(days: &[&'a PlayerDay]) -> Vec<(&'a PlayerDay, &'a PlayerDay)> {
	days.windows(2)
		.enumerate()
		.filter(|(i, w)| {
			w[0].pack_hash != w[1].pack_hash
				&& w[0].last_seen <= w[1].first_seen
				&& !days[..*i].iter().any(|d| d.pack_hash == w[1].pack_hash)
				&& !days[i + 2..].iter().any(|d| d.pack_hash == w[0].pack_hash)
		})
		.map(|(_, w)| (w[0], w[1]))
		.collect()
}

fn transition(before: &PlayerDay, after: &PlayerDay, changes: &[Change]) -> Option<Transition> {
	if changes.is_empty() {
		return None;
	}
	let (b, a) = (before.metrics(), after.metrics());
	Some(Transition {
		player_id: before.player_id,
		days: (before.day, after.day),
		changes: changes.to_vec(),
		ratios: [ratio(b[0], a[0]), ratio(b[1], a[1]), ratio(b[2], a[2])],
		adjusted: [None; 3],
	})
}

fn reuse(previous: &mut Diffs, diffs: &mut Diffs, pairs: &[(String, String)]) -> Vec<(String, String)> {
	let mut missing = HashSet::new();
	for pair in pairs {
		if diffs.contains_key(pair) {
			continue;
		}
		match previous.remove_entry(pair) {
			Some((pair, changes)) => {
				diffs.insert(pair, changes);
			}
			None => {
				missing.insert(pair.clone());
			}
		}
	}
	missing.into_iter().collect()
}

fn diff(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<Change> {
	let ids: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
	ids.into_iter()
		.filter_map(|id| {
			let from = before.get(id).cloned().unwrap_or_default();
			let to = after.get(id).cloned().unwrap_or_default();
			(from != to).then(|| Change {
				mod_id: id.clone(),
				from,
				to,
			})
		})
		.collect()
}

fn adjust(ratios: [Option<f64>; 3], control: [Option<f64>; 3]) -> [Option<f64>; 3] {
	std::array::from_fn(|i| ratio(control[i], ratios[i]))
}

fn bundles(transitions: &[Transition]) -> Vec<(Vec<Change>, Vec<usize>)> {
	let mut seen: BTreeMap<&Change, Vec<usize>> = BTreeMap::new();
	for (index, transition) in transitions.iter().enumerate() {
		for change in &transition.changes {
			seen.entry(change).or_default().push(index);
		}
	}
	let mut order: Vec<&Change> = seen.keys().copied().collect();
	order.sort_by(|a, b| seen[b].len().cmp(&seen[a].len()).then(a.cmp(b)));

	let mut taken: HashSet<&Change> = HashSet::new();
	let mut bundles = Vec::new();
	for seed in order {
		if !taken.insert(seed) {
			continue;
		}
		let own = &seen[seed];
		let mut shared: BTreeMap<&Change, usize> = BTreeMap::new();
		for &index in own {
			for change in &transitions[index].changes {
				if !taken.contains(change) {
					*shared.entry(change).or_default() += 1;
				}
			}
		}
		let mut members = vec![seed.clone()];
		let mut indices: BTreeSet<usize> = own.iter().copied().collect();
		for (change, common) in shared {
			let union = own.len() + seen[change].len() - common;
			if common as f64 >= MIN_BUNDLE_OVERLAP * union as f64 {
				taken.insert(change);
				members.push(change.clone());
				indices.extend(&seen[change]);
			}
		}
		members.sort();
		bundles.push((members, indices.into_iter().collect()));
	}
	bundles
}

fn primary(changes: &[Change]) -> usize {
	changes.iter().position(|c| c.kind() == UPDATE).unwrap_or(0)
}

fn attribute(transitions: &[Transition], indices: &[usize], members: &[Change]) -> Evidence {
	let mut per_player: HashMap<i32, Evidence> = HashMap::new();
	for transition in indices.iter().map(|&i| &transitions[i]) {
		let entry = per_player.entry(transition.player_id).or_default();
		let solo = transition.changes.iter().all(|c| members.contains(c));
		for index in 0..METRICS.len() {
			if let Some(ratio) = transition.ratios[index] {
				entry.all[index].push(ratio);
				if solo {
					entry.solo[index].push(ratio);
				}
			}
			if let Some(adjusted) = transition.adjusted[index] {
				entry.adjusted[index].push(adjusted);
			}
		}
	}

	let mut evidence = Evidence::default();
	for player in per_player.into_values() {
		for index in 0..METRICS.len() {
			for (from, to) in [
				(&player.all, &mut evidence.all),
				(&player.solo, &mut evidence.solo),
				(&player.adjusted, &mut evidence.adjusted),
			] {
				if let Some((ratio, _)) = median(&from[index]) {
					to[index].push(ratio);
				}
			}
		}
	}
	evidence
}

fn median(values: &[f64]) -> Option<(f64, usize)> {
	let mut values: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
	if values.is_empty() {
		return None;
	}
	values.sort_by(f64::total_cmp);
	let mid = values.len() / 2;
	let median = if values.len().is_multiple_of(2) {
		(values[mid - 1] + values[mid]) / 2.0
	} else {
		values[mid]
	};
	Some((median, values.len()))
}

#[derive(Debug, FromQueryResult)]
struct PackMods {
	pack_hash: String,
	mods: String,
}

async fn load_packs(
	database: &DatabaseConnection,
	hashes: &[String],
) -> Result<HashMap<String, BTreeMap<String, String>>, DbErr> {
	let packs = PackMods::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT pack_hash, mods::text AS mods FROM perf_pack WHERE pack_hash = ANY($1)",
		[hashes.to_vec().into()],
	))
	.all(database)
	.await?;
	Ok(packs
		.into_iter()
		.filter_map(|p| Some((p.pack_hash, serde_json::from_str(&p.mods).ok()?)))
		.collect())
}

async fn record(database: &DatabaseConnection, row: perf_regression::ActiveModel) -> Result<(), DbErr> {
	PerfRegression::insert(row)
		.on_conflict(
			OnConflict::columns([
				perf_regression::Column::MinecraftVersion,
				perf_regression::Column::Loader,
				perf_regression::Column::ModId,
				perf_regression::Column::FromVersion,
				perf_regression::Column::ToVersion,
				perf_regression::Column::Metric,
			])
			.update_columns([
				perf_regression::Column::Pairs,
				perf_regression::Column::Ratio,
				perf_regression::Column::SoloPairs,
				perf_regression::Column::SoloRatio,
				perf_regression::Column::Kind,
				perf_regression::Column::Bundle,
				perf_regression::Column::AdjustedRatio,
				perf_regression::Column::UpdatedAt,
			])
			.to_owned(),
		)
		.exec_without_returning(database)
		.await?;
	Ok(())
}

fn alerts(r: &perf_regression::Model) -> bool {
	let Some(&(_, threshold)) = METRICS.iter().find(|(metric, _)| *metric == r.metric) else {
		return false;
	};
	r.kind == UPDATE
		&& r.pairs >= MIN_PAIRS
		&& r.solo_pairs >= MIN_SOLO_PAIRS
		&& r.adjusted_ratio.is_some_and(|a| a < threshold)
}

fn describe(r: &perf_regression::Model) -> String {
	let change = match (r.from_version.is_empty(), r.to_version.is_empty()) {
		(true, _) => format!("`{}` added ({})", r.mod_id, r.to_version),
		(_, true) => format!("`{}` removed ({})", r.mod_id, r.from_version),
		_ => format!("`{}` {} → {}", r.mod_id, r.from_version, r.to_version),
	};
	let bundle = match r.bundle.len() {
		0 => String::new(),
		1..=MAX_BUNDLE_SHOWN => format!(" with {}", r.bundle.join(", ")),
		n => format!(
			" with {} and {} more",
			r.bundle[..MAX_BUNDLE_SHOWN].join(", "),
			n - MAX_BUNDLE_SHOWN
		),
	};
	let solo = r
		.solo_ratio
		.map(|s| format!(", {:.1}% across {} who changed only this", (1.0 - s) * 100.0, r.solo_pairs))
		.unwrap_or_default();
	format!(
		"{change}{bundle} on {} {}: {} {:.1}% lower after adjusting for unchanged players \
		 ({:.1}% raw across {} players){solo}",
		r.minecraft_version,
		r.loader,
		r.metric,
		(1.0 - r.adjusted_ratio.unwrap_or(r.ratio)) * 100.0,
		(1.0 - r.ratio) * 100.0,
		r.pairs,
	)
}

fn alert_message(fresh: &[perf_regression::Model]) -> String {
	let mut message = "**Performance regressions detected**".to_owned();
	let mut shown = 0;
	for line in fresh.iter().take(MAX_ALERT_LINES).map(describe) {
		if message.len() + 1 + line.len() > MAX_ALERT_LEN {
			break;
		}
		message.push('\n');
		message.push_str(&line);
		shown += 1;
	}
	if fresh.len() > shown {
		message.push_str(&format!("\n…and {} more in /v1/analytics/perf", fresh.len() - shown));
	}
	message
}

async fn notify(database: &DatabaseConnection, http: &reqwest::Client, webhook: &str) -> Result<(), DbErr> {
	let candidates: Vec<_> = PerfRegression::find()
		.filter(perf_regression::Column::Notified.eq(false))
		.all(database)
		.await?
		.into_iter()
		.filter(alerts)
		.collect();
	let mut fresh = Vec::new();
	let txn = database.begin().await?;
	for r in candidates {
		if set_notified(&txn, &r, true).await? {
			fresh.push(r);
		}
	}
	txn.commit().await?;
	if fresh.is_empty() {
		return Ok(());
	}
	fresh.sort_by(|a, b| b.solo_pairs.cmp(&a.solo_pairs).then(a.ratio.total_cmp(&b.ratio)));

	let message = alert_message(&fresh);
	warn!("{message}");

	let sent = http
		.post(webhook)
		.timeout(WEBHOOK_TIMEOUT)
		.json(&serde_json::json!({ "content": message }))
		.send()
		.await
		.and_then(reqwest::Response::error_for_status);
	if let Err(error) = sent {
		warn!("Unable to post performance regressions: {}", error.without_url());
		let txn = database.begin().await?;
		for r in &fresh {
			set_notified(&txn, r, false).await?;
		}
		txn.commit().await?;
		return Ok(());
	}
	info!("Reported {} performance regressions to the webhook", fresh.len());
	Ok(())
}

async fn set_notified(
	database: &impl ConnectionTrait,
	r: &perf_regression::Model,
	value: bool,
) -> Result<bool, DbErr> {
	let result = PerfRegression::update_many()
		.col_expr(perf_regression::Column::Notified, Expr::value(value))
		.filter(perf_regression::Column::MinecraftVersion.eq(&r.minecraft_version))
		.filter(perf_regression::Column::Loader.eq(&r.loader))
		.filter(perf_regression::Column::ModId.eq(&r.mod_id))
		.filter(perf_regression::Column::FromVersion.eq(&r.from_version))
		.filter(perf_regression::Column::ToVersion.eq(&r.to_version))
		.filter(perf_regression::Column::Metric.eq(&r.metric))
		.filter(perf_regression::Column::Notified.eq(!value))
		.exec(database)
		.await?;
	Ok(result.rows_affected == 1)
}

#[cfg(test)]
mod tests {
	use std::collections::{BTreeMap, HashMap};

	use chrono::{NaiveDate, TimeZone as _, Utc};

	use entities::perf_regression;

	use super::{
		missing_controls, Change, Control, MAX_ALERT_LEN, MIN_CONTROL_PLAYERS, PlayerDay, Transition, adjust,
		alert_message, alerts, attribute, bundles, consecutive, diff, median, primary, reuse,
		transition,
	};

	fn mods(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
		entries.iter().map(|(id, v)| ((*id).to_owned(), (*v).to_owned())).collect()
	}

	fn date(day: u32) -> NaiveDate {
		NaiveDate::from_ymd_opt(2026, 11, day).expect("valid date")
	}

	fn row(player_id: i32, pack: &str, gpu: &str, day: u32, fps: f64) -> PlayerDay {
		PlayerDay {
			day: date(day),
			player_id,
			pack_hash: pack.to_owned(),
			gpu: gpu.to_owned(),
			cpu: "cpu".to_owned(),
			render_distance: 12,
			shaders: false,
			server: "hypixel.net".to_owned(),
			first_seen: Utc.with_ymd_and_hms(2026, 11, day, 0, 0, 0).single().expect("valid date").into(),
			last_seen: Utc.with_ymd_and_hms(2026, 11, day, 0, 0, 0).single().expect("valid date").into(),
			median_fps: Some(fps),
			low1_fps: fps / 2.0,
			low01_fps: fps / 3.0,
		}
	}

	fn change(id: &str, from: &str, to: &str) -> Change {
		Change { mod_id: id.to_owned(), from: from.to_owned(), to: to.to_owned() }
	}

	fn moved(player_id: i32, changes: Vec<Change>, ratio: f64) -> Transition {
		Transition {
			player_id,
			days: (date(1), date(2)),
			changes,
			ratios: [Some(ratio); 3],
			adjusted: [Some(ratio); 3],
		}
	}

	fn finding(kind: &str, pairs: i32, solo_pairs: i32, ratio: f64, adjusted: Option<f64>) -> perf_regression::Model {
		perf_regression::Model {
			minecraft_version: "1.21.11".to_owned(),
			loader: "fabric".to_owned(),
			mod_id: "sodium".to_owned(),
			from_version: "0.6".to_owned(),
			to_version: "0.7".to_owned(),
			metric: "median_fps".to_owned(),
			pairs,
			ratio,
			solo_pairs,
			solo_ratio: Some(ratio),
			detected_at: Utc::now().into(),
			updated_at: Utc::now().into(),
			notified: false,
			kind: kind.to_owned(),
			bundle: Vec::new(),
			adjusted_ratio: adjusted,
		}
	}

	#[test]
	fn diff_covers_updates_additions_and_removals() {
		let before = mods(&[("sodium", "0.6"), ("old", "1"), ("same", "1")]);
		let after = mods(&[("sodium", "0.7"), ("new", "2"), ("same", "1")]);
		assert_eq!(diff(&before, &after), vec![
			change("new", "", "2"),
			change("old", "1", ""),
			change("sodium", "0.6", "0.7"),
		]);
	}

	#[test]
	fn pairs_days_in_order_on_the_same_setup() {
		let mut elsewhere = row(1, "c", "gpu", 2, 500.0);
		elsewhere.server = "singleplayer".to_owned();
		let rows = [
			row(1, "b", "gpu", 3, 90.0),
			row(1, "a", "gpu", 1, 100.0),
			elsewhere,
			row(1, "c", "other", 2, 500.0),
			row(2, "a", "gpu", 1, 100.0),
		];
		let pairs = consecutive(&rows);
		assert_eq!(pairs.len(), 1);
		assert_eq!((pairs[0].0.pack_hash.as_str(), pairs[0].1.pack_hash.as_str()), ("a", "b"));
	}

	#[test]
	fn transition_keeps_days_and_skips_capped_medians() {
		let changes = diff(&mods(&[("sodium", "0.6")]), &mods(&[("sodium", "0.7")]));
		let mut capped = row(1, "b", "g", 4, 80.0);
		capped.median_fps = None;
		let t = transition(&row(1, "a", "g", 1, 100.0), &capped, &changes).expect("packs differ");
		assert_eq!(t.days, (date(1), date(4)));
		assert_eq!(t.ratios[0], None);
		assert_eq!(t.ratios[1], Some(0.8));
		assert!(transition(&row(1, "a", "g", 1, 100.0), &row(1, "b", "g", 2, 80.0), &[]).is_none());
	}

	#[test]
	fn diffs_are_reused_across_runs() {
		let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
		let sodium = vec![change("sodium", "0.6", "0.7")];
		let mut previous = HashMap::from([(pair("a", "b"), sodium.clone()), (pair("old", "gone"), Vec::new())]);
		let mut diffs = HashMap::from([(pair("c", "d"), Vec::new())]);
		let missing = reuse(&mut previous, &mut diffs, &[pair("a", "b"), pair("c", "d"), pair("b", "e"), pair("b", "e")]);
		assert_eq!(missing, vec![pair("b", "e")]);
		assert_eq!(diffs.get(&pair("a", "b")), Some(&sodium));
		assert!(diffs.contains_key(&pair("c", "d")));
		assert_eq!(previous.keys().collect::<Vec<_>>(), vec![&pair("old", "gone")]);
	}

	#[test]
	fn co_changing_mods_become_one_finding() {
		let essential = change("essential", "1.3.5", "1.3.6");
		let elementa = change("elementa", "", "700");
		let sodium = change("sodium", "0.6", "0.7");
		let transitions = [
			moved(1, vec![elementa.clone(), essential.clone()], 0.8),
			moved(2, vec![elementa.clone(), essential.clone(), sodium.clone()], 0.7),
			moved(3, vec![sodium.clone()], 0.9),
		];
		let found = bundles(&transitions);
		assert_eq!(found, vec![
			(vec![elementa.clone(), essential.clone()], vec![0, 1]),
			(vec![sodium.clone()], vec![1, 2]),
		]);

		let evidence = attribute(&transitions, &found[0].1, &found[0].0);
		let mut all = evidence.all[0].clone();
		all.sort_by(f64::total_cmp);
		assert_eq!(all, vec![0.7, 0.8]);
		assert_eq!(evidence.solo[0], vec![0.8]);

		let split = [
			moved(1, vec![elementa.clone(), essential.clone()], 0.8),
			moved(2, vec![essential.clone()], 0.9),
		];
		assert_eq!(bundles(&split).len(), 2);
	}

	#[test]
	fn mostly_co_changing_mods_become_one_finding() {
		let essential = change("essential", "", "1.5.2");
		let container = change("essential-container", "", "1.0.0");
		let annotations = change("org_jetbrains_annotations", "", "13.0");
		let xaero = change("xaerominimap", "", "26.6.2");
		let transitions: Vec<_> = (0..20)
			.map(|player| {
				let mut changes = vec![essential.clone(), container.clone()];
				if player >= 2 {
					changes.push(annotations.clone());
				}
				if player >= 5 {
					changes.push(xaero.clone());
				}
				moved(player, changes, 0.9)
			})
			.collect();
		let found = bundles(&transitions);
		assert_eq!(found.len(), 2);
		assert_eq!(found[0].0, vec![essential.clone(), container.clone(), annotations.clone()]);
		assert_eq!(found[0].1, (0..20).collect::<Vec<_>>());
		assert_eq!(found[1].0, vec![xaero.clone()]);

		let evidence = attribute(&transitions, &found[0].1, &found[0].0);
		assert_eq!(evidence.all[0].len(), 20);
		assert_eq!(evidence.solo[0].len(), 5);
	}

	#[test]
	fn instance_switches_are_not_transitions() {
		let rows = [
			row(1, "a", "g", 1, 100.0),
			row(1, "b", "g", 2, 100.0),
			row(1, "a", "g", 3, 100.0),
			row(2, "a", "g", 1, 100.0),
			row(2, "b", "g", 2, 100.0),
			row(2, "c", "g", 3, 100.0),
			row(2, "a", "g", 4, 100.0),
			row(3, "a", "g", 1, 100.0),
			row(3, "a", "g", 2, 100.0),
			row(3, "b", "g", 3, 100.0),
		];
		let mut pairs: Vec<_> = consecutive(&rows)
			.into_iter()
			.map(|(a, b)| (a.player_id, a.pack_hash.as_str(), b.pack_hash.as_str()))
			.collect();
		pairs.sort();
		assert_eq!(pairs, vec![(2, "b", "c"), (3, "a", "b")]);
	}

	#[test]
	fn same_day_instance_switches_are_not_transitions() {
		let at = |hour| Utc.with_ymd_and_hms(2026, 11, 1, hour, 0, 0).single().expect("valid date").into();
		let mut a = row(1, "a", "g", 1, 100.0);
		a.last_seen = at(3);
		let mut b = row(1, "b", "g", 1, 100.0);
		(b.first_seen, b.last_seen) = (at(1), at(2));
		let mut updated = row(2, "a", "g", 1, 100.0);
		updated.last_seen = at(1);
		let mut after = row(2, "b", "g", 1, 100.0);
		(after.first_seen, after.last_seen) = (at(2), at(3));
		let rows = [a, b, updated, after];
		let pairs: Vec<_> = consecutive(&rows).into_iter().map(|(a, _)| a.player_id).collect();
		assert_eq!(pairs, vec![2]);
	}

	#[test]
	fn one_player_counts_once_per_bundle() {
		let sodium = change("sodium", "0.6", "0.7");
		let transitions = [0.8, 0.6, 0.7].map(|r| moved(1, vec![sodium.clone()], r));
		let evidence = attribute(&transitions, &[0, 1, 2], &[sodium]);
		assert_eq!(evidence.all[0], vec![0.7]);
		assert_eq!(evidence.solo[0], vec![0.7]);
	}

	#[test]
	fn kind_follows_from_and_to() {
		assert_eq!(change("a", "", "1").kind(), "added");
		assert_eq!(change("a", "1", "").kind(), "removed");
		assert_eq!(change("a", "1", "2").kind(), "update");
		let changes = [change("a", "", "1"), change("b", "1", ""), change("c", "1", "2")];
		assert_eq!(primary(&changes), 2);
		assert_eq!(primary(&changes[..2]), 0);
	}

	#[test]
	fn adjusts_by_unchanged_players() {
		let control = |players, median_players| Control {
			before_day: date(1),
			after_day: date(2),
			players,
			median_players,
			before_median_fps: Some(100.0),
			after_median_fps: Some(90.0),
			before_low1_fps: Some(50.0),
			after_low1_fps: Some(50.0),
			before_low01_fps: Some(30.0),
			after_low01_fps: Some(24.0),
		};
		let enough = control(MIN_CONTROL_PLAYERS, MIN_CONTROL_PLAYERS);
		assert_eq!(enough.ratios(), [Some(0.9), Some(1.0), Some(0.8)]);
		let adjusted = adjust([Some(0.81), Some(0.9), None], enough.ratios());
		assert!((adjusted[0].expect("adjusted") - 0.9).abs() < 1e-9);
		assert_eq!(adjusted[1], Some(0.9));
		assert_eq!(adjusted[2], None);

		let few_medians = control(MIN_CONTROL_PLAYERS, MIN_CONTROL_PLAYERS - 1);
		assert_eq!(few_medians.ratios(), [None, Some(1.0), Some(0.8)]);
		assert_eq!(control(MIN_CONTROL_PLAYERS - 1, 0).ratios(), [None; 3]);
	}

	#[test]
	fn alert_gate() {
		assert!(alerts(&finding("update", 20, 10, 0.9, Some(0.9))));
		assert!(!alerts(&finding("update", 19, 10, 0.9, Some(0.9))));
		assert!(!alerts(&finding("update", 20, 9, 0.9, Some(0.9))));
		assert!(!alerts(&finding("added", 20, 10, 0.9, Some(0.9))));
		assert!(!alerts(&finding("removed", 20, 10, 0.9, Some(0.9))));
		assert!(!alerts(&finding("update", 20, 10, 0.5, Some(0.96))));
		assert!(!alerts(&finding("update", 20, 10, 0.5, None)));
	}

	#[test]
	fn alert_fits_discord_limit() {
		let long = "x".repeat(128);
		let fresh: Vec<_> = (0..15)
			.map(|_| perf_regression::Model {
				mod_id: long.clone(),
				from_version: long.clone(),
				to_version: long.clone(),
				metric: "low01_fps".to_owned(),
				bundle: vec![long.clone(); 5],
				..finding("update", 20, 20, 0.5, Some(0.5))
			})
			.collect();
		let message = alert_message(&fresh);
		assert!(message.chars().count() <= 2000);
		assert!(message.len() <= MAX_ALERT_LEN + 100);
		assert!(message.ends_with("more in /v1/analytics/perf"));
	}


	#[test]
	fn median_of_even_and_odd() {
		assert_eq!(median(&[3.0, 1.0, 2.0]), Some((2.0, 3)));
		assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some((2.5, 4)));
		assert_eq!(median(&[f64::NAN]), None);
	}

	#[test]
	fn only_unknown_day_pairs_are_loaded_again() {
		let (old, known, new) = ((date(1), date(2)), (date(2), date(3)), (date(3), date(4)));
		let mut cached = HashMap::from([(old, None), (known, None)]);
		let missing = missing_controls(&mut cached, &[known, new].into_iter().collect());
		assert_eq!(missing, vec![new]);
		assert_eq!(cached.into_keys().collect::<Vec<_>>(), vec![known]);
	}
}
