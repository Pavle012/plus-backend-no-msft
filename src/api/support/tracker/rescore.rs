use std::{
	collections::{HashMap, HashSet},
	time::Duration
};

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{issue_ai_guesses, issue_overrides, issue_project_reach, prelude::*};
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	Statement,
	Value as SqlValue
};
use serde_json::{Value, json};
use tokio::{select, time::sleep};
use uuid::Uuid;

use super::{
	alerts::{self, Moved, biggest_rise},
	fingerprints,
	reach,
	score::{
		Inputs,
		Kind,
		Provenance,
		Reach,
		Release,
		Scored,
		band_name,
		compute,
		detect_kind,
		detect_regression,
		detect_repro,
		release_window
	},
	settings::{IssueTrackerSettings, ONECLIENT_BUNDLES},
	store::write_event
};
use crate::api::{
	ApiState,
	support::{staff::views::user_names, test_builds::recorded_version}
};

const CHUNK: usize = 200;
const IDLE_WAKE: Duration = Duration::from_secs(30);
const STALE_EVERY: TimeDelta = TimeDelta::hours(1);
const FRESH: TimeDelta = TimeDelta::hours(24);
const SETTLE: Duration = Duration::from_secs(2);

const ISSUES_SQL: &str = concat!(
	"SELECT g.id, g.state, g.labels, g.body, g.issue_type, g.github_created_at, ",
	"g.github_updated_at, g.last_comment_at, g.project_id, p.slug AS project_slug, ",
	"COALESCE(p.mod_ids, '{}') AS mod_ids, s.fields AS support_fields, ",
	"s.fixed_in_version, sc.band AS old_band, sc.score AS old_score, ",
	"sc.breakdown AS old_breakdown, ",
	"g.reactions_up, (sc.issue_id IS NOT NULL) AS scored ",
	"FROM github_issues g LEFT JOIN support_projects p ON p.id = g.project_id ",
	"LEFT JOIN support_issues s ON s.id = g.support_issue_id ",
	"LEFT JOIN issue_scores sc ON sc.issue_id = g.id ",
	"WHERE g.id = ANY($1) AND g.gone_at IS NULL"
);
const TICKETS_SQL: &str = concat!(
	"WITH links AS (SELECT g.id AS issue_id, l.ticket_id, l.created_at AS linked_at ",
	"FROM github_issues g JOIN support_ticket_issues l ON l.issue_id = \
	 g.support_issue_id ",
	"WHERE g.id = ANY($1) ",
	"UNION ALL SELECT g.id, k.id, k.created_at FROM github_issues g ",
	"JOIN github_repos r ON r.id = g.repo_id JOIN support_incidents i ON ",
	incident_url_matches!(),
	" JOIN support_tickets k ON k.incident_id = i.id WHERE g.id = ANY($1)) ",
	"SELECT DISTINCT ON (x.issue_id, x.ticket_id) x.issue_id, x.ticket_id, x.linked_at, ",
	"k.created_at, k.category, k.client_info, k.log_summary, ",
	"(SELECT max(e.created_at) FROM support_events e WHERE e.ticket_id = k.id ",
	"AND e.kind = 'status' AND e.data->>'from' IN ('resolved', 'closed') ",
	"AND e.data->>'to' NOT IN ('resolved', 'closed')) AS reopened_at, ",
	"(SELECT min(e.created_at) FROM support_events e WHERE e.ticket_id = k.id ",
	"AND e.kind = 'incident' AND e.data->>'action' = 'fix_sent' ",
	"AND e.data->>'incident_id' = k.incident_id::text) AS fix_sent_at, ",
	"COALESCE(c.user_id::text, c.id::text) AS person ",
	"FROM links x JOIN support_tickets k ON k.id = x.ticket_id ",
	"LEFT JOIN support_contacts c ON c.id = k.contact_id ",
	"ORDER BY x.issue_id, x.ticket_id, x.linked_at"
);
const INCIDENTS_SQL: &str = concat!(
	"SELECT DISTINCT ON (x.issue_id) x.issue_id, i.id, i.title FROM (",
	incident_issues!(),
	") x JOIN support_incidents i ON i.id = x.incident_id ",
	"WHERE x.issue_id = ANY($1) AND i.status = 'active' ",
	"ORDER BY x.issue_id, i.created_at DESC"
);
const RELEASES_SQL: &str = concat!(
	"SELECT project_id, version, released_at FROM support_release_notes ",
	"WHERE project_id = ANY($1) AND released_at IS NOT NULL AND released_at >= $2"
);
const WATCHES_SQL: &str = concat!(
	"SELECT ticket_id, project_id, version, source::text AS source, fired_at ",
	"FROM support_release_watches ",
	"WHERE ticket_id = ANY($1) AND fired_at IS NOT NULL"
);
const UPSERT_SCORE_SQL: &str = concat!(
	"INSERT INTO issue_scores (issue_id, score, computed_band, band, breakdown, inputs, ",
	"settings_version, computed_at) VALUES ($1, $2, $3, $4, $5, $6, $7, now()) ",
	"ON CONFLICT (issue_id) DO UPDATE SET score = EXCLUDED.score, ",
	"computed_band = EXCLUDED.computed_band, band = EXCLUDED.band, ",
	"breakdown = EXCLUDED.breakdown, inputs = EXCLUDED.inputs, ",
	"settings_version = EXCLUDED.settings_version, computed_at = now()"
);
const FACTS_SQL: &str = concat!(
	"UPDATE github_issues SET kind = $2, last_activity_at = $3, updated_at = now() ",
	"WHERE id = $1 AND (kind <> $2 OR last_activity_at <> $3)"
);
const OPEN_SQL: &str =
	"SELECT id FROM github_issues WHERE state = 'open' AND gone_at IS NULL";
const STALE_SQL: &str = concat!(
	"SELECT EXISTS (SELECT 1 FROM issue_scores sc JOIN github_issues g ON g.id = \
	 sc.issue_id ",
	"WHERE g.state = 'open' AND g.gone_at IS NULL AND sc.settings_version <> $1) AS \
	 stale"
);

#[derive(Debug, Clone, FromQueryResult)]
struct IssueRow {
	id: Uuid,
	state: String,
	labels: Vec<String>,
	body: String,
	issue_type: Option<String>,
	github_created_at: DateTime<FixedOffset>,
	github_updated_at: DateTime<FixedOffset>,
	last_comment_at: Option<DateTime<FixedOffset>>,
	project_id: Option<Uuid>,
	project_slug: Option<String>,
	mod_ids: Vec<String>,
	support_fields: Option<Value>,
	fixed_in_version: Option<String>,
	old_band: Option<i16>,
	old_score: Option<f64>,
	old_breakdown: Option<Value>,
	reactions_up: i32,
	scored: bool
}

#[derive(Debug, Clone, FromQueryResult)]
struct TicketRow {
	issue_id: Uuid,
	ticket_id: Uuid,
	linked_at: DateTime<FixedOffset>,
	created_at: DateTime<FixedOffset>,
	category: Option<String>,
	client_info: Option<Value>,
	log_summary: Option<Value>,
	reopened_at: Option<DateTime<FixedOffset>>,
	fix_sent_at: Option<DateTime<FixedOffset>>,
	person: Option<String>
}

#[derive(Debug, Clone, FromQueryResult)]
struct IncidentRow {
	issue_id: Uuid,
	id: Uuid,
	title: String
}

#[derive(Debug, Clone, FromQueryResult)]
struct ReleaseRow {
	project_id: Uuid,
	version: String,
	released_at: DateTime<FixedOffset>
}

#[derive(Debug, Clone, FromQueryResult)]
struct WatchRow {
	ticket_id: Uuid,
	project_id: Uuid,
	version: Option<String>,
	source: String,
	fired_at: DateTime<FixedOffset>
}

fn statement(sql: &str, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn utc(at: DateTime<FixedOffset>) -> DateTime<Utc> { at.with_timezone(&Utc) }

fn reach_source(source: &str) -> String {
	match source {
		"player_mod" => "Players with the mod, last 30 days",
		"oneclient_active" => "OneClient active users, last 30 days",
		"polyplus_active" => "PolyPlus active users, last 30 days",
		"manual" => "Set on the Scoring page",
		_ => ""
	}
	.to_owned()
}

fn rescorable(row: &IssueRow) -> bool { row.state == "open" || !row.scored }

struct Batch {
	tickets: HashMap<Uuid, Vec<TicketRow>>,
	incidents: HashMap<Uuid, IncidentRow>,
	overrides: HashMap<Uuid, issue_overrides::Model>,
	guesses: HashMap<Uuid, issue_ai_guesses::Model>,
	reach: HashMap<Uuid, issue_project_reach::Model>,
	releases: HashMap<Uuid, Vec<Release>>,
	watches: HashMap<Uuid, Vec<WatchRow>>,
	names: HashMap<i32, String>
}

async fn load(db: &impl ConnectionTrait, rows: &[IssueRow]) -> Result<Batch, DbErr> {
	let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
	let mut tickets: HashMap<Uuid, Vec<TicketRow>> = HashMap::new();
	for ticket in
		TicketRow::find_by_statement(statement(TICKETS_SQL, vec![ids.clone().into()]))
			.all(db)
			.await?
	{
		tickets.entry(ticket.issue_id).or_default().push(ticket);
	}
	let incidents = IncidentRow::find_by_statement(statement(INCIDENTS_SQL, vec![
		ids.clone().into(),
	]))
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.issue_id, row))
	.collect();
	let overrides: HashMap<Uuid, issue_overrides::Model> = IssueOverrides::find()
		.filter(issue_overrides::Column::IssueId.is_in(ids.clone()))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.issue_id, row))
		.collect();
	let guesses = IssueAiGuesses::find()
		.filter(issue_ai_guesses::Column::IssueId.is_in(ids))
		.filter(issue_ai_guesses::Column::Status.eq("ok"))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.issue_id, row))
		.collect();
	let projects: Vec<Uuid> = rows
		.iter()
		.filter_map(|row| row.project_id)
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let reach = IssueProjectReach::find()
		.filter(issue_project_reach::Column::ProjectId.is_in(projects.clone()))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.project_id, row))
		.collect();
	let oldest = rows
		.iter()
		.map(|row| row.github_created_at)
		.min()
		.map_or_else(|| Utc::now().fixed_offset(), |at| at - TimeDelta::days(400));
	let mut releases: HashMap<Uuid, Vec<Release>> = HashMap::new();
	for release in ReleaseRow::find_by_statement(statement(RELEASES_SQL, vec![
		projects.into(),
		oldest.into(),
	]))
	.all(db)
	.await?
	{
		releases
			.entry(release.project_id)
			.or_default()
			.push(Release {
				version: release.version,
				released_at: utc(release.released_at)
			});
	}
	let ticket_ids: Vec<Uuid> = tickets
		.values()
		.flatten()
		.map(|ticket| ticket.ticket_id)
		.collect();
	let mut watches: HashMap<Uuid, Vec<WatchRow>> = HashMap::new();
	if !ticket_ids.is_empty() {
		for watch in
			WatchRow::find_by_statement(statement(WATCHES_SQL, vec![ticket_ids.into()]))
				.all(db)
				.await?
		{
			watches.entry(watch.ticket_id).or_default().push(watch);
		}
	}
	let names = user_names(
		db,
		overrides.values().flat_map(|row| {
			[row.severity_by, row.has_repro_by, row.regression_by]
				.into_iter()
				.flatten()
		})
	)
	.await?;
	Ok(Batch {
		tickets,
		incidents,
		overrides,
		guesses,
		reach,
		releases,
		watches,
		names
	})
}

fn after_fix(
	row: &IssueRow,
	tickets: &[TicketRow],
	watches: &HashMap<Uuid, Vec<WatchRow>>
) -> bool {
	let fixed = row
		.fixed_in_version
		.as_deref()
		.map(str::trim)
		.filter(|version| !version.is_empty());
	let shipped_by = |watch: &WatchRow| match watch.version.as_deref().map_or("", str::trim) {
		"" => watch.source == "issue" && row.project_id == Some(watch.project_id),
		version =>
			fixed.is_some_and(|fixed| version.eq_ignore_ascii_case(fixed))
				&& row.project_id.is_none_or(|project| project == watch.project_id)
	};
	let fired = |ticket: &TicketRow| -> Option<DateTime<Utc>> {
		watches
			.get(&ticket.ticket_id)
			.into_iter()
			.flatten()
			.filter(|watch| shipped_by(watch))
			.map(|watch| utc(watch.fired_at))
			.chain(ticket.fix_sent_at.map(utc))
			.min()
	};
	let Some(shipped) = tickets.iter().filter_map(fired).min() else {
		return false;
	};
	tickets.iter().any(|ticket| {
		utc(ticket.linked_at) > shipped
			|| ticket
				.reopened_at
				.zip(fired(ticket))
				.is_some_and(|(reopened, at)| utc(reopened) > at)
	})
}

fn last_activity(row: &IssueRow, tickets: &[TicketRow]) -> DateTime<Utc> {
	tickets
		.iter()
		.map(|ticket| ticket.created_at)
		.chain(row.last_comment_at)
		.map(utc)
		.fold(utc(row.github_updated_at), Ord::max)
}

fn inputs_for(
	row: &IssueRow,
	batch: &Batch,
	settings: &IssueTrackerSettings,
	now: DateTime<Utc>
) -> Inputs {
	let empty = Vec::new();
	let tickets = batch.tickets.get(&row.id).unwrap_or(&empty);
	let overrides = batch.overrides.get(&row.id);
	let guess = batch.guesses.get(&row.id);
	let name = |by: Option<i32>| by.and_then(|id| batch.names.get(&id).cloned());
	let at = |when: Option<DateTime<FixedOffset>>| when.map(utc);

	let (severity, severity_source) = match (
		overrides.and_then(|item| item.severity.clone()),
		guess.and_then(|item| item.severity.clone())
	) {
		(Some(severity), _) => (
			severity,
			Provenance::by(
				name(overrides.and_then(|item| item.severity_by)),
				at(overrides.and_then(|item| item.severity_at))
			)
		),
		(None, Some(severity)) => (severity, Provenance::of("guess", None)),
		(None, None) => ("unknown".to_owned(), Provenance::none())
	};
	let (data_loss_kinds, data_loss_source) = match (
		overrides.and_then(|item| item.data_loss_kinds.clone()),
		guess
	) {
		(Some(kinds), _) => (
			kinds,
			Provenance::by(
				name(overrides.and_then(|item| item.severity_by)),
				at(overrides.and_then(|item| item.severity_at))
			)
		),
		(None, Some(guess)) =>
			(guess.data_loss_kinds.clone(), Provenance::of("guess", None)),
		(None, None) => (Vec::new(), Provenance::none())
	};

	let crash_tickets = tickets
		.iter()
		.filter(|ticket| ticket.category.as_deref() == Some("crash"))
		.count();
	let (kind, kind_source) = detect_kind(
		&row.labels,
		&row.body,
		row.issue_type.as_deref(),
		i64::try_from(crash_tickets).unwrap_or(i64::MAX),
		i64::try_from(tickets.len()).unwrap_or(i64::MAX),
		&settings.labels
	);

	let people: HashSet<&str> = tickets
		.iter()
		.filter_map(|ticket| ticket.person.as_deref())
		.collect();
	let week = now - TimeDelta::days(7);
	let fortnight = now - TimeDelta::days(14);
	let tickets_7d = tickets
		.iter()
		.filter(|ticket| utc(ticket.created_at) > week)
		.count();
	let tickets_prev_7d = tickets
		.iter()
		.filter(|ticket| {
			let created = utc(ticket.created_at);
			created > fortnight && created <= week
		})
		.count();

	let incident = batch
		.incidents
		.get(&row.id)
		.map(|incident| (incident.id, incident.title.clone()));

	let reach = row
		.project_id
		.map(|project| match batch.reach.get(&project) {
			Some(reach) => Reach {
				players: i64::from(reach.players_30d),
				source: reach_source(&reach.source)
			},
			None => Reach {
				players: 0,
				source: "No player count for this project".to_owned()
			}
		});

	let (has_repro, repro_source) = match overrides.and_then(|item| item.has_repro) {
		Some(value) => (
			value,
			Provenance::by(
				name(overrides.and_then(|item| item.has_repro_by)),
				at(overrides.and_then(|item| item.has_repro_at))
			)
		),
		None => detect_repro(
			&row.labels,
			row.support_fields.as_ref(),
			&row.body,
			&settings.labels
		)
	};

	let (regression, regression_source) = match overrides.and_then(|item| item.regression)
	{
		Some(value) => (
			value,
			Provenance::by(
				name(overrides.and_then(|item| item.regression_by)),
				at(overrides.and_then(|item| item.regression_at))
			)
		),
		None => {
			let bundles = row.project_slug.as_deref() == Some(ONECLIENT_BUNDLES);
			let release = if bundles {
				None
			} else {
				let versions: Vec<Option<String>> = tickets
					.iter()
					.map(|ticket| {
						recorded_version(
							ticket.client_info.as_ref(),
							ticket.log_summary.as_ref(),
							&row.mod_ids
						)
					})
					.collect();
				row.project_id
					.and_then(|project| batch.releases.get(&project))
					.and_then(|releases| {
						release_window(
							utc(row.github_created_at),
							releases,
							settings.regression_window_days,
							&versions
						)
					})
			};
			detect_regression(
				&row.labels,
				release.as_ref(),
				after_fix(row, tickets, &batch.watches),
				&settings.labels
			)
		}
	};

	let last_activity = last_activity(row, tickets);

	Inputs {
		severity,
		severity_source,
		data_loss_kinds,
		data_loss_source,
		kind,
		kind_source,
		players: i64::try_from(people.len()).unwrap_or(i64::MAX),
		tickets_7d: i64::try_from(tickets_7d).unwrap_or(i64::MAX),
		tickets_prev_7d: i64::try_from(tickets_prev_7d).unwrap_or(i64::MAX),
		incident,
		reach,
		upvotes: i64::from(row.reactions_up.max(0)),
		has_repro,
		repro_source,
		regression,
		regression_source,
		age_days: (now - utc(row.github_created_at)).num_days(),
		idle_days: (now - last_activity).num_days()
	}
}

async fn store(
	db: &impl ConnectionTrait,
	row: &IssueRow,
	scored: Scored,
	manual: Option<i16>,
	version: u32
) -> Result<Option<Moved>, DbErr> {
	let band = effective_band(manual, scored.computed_band);
	let breakdown = json!(scored.breakdown);
	let signal = biggest_rise(row.old_breakdown.as_ref(), &breakdown);
	db.execute(statement(UPSERT_SCORE_SQL, vec![
		row.id.into(),
		scored.score.into(),
		scored.computed_band.into(),
		band.into(),
		breakdown.into(),
		scored.inputs.into(),
		i32::try_from(version).unwrap_or(i32::MAX).into(),
	]))
	.await?;
	if let Some(old) = row.old_band
		&& old != band
	{
		write_event(
			db,
			row.id,
			None,
			"band_changed",
			json!({
				"from": band_name(old),
				"to": band_name(band),
				"score": scored.score
			})
		)
		.await?;
	}
	if row.old_band == Some(band) {
		return Ok(None);
	}
	Ok(Some(Moved {
		issue_id: row.id,
		from: row.old_band,
		to: band,
		score: scored.score,
		previous_score: row.old_score,
		signal,
		set_by: None
	}))
}

async fn store_fingerprints(
	db: &impl ConnectionTrait,
	row: &IssueRow,
	tickets: &[TicketRow],
	packages: &[String]
) -> Result<(), DbErr> {
	let linked = fingerprints::of_tickets(tickets.iter().map(|ticket| ticket.log_summary.as_ref()));
	let pasted = fingerprints::of_body(&row.body, packages);
	fingerprints::sync(db, row.id, &linked, &pasted).await
}

pub(super) fn effective_band(manual: Option<i16>, computed: i16) -> i16 {
	manual
		.filter(|band| (0..=3).contains(band))
		.unwrap_or(computed)
}

async fn store_facts(
	db: &impl ConnectionTrait,
	row: &IssueRow,
	kind: Kind,
	active: DateTime<Utc>
) -> Result<(), DbErr> {
	db.execute(statement(FACTS_SQL, vec![
		row.id.into(),
		kind.as_str().into(),
		active.fixed_offset().into(),
	]))
	.await?;
	Ok(())
}

#[derive(Debug, Default)]
struct Outcome {
	done: usize,
	moves: Vec<(Moved, bool)>
}

pub(super) async fn rescore(state: &ApiState, ids: &[Uuid]) -> Result<usize, DbErr> {
	let mut outcome = Outcome::default();
	let ran = run(state, ids, &mut outcome).await;
	alerts::band_moved(state, outcome.moves).await;
	ran.map(|()| outcome.done)
}

async fn run(state: &ApiState, ids: &[Uuid], outcome: &mut Outcome) -> Result<(), DbErr> {
	let settings = state.settings.get().issue_tracker.clone();
	let packages = state.settings.get().support.crash_packages.clone();
	let db = &state.database;
	let runtime = state.support_runtime.tracker();
	let forced = runtime.forced();
	for chunk in ids.chunks(CHUNK) {
		let rows: Vec<IssueRow> =
			IssueRow::find_by_statement(statement(ISSUES_SQL, vec![
				chunk.to_vec().into(),
			]))
			.all(db)
			.await?
			.into_iter()
			.filter(|row| rescorable(row) || forced.contains(&row.id))
			.collect();
		if rows.is_empty() {
			continue;
		}
		let batch = load(db, &rows).await?;
		let now = Utc::now();
		for row in &rows {
			let inputs = inputs_for(row, &batch, &settings, now);
			let scored = compute(&inputs, &settings);
			let tickets = batch.tickets.get(&row.id).map_or(&[][..], Vec::as_slice);
			store_facts(db, row, inputs.kind, last_activity(row, tickets)).await?;
			store_fingerprints(db, row, tickets, &packages).await?;
			let manual = batch
				.overrides
				.get(&row.id)
				.and_then(|item| item.manual_band);
			if let Some(moved) = store(db, row, scored, manual, settings.version).await?
				&& row.state == "open"
			{
				let fresh = now - utc(row.github_created_at) < FRESH;
				outcome.moves.push((moved, fresh));
			}
			if forced.contains(&row.id) {
				runtime.unforce(row.id);
			}
			outcome.done += 1;
		}
	}
	Ok(())
}

async fn open_ids(state: &ApiState) -> Result<Vec<Uuid>, DbErr> {
	let mut ids: HashSet<Uuid> = state
		.database
		.query_all(statement(OPEN_SQL, Vec::new()))
		.await?
		.iter()
		.filter_map(|row| row.try_get("", "id").ok())
		.collect();
	ids.extend(state.support_runtime.tracker().forced());
	Ok(ids.into_iter().collect())
}

pub(super) async fn rescore_open(state: &ApiState) -> Result<usize, DbErr> {
	let ids = open_ids(state).await?;
	rescore(state, &ids).await
}

async fn rescore_for_settings(state: &ApiState) -> Result<(), DbErr> {
	let ids = open_ids(state).await?;
	let mut outcome = Outcome::default();
	let ran = run(state, &ids, &mut outcome).await;
	let entered = outcome
		.moves
		.iter()
		.filter(|(moved, _)| moved.to == 0 && moved.from.is_some_and(|from| from != 0))
		.count();
	let alerted = alerts::scoring_changed(state, entered).await;
	ran.and(alerted)
}

async fn scored_on_old_settings(state: &ApiState, version: u32) -> bool {
	let found = state
		.database
		.query_one(statement(STALE_SQL, vec![i64::from(version).into()]))
		.await;
	match found {
		Ok(row) => row
			.and_then(|row| row.try_get::<bool>("", "stale").ok())
			.unwrap_or(false),
		Err(error) => {
			tracing::warn!(%error, "couldn't check for scores on old settings");
			false
		}
	}
}

pub(super) fn spawn_scorer(state: ApiState) {
	tokio::spawn(async move {
		let runtime = state.support_runtime.tracker();
		let mut version = None;
		let mut stale_checked: Option<DateTime<Utc>> = None;
		loop {
			select! {
				() = runtime.woken() => {}
				() = sleep(IDLE_WAKE) => {}
			}
			sleep(SETTLE).await;
			let current = state.settings.get().issue_tracker.version;
			let changed = match version {
				Some(seen) => seen != current,
				None => scored_on_old_settings(&state, current).await
			};
			if changed {
				if let Err(error) = reach::refresh(&state).await {
					tracing::warn!(%error, "couldn't refresh project reach");
				}
				runtime.take_dirty();
				if let Err(error) = rescore_for_settings(&state).await {
					tracing::warn!(%error, "couldn't rescore open issues after a settings change");
				}
			}
			version = Some(current);
			let now = Utc::now();
			if stale_checked.is_none_or(|at| now - at >= STALE_EVERY) {
				stale_checked = Some(now);
				if let Err(error) = alerts::stale_p0(&state).await {
					tracing::warn!(%error, "couldn't check for stale P0 issues");
				}
			}
			let dirty = runtime.take_dirty();
			if dirty.is_empty() {
				continue;
			}
			if let Err(error) = rescore(&state, &dirty).await {
				tracing::warn!(%error, "couldn't rescore issues");
				runtime.mark_dirty(dirty);
				sleep(IDLE_WAKE).await;
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use chrono::{TimeDelta, Utc};
	use uuid::Uuid;

	use super::{IssueRow, TicketRow, WatchRow, after_fix, rescorable};

	fn issue(state: &str, scored: bool) -> IssueRow {
		let now = Utc::now().fixed_offset();
		IssueRow {
			id: Uuid::nil(),
			state: state.to_owned(),
			labels: Vec::new(),
			body: String::new(),
			issue_type: None,
			github_created_at: now,
			github_updated_at: now,
			last_comment_at: None,
			project_id: None,
			project_slug: None,
			mod_ids: Vec::new(),
			support_fields: None,
			fixed_in_version: Some("1.5.1".to_owned()),
			old_band: None,
			old_score: None,
			old_breakdown: None,
			reactions_up: 0,
			scored
		}
	}

	fn ticket(
		id: Uuid,
		linked_days_ago: i64,
		reopened_days_ago: Option<i64>
	) -> TicketRow {
		let now = Utc::now().fixed_offset();
		TicketRow {
			issue_id: Uuid::nil(),
			ticket_id: id,
			linked_at: now - TimeDelta::days(linked_days_ago),
			created_at: now - TimeDelta::days(linked_days_ago),
			category: None,
			client_info: None,
			log_summary: None,
			reopened_at: reopened_days_ago.map(|days| now - TimeDelta::days(days)),
			fix_sent_at: None,
			person: None
		}
	}

	#[test]
	fn closed_issues_keep_their_score() {
		assert!(rescorable(&issue("open", true)));
		assert!(!rescorable(&issue("closed", true)));
		assert!(rescorable(&issue("closed", false)));
	}

	#[test]
	fn reports_after_a_shipped_fix_count_as_a_regression() {
		let fixed = Uuid::now_v7();
		let watched = vec![WatchRow {
			ticket_id: fixed,
			project_id: Uuid::nil(),
			version: Some("1.5.1".to_owned()),
			source: "issue".to_owned(),
			fired_at: (Utc::now() - TimeDelta::days(5)).fixed_offset()
		}];
		let watches = HashMap::from([(fixed, watched)]);
		let row = issue("open", true);
		let quiet = vec![ticket(fixed, 10, Some(7))];
		assert!(!after_fix(&row, &quiet, &watches));
		let reopened = vec![ticket(fixed, 10, Some(1))];
		assert!(after_fix(&row, &reopened, &watches));
		let relinked = vec![
			ticket(fixed, 10, None),
			ticket(Uuid::now_v7(), 2, None),
		];
		assert!(after_fix(&row, &relinked, &watches));
		let unshipped = HashMap::new();
		assert!(!after_fix(&row, &reopened, &unshipped));
	}
}
