mod bundled;
mod deliver;
mod notes;
mod sources;

use std::{
	collections::{HashMap, HashSet},
	mem,
	time::Duration
};

use chrono::{DateTime, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportIncidentStatus,
		SupportResolution,
		SupportTicketStatus,
		SupportWatchSource
	},
	support_alerts,
	support_events,
	support_incidents,
	support_issues,
	support_needs_you,
	support_projects,
	support_release_watches,
	support_test_builds,
	support_ticket_issues,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	Statement,
	TransactionTrait,
	prelude::DateTimeWithTimeZone,
	sea_query::{Expr, LockBehavior, LockType, SimpleExpr}
};
use serde::Serialize;
use serde_json::json;
use tokio::{task::JoinHandle, time::MissedTickBehavior};
use uuid::Uuid;

pub(in crate::api) use self::deliver::{
	Delivered,
	after_deliver,
	deliver,
	deliver_any_age
};
use self::{
	bundled::BundleRefs,
	notes::Release,
	sources::{BundleIndex, Facts, ModrinthVersion, Sources, modrinth_out}
};
use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::tracked,
			alerts::{self, RELEASE_CHECKS_FAILING},
			contacts,
			copy,
			events,
			guardrails,
			incidents,
			settings::SupportSettings,
			snooze::{self, SnoozeRelease},
			staff::views::open_json,
			test_builds,
			tickets,
			versions::at_least
		}
	},
	utils::encryption::MessageCipher
};

const TICK: Duration = Duration::from_secs(60);
const CHECK_EVERY: u64 = 30;
const INCIDENT_EVERY: u64 = 15;
const MAX_VERSION_CHARS: usize = 64;
const MAX_MOD_ID_CHARS: usize = 64;
pub(in crate::api) const MAX_WATCH_MESSAGE_CHARS: usize = 1000;
pub(in crate::api) const WATCH_EVENT: &str = "release_watch";

pub(in crate::api) const SOURCE_MODRINTH: &str = "modrinth";
pub(in crate::api) const SOURCE_GITHUB: &str = "github_releases";
pub(in crate::api) const SOURCE_SELF: &str = "self";
pub(in crate::api) const SOURCE_NONE: &str = "none";
pub(in crate::api) const SOURCE_BUNDLES: &str = "oneclient_bundles";
const STATE_OK: &str = "ok";
const STATE_FAILED: &str = "failed";
const RECORD_CHECK_SQL: &str =
	"INSERT INTO support_release_checks (project_id, source, latest, error, state, \
	 failures, checked_at) VALUES ($1, $2, $3, $4, $5, CASE WHEN $5 = 'failed' THEN 1 \
	 ELSE 0 END, now()) ON CONFLICT (project_id) DO UPDATE SET source = \
	 EXCLUDED.source, latest = COALESCE(EXCLUDED.latest, support_release_checks.latest), \
	 error = EXCLUDED.error, state = EXCLUDED.state, failures = CASE WHEN \
	 EXCLUDED.state = 'failed' THEN support_release_checks.failures + 1 ELSE 0 END, \
	 checked_at = EXCLUDED.checked_at RETURNING failures";
const CHECK_STATUS_SQL: &str =
	"SELECT project_id, source, latest, error, state, failures, checked_at FROM \
	 support_release_checks WHERE project_id = ANY($1)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum CheckState {
	Ok,
	Failed
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct CheckStatus {
	pub(in crate::api) source: String,
	pub(in crate::api) latest: Option<String>,
	pub(in crate::api) error: Option<String>,
	pub(in crate::api) state: CheckState,
	pub(in crate::api) checked_at: DateTime<Utc>,
	#[serde(skip)]
	pub(in crate::api) failures: u32
}

#[derive(Debug, FromQueryResult)]
struct CheckRow {
	project_id: Uuid,
	source: String,
	latest: Option<String>,
	error: Option<String>,
	state: String,
	failures: i32,
	checked_at: DateTimeWithTimeZone
}

#[derive(Debug, FromQueryResult)]
struct FailureCount {
	failures: i32
}

pub(in crate::api) async fn check_statuses(
	db: &impl ConnectionTrait,
	project_ids: Vec<Uuid>
) -> Result<HashMap<Uuid, CheckStatus>, DbErr> {
	if project_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let rows = CheckRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		CHECK_STATUS_SQL,
		[project_ids.into()]
	))
	.all(db)
	.await?;
	Ok(rows
		.into_iter()
		.map(|row| {
			(row.project_id, CheckStatus {
				source: row.source,
				latest: row.latest,
				error: row.error,
				state: if row.state == STATE_FAILED {
					CheckState::Failed
				} else {
					CheckState::Ok
				},
				checked_at: row.checked_at.with_timezone(&Utc),
				failures: u32::try_from(row.failures).unwrap_or(0)
			})
		})
		.collect())
}

async fn record_check(
	db: &impl ConnectionTrait,
	project: &support_projects::Model,
	outcome: Result<Option<String>, &str>
) -> Result<u32, DbErr> {
	let (latest, error, state) = match outcome {
		Ok(latest) => (latest, None, STATE_OK),
		Err(error) => (None, Some(error.to_owned()), STATE_FAILED)
	};
	let row = FailureCount::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		RECORD_CHECK_SQL,
		[
			project.id.into(),
			project.release_source.clone().into(),
			latest.into(),
			error.into(),
			state.into()
		]
	))
	.one(db)
	.await?;
	Ok(row.map_or(0, |row| u32::try_from(row.failures).unwrap_or(0)))
}

fn latest_of(availability: &Availability) -> Option<String> {
	match availability {
		Availability::Modrinth(versions) =>
			versions
				.iter()
				.fold(None, |best: Option<&str>, version| match best {
					Some(best) if !at_least(&version.version_number, best) => Some(best),
					_ => Some(version.version_number.as_str())
				}),
		Availability::GitHub(tags) =>
			tags.iter()
				.fold(None, |best: Option<&str>, tag| match best {
					Some(best) if !at_least(tag, best) => Some(best),
					_ => Some(tag.as_str())
				}),
		Availability::Backend(version) => version.as_deref(),
		Availability::Bundles | Availability::Never => None
	}
	.map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api) struct Published {
	pub(in crate::api) version: String,
	pub(in crate::api) at: DateTime<Utc>
}

pub(in crate::api) async fn published(
	state: &ApiState,
	project: &support_projects::Model
) -> Result<Vec<Published>, String> {
	let sources = Sources::default();
	let dated: Vec<(String, Option<DateTime<Utc>>)> =
		match project.release_source.as_str() {
			SOURCE_MODRINTH => sources
				.modrinth(&state.client, project.release_ref.as_deref())
				.await
				.map_err(|error| error.to_string())?
				.into_iter()
				.map(|version| (version.version_number, version.date_published))
				.collect(),
			SOURCE_GITHUB => sources
				.github_dated(
					&state.client,
					state.support_runtime.github(),
					project.release_ref.as_deref()
				)
				.await
				.map_err(|error| error.to_string())?,
			_ => Vec::new()
		};
	Ok(dated
		.into_iter()
		.filter_map(|(version, at)| at.map(|at| Published { version, at }))
		.collect())
}

pub(in crate::api) struct Target {
	pub(in crate::api) project: support_projects::Model,
	pub(in crate::api) mod_id: Option<String>,
	pub(in crate::api) version: String
}

pub(in crate::api) async fn target(
	db: &impl ConnectionTrait,
	project_id: Uuid,
	mod_id: Option<String>,
	version: &str
) -> SupportResult<Target> {
	let version = version.trim();
	if version.is_empty() || version.chars().count() > MAX_VERSION_CHARS {
		return Err(SupportError::invalid(
			"version is required and can be at most 64 characters"
		));
	}
	let project = SupportProjects::find_by_id(project_id)
		.one(db)
		.await?
		.filter(|project| !project.archived)
		.ok_or_else(|| SupportError::invalid("That project doesn't exist"))?;
	let mod_id = mod_id
		.map(|id| id.trim().to_owned())
		.filter(|id| !id.is_empty());
	let bundles = project.release_source == SOURCE_BUNDLES;
	let mod_id = match (bundles, mod_id) {
		(true, None) =>
			return Err(SupportError::invalid(
				"mod_id is required for the OneClient bundles project"
			)),
		(true, Some(id)) if id.chars().count() > MAX_MOD_ID_CHARS =>
			return Err(SupportError::invalid("mod_id can be at most 64 characters")),
		(true, Some(id)) => Some(id),
		(false, _) => None
	};
	Ok(Target {
		project,
		mod_id,
		version: version.to_owned()
	})
}

pub(in crate::api) fn default_message(
	project: &support_projects::Model,
	version: &str
) -> String {
	match project.release_source.as_str() {
		SOURCE_MODRINTH => copy::release_modrinth(&project.name, version),
		SOURCE_BUNDLES => copy::RELEASE_BUNDLES.to_owned(),
		SOURCE_GITHUB => copy::release_github(version),
		SOURCE_SELF => copy::RELEASE_SELF.to_owned(),
		_ => copy::RELEASE_NONE.to_owned()
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct WatchView {
	id: Uuid,
	ticket_id: Uuid,
	project_id: Uuid,
	mod_id: Option<String>,
	version: String,
	message: Option<String>,
	source: SupportWatchSource,
	test_build_id: Option<Uuid>,
	created_at: DateTimeWithTimeZone,
	fired_at: Option<DateTimeWithTimeZone>
}

impl From<support_release_watches::Model> for WatchView {
	fn from(watch: support_release_watches::Model) -> Self {
		Self {
			id: watch.id,
			ticket_id: watch.ticket_id,
			project_id: watch.project_id,
			mod_id: watch.mod_id,
			version: watch.version,
			message: watch.message,
			source: watch.source,
			test_build_id: watch.test_build_id,
			created_at: watch.created_at,
			fired_at: watch.fired_at
		}
	}
}

pub(in crate::api) fn clean_message(
	message: Option<String>
) -> SupportResult<Option<String>> {
	let message = message
		.map(|message| message.trim().to_owned())
		.filter(|message| !message.is_empty());
	if message
		.as_ref()
		.is_some_and(|message| message.chars().count() > MAX_WATCH_MESSAGE_CHARS)
	{
		return Err(SupportError::unprocessable(
			"too_long",
			"message can be at most 1,000 characters"
		));
	}
	Ok(message)
}

pub(in crate::api) struct NewWatch {
	pub(in crate::api) target: Target,
	pub(in crate::api) message: Option<String>,
	pub(in crate::api) source: SupportWatchSource,
	pub(in crate::api) actor: Option<i32>,
	pub(in crate::api) agent_run_id: Option<Uuid>,
	pub(in crate::api) test_build_id: Option<Uuid>
}

pub(in crate::api) async fn add_watch(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	watch: NewWatch
) -> Result<support_release_watches::Model, DbErr> {
	let added = support_release_watches::ActiveModel {
		id: Set(Uuid::now_v7()),
		ticket_id: Set(ticket.id),
		project_id: Set(watch.target.project.id),
		mod_id: Set(watch.target.mod_id),
		version: Set(watch.target.version),
		message: Set(watch.message),
		source: Set(watch.source),
		test_build_id: Set(watch.test_build_id),
		issue_id: Set(None),
		created_at: Set(Utc::now().fixed_offset()),
		fired_at: Set(None)
	}
	.insert(db)
	.await?;
	events::write(
		db,
		ticket.id,
		watch.actor,
		WATCH_EVENT,
		json!({
			"action": "added",
			"watch_id": added.id,
			"project_id": added.project_id,
			"mod_id": added.mod_id,
			"version": added.version,
			"source": added.source,
			"test_build_id": added.test_build_id,
			"agent_run_id": watch.agent_run_id,
		})
	)
	.await?;
	Ok(added)
}

pub(in crate::api) async fn remove_watch(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	watch_id: Uuid,
	actor: Option<i32>,
	agent_run_id: Option<Uuid>
) -> SupportResult<()> {
	let watch = SupportReleaseWatches::find_by_id(watch_id)
		.filter(support_release_watches::Column::TicketId.eq(ticket.id))
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if watch.fired_at.is_some() {
		return Err(SupportError::conflict(
			"fired",
			"This release watch has already fired"
		));
	}
	SupportReleaseWatches::delete_by_id(watch.id)
		.exec(db)
		.await?;
	events::write(
		db,
		ticket.id,
		actor,
		WATCH_EVENT,
		json!({
			"action": "removed",
			"watch_id": watch.id,
			"project_id": watch.project_id,
			"version": watch.version,
			"agent_run_id": agent_run_id,
		})
	)
	.await?;
	Ok(())
}

pub(in crate::api) async fn watches_of(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Vec<WatchView>, DbErr> {
	Ok(SupportReleaseWatches::find()
		.filter(support_release_watches::Column::TicketId.eq(ticket_id))
		.order_by_asc(support_release_watches::Column::CreatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(WatchView::from)
		.collect())
}

#[derive(Debug, Default, Clone, Copy, Serialize, JsonSchema)]
pub(in crate::api) struct Fired {
	pub(in crate::api) watches: u32,
	pub(in crate::api) snoozes: u32,
	pub(in crate::api) incident_tickets: u32
}

struct Pending {
	watches: Vec<support_release_watches::Model>,
	snoozes: Vec<(support_tickets::Model, SnoozeRelease)>,
	tracked: Vec<(support_tickets::Model, i64, SnoozeRelease)>,
	incidents: Vec<(support_incidents::Model, Vec<support_tickets::Model>)>,
	tickets: HashMap<Uuid, support_tickets::Model>
}

pub(in crate::api) fn fix_sent_filter(incident_id: Uuid) -> SimpleExpr {
	Expr::cust_with_values(
		"NOT EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = \
		 support_tickets.id AND e.kind = 'incident' AND e.data->>'action' = 'fix_sent' \
		 AND e.data->>'incident_id' = $1)",
		[incident_id.to_string()]
	)
}

async fn pending(
	db: &impl ConnectionTrait,
	project: &support_projects::Model
) -> Result<Pending, DbErr> {
	let watches = SupportReleaseWatches::find()
		.filter(support_release_watches::Column::ProjectId.eq(project.id))
		.filter(support_release_watches::Column::FiredAt.is_null())
		.all(db)
		.await?;
	let snoozed = SupportTickets::find()
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(Expr::cust_with_values(
			"support_tickets.snooze_release->>'project_id' = $1",
			[project.id.to_string()]
		))
		.all(db)
		.await?;
	let snoozes = snoozed
		.into_iter()
		.filter_map(|ticket| SnoozeRelease::of(&ticket).map(|release| (ticket, release)))
		.collect();
	let waits = tracked::release_waits(db, project.id, None).await?;
	let waiting: HashMap<Uuid, support_tickets::Model> = SupportTickets::find()
		.filter(
			support_tickets::Column::Id.is_in(
				waits
					.iter()
					.map(|(_, ticket_id, _)| *ticket_id)
					.collect::<HashSet<_>>()
			)
		)
		.all(db)
		.await?
		.into_iter()
		.map(|ticket| (ticket.id, ticket))
		.collect();
	let tracked = waits
		.into_iter()
		.filter_map(|(id, ticket_id, release)| {
			waiting
				.get(&ticket_id)
				.map(|ticket| (ticket.clone(), id, release))
		})
		.collect();
	let fixed = SupportIncidents::find()
		.filter(support_incidents::Column::ProjectId.eq(project.id))
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Fixed))
		.filter(support_incidents::Column::FixedInVersion.is_not_null())
		.all(db)
		.await?;
	let mut incidents = Vec::new();
	for incident in fixed {
		let attached = SupportTickets::find()
			.filter(support_tickets::Column::IncidentId.eq(incident.id))
			.filter(fix_sent_filter(incident.id))
			.all(db)
			.await?;
		if !attached.is_empty() {
			incidents.push((incident, attached));
		}
	}
	let ids: Vec<Uuid> = watches
		.iter()
		.map(|watch| watch.ticket_id)
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let tickets = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.map(|ticket| (ticket.id, ticket))
		.collect();
	Ok(Pending {
		watches,
		snoozes,
		tracked,
		incidents,
		tickets
	})
}

enum Availability {
	Modrinth(Vec<ModrinthVersion>),
	GitHub(Vec<String>),
	Backend(Option<String>),
	Bundles,
	Never
}

struct Check<'a> {
	project: &'a support_projects::Model,
	availability: Availability,
	bundles: Option<&'a BundleIndex>,
	mod_refs: &'a HashMap<String, Vec<String>>,
	bundle_refs: &'a BundleRefs
}

impl Check<'_> {
	fn reached(&self, facts: &Facts, mod_id: Option<&str>, version: &str) -> bool {
		if bundled_ticket(self.project, facts)
			&& let Some(reference) = self.project.release_ref.as_deref()
		{
			return self
				.bundles
				.is_some_and(|index| index.has(facts, reference, version));
		}
		match &self.availability {
			Availability::Modrinth(versions) => modrinth_out(versions, facts, version),
			Availability::GitHub(tags) => tags.iter().any(|tag| at_least(tag, version)),
			Availability::Backend(current) => current
				.as_deref()
				.is_some_and(|current| at_least(current, version)),
			Availability::Bundles => match (self.bundles, mod_id) {
				(Some(index), Some(mod_id)) => {
					let key = mod_id.to_lowercase();
					// Feed builds decide once one fits the ticket; otherwise fall back
					// to the lookup by id.
					if let Some(bundled) = self.bundle_refs.get(&key)
						&& let Some(reached) =
							bundled::reached(bundled, index, facts, version)
					{
						return reached;
					}
					let mut candidates = vec![mod_id.to_owned()];
					if let Some(refs) = self.mod_refs.get(&key) {
						candidates.extend(refs.iter().cloned());
					}
					candidates
						.iter()
						.any(|candidate| index.has(facts, candidate, version))
				}
				_ => false
			},
			Availability::Never => false
		}
	}
}

fn bundled_ticket(project: &support_projects::Model, facts: &Facts) -> bool {
	project.release_source != SOURCE_BUNDLES
		&& project.in_oneclient_bundles
		&& facts.bundle
}

fn facts_of(state: &ApiState, ticket: &support_tickets::Model) -> Facts {
	let Ok(cipher) = state.support_runtime.cipher() else {
		return Facts::default();
	};
	let info = open_json(cipher, ticket.client_info.clone()).ok().flatten();
	let summary = open_json(cipher, ticket.log_summary.clone()).ok().flatten();
	Facts::of(info.as_ref(), summary.as_ref())
}

#[derive(Default)]
struct Checker {
	sources: Sources,
	bundles: Option<Result<BundleIndex, String>>,
	notes: Vec<(support_projects::Model, Vec<Release>)>,
	notes_task: Option<JoinHandle<()>>
}

pub(in crate::api) fn spawn_release_checks(state: ApiState) {
	tokio::spawn(async move {
		let mut checker = Checker::default();
		let mut interval = tokio::time::interval(TICK);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		let mut ticks: u64 = 0;
		loop {
			interval.tick().await;
			if state.support_runtime.cipher().is_ok() {
				if let Err(error) = snooze::sweep(&state).await {
					tracing::warn!(error = %error, "the snooze sweep failed");
				}
				if ticks.is_multiple_of(INCIDENT_EVERY) {
					incidents::sweep(&state).await;
				}
				if ticks.is_multiple_of(CHECK_EVERY) {
					check_all(&state, &mut checker).await;
				}
			}
			ticks = ticks.wrapping_add(1);
		}
	});
}

pub(in crate::api) fn kick(state: &ApiState, project_id: Uuid) {
	let state = state.clone();
	tokio::spawn(async move {
		let mut checker = Checker::default();
		let project = match SupportProjects::find_by_id(project_id)
			.one(&state.database)
			.await
		{
			Ok(Some(project)) if project.release_source == SOURCE_SELF => project,
			Ok(_) => return,
			Err(error) => {
				tracing::warn!(error = %error, "couldn't load a project for a release check");
				return;
			}
		};
		let refs = HashMap::new();
		let bundle_refs = BundleRefs::new();
		if let Err(error) =
			check_project(&state, &mut checker, &project, &refs, &bundle_refs).await
		{
			tracing::warn!(error = %error, "a release check failed");
		}
		collect_notes(&state, &mut checker);
	});
}

fn collect_notes(state: &ApiState, checker: &mut Checker) {
	let batch = mem::take(&mut checker.notes);
	if batch.is_empty()
		|| checker
			.notes_task
			.as_ref()
			.is_some_and(|task| !task.is_finished())
	{
		return;
	}
	let state = state.clone();
	checker.notes_task = Some(tokio::spawn(async move {
		for (project, releases) in batch {
			notes::collect(&state, &project, releases).await;
		}
	}));
}

fn mod_refs(projects: &[support_projects::Model]) -> HashMap<String, Vec<String>> {
	let mut refs: HashMap<String, Vec<String>> = HashMap::new();
	for project in projects {
		let Some(reference) = project
			.release_ref
			.as_deref()
			.filter(|reference| !reference.is_empty())
		else {
			continue;
		};
		if project.release_source != SOURCE_MODRINTH && !project.in_oneclient_bundles {
			continue;
		}
		for mod_id in &project.mod_ids {
			refs.entry(mod_id.to_lowercase())
				.or_default()
				.push(reference.to_owned());
		}
	}
	refs
}

async fn check_all(state: &ApiState, checker: &mut Checker) {
	checker.bundles = None;
	let projects = match SupportProjects::find()
		.filter(support_projects::Column::Archived.eq(false))
		.all(&state.database)
		.await
	{
		Ok(projects) => projects,
		Err(error) => {
			tracing::warn!(error = %error, "couldn't load projects for the release check");
			return;
		}
	};
	let refs = mod_refs(&projects);
	let bundle_refs = match checker.sources.bundled_mods(&state.client).await {
		Ok(feed) => {
			if let Err(error) = bundled::sync(state, &feed).await {
				tracing::warn!(error = %error, "couldn't sync the bundled mod IDs");
			}
			bundled::refs(&feed)
		}
		Err(error) => {
			tracing::warn!(error = %error, "couldn't fetch the bundled mod list");
			BundleRefs::new()
		}
	};
	for project in &projects {
		if let Err(error) =
			check_project(state, checker, project, &refs, &bundle_refs).await
		{
			tracing::warn!(project = %project.slug, error = %error, "a release check failed");
		}
	}
	collect_notes(state, checker);
}

async fn bundle_index<'a>(
	state: &ApiState,
	checker: &'a mut Checker
) -> Result<&'a BundleIndex, String> {
	if checker.bundles.is_none() {
		let fetched = checker
			.sources
			.bundles(&state.client)
			.await
			.map_err(|error| error.to_string());
		checker.bundles = Some(fetched);
	}
	match &checker.bundles {
		Some(Ok(index)) => Ok(index),
		Some(Err(error)) => Err(error.clone()),
		None => Err("bundles weren't fetched".to_owned())
	}
}

async fn check_project(
	state: &ApiState,
	checker: &mut Checker,
	project: &support_projects::Model,
	refs: &HashMap<String, Vec<String>>,
	bundle_refs: &BundleRefs
) -> SupportResult<()> {
	let source = project.release_source.as_str();
	if source == SOURCE_NONE {
		return Ok(());
	}
	let pending = pending(&state.database, project).await?;
	let mut facts: HashMap<Uuid, Facts> = HashMap::new();
	for ticket in pending
		.tickets
		.values()
		.chain(pending.snoozes.iter().map(|(ticket, _)| ticket))
		.chain(pending.tracked.iter().map(|(ticket, ..)| ticket))
		.chain(pending.incidents.iter().flat_map(|(_, tickets)| tickets))
	{
		facts.insert(ticket.id, facts_of(state, ticket));
	}
	let (availability, releases) = match fetch(state, checker, project).await {
		Ok(fetched) => fetched,
		Err(error) => {
			failed(state, project, &error).await;
			return Ok(());
		}
	};
	let needs_bundles = source == SOURCE_BUNDLES
		|| (project.in_oneclient_bundles && facts.values().any(|facts| facts.bundle));
	let bundles = if needs_bundles {
		match bundle_index(state, checker).await {
			Ok(_) => true,
			Err(error) => {
				failed(state, project, &error).await;
				if source == SOURCE_BUNDLES {
					return Ok(());
				}
				false
			}
		}
	} else {
		false
	};
	if bundles || !needs_bundles {
		succeeded(state, project, latest_of(&availability)).await;
	}
	let index = if bundles {
		match &checker.bundles {
			Some(Ok(index)) => Some(index),
			_ => None
		}
	} else {
		None
	};
	let check = Check {
		project,
		availability,
		bundles: index,
		mod_refs: refs,
		bundle_refs
	};
	let none = Facts::default();
	for watch in &pending.watches {
		let ticket_facts = facts.get(&watch.ticket_id).unwrap_or(&none);
		if check.reached(ticket_facts, watch.mod_id.as_deref(), &watch.version)
			&& let Err(error) = fire_watch(state, watch.id).await
		{
			tracing::warn!(watch = %watch.id, error = %error, "a release watch failed to fire");
		}
	}
	for (ticket, release) in &pending.snoozes {
		let ticket_facts = facts.get(&ticket.id).unwrap_or(&none);
		if check.reached(ticket_facts, release.mod_id.as_deref(), &release.version)
			&& let Err(error) =
				fire_snooze(state, ticket.id, release, snooze::ENDED_BY_RELEASE).await
		{
			tracing::warn!(ticket = %ticket.id, error = %error, "a release snooze failed to end");
		}
	}
	for (ticket, id, release) in &pending.tracked {
		let ticket_facts = facts.get(&ticket.id).unwrap_or(&none);
		if check.reached(ticket_facts, release.mod_id.as_deref(), &release.version)
			&& let Err(error) =
				fire_tracked(state, ticket.id, *id, release, None, snooze::ENDED_BY_RELEASE)
					.await
		{
			tracing::warn!(ticket = %ticket.id, error = %error, "a tracked issue's release wait failed to end");
		}
	}
	for (incident, attached) in &pending.incidents {
		let Some(version) = incident.fixed_in_version.as_deref() else {
			continue;
		};
		for ticket in attached {
			let ticket_facts = facts.get(&ticket.id).unwrap_or(&none);
			if check.reached(ticket_facts, incident.fixed_mod_id.as_deref(), version)
				&& let Err(error) = send_incident_fix(state, incident, ticket.id).await
			{
				tracing::warn!(ticket = %ticket.id, error = %error, "an incident fix message failed");
			}
		}
	}
	if !releases.is_empty() {
		checker.notes.push((project.clone(), releases));
	}
	Ok(())
}

async fn fetch(
	state: &ApiState,
	checker: &Checker,
	project: &support_projects::Model
) -> Result<(Availability, Vec<Release>), String> {
	match project.release_source.as_str() {
		SOURCE_MODRINTH => {
			let versions = checker
				.sources
				.modrinth(&state.client, project.release_ref.as_deref())
				.await
				.map_err(|error| error.to_string())?;
			let releases = notes::from_modrinth(project, &versions);
			Ok((Availability::Modrinth(versions), releases))
		}
		SOURCE_GITHUB => {
			let found = checker
				.sources
				.github(
					&state.client,
					state.support_runtime.github(),
					project.release_ref.as_deref()
				)
				.await
				.map_err(|error| error.to_string())?;
			let releases = notes::from_github(&found);
			let tags = found.into_iter().map(|release| release.tag_name).collect();
			Ok((Availability::GitHub(tags), releases))
		}
		SOURCE_SELF => {
			let current = state.support_runtime.backend_version().map(str::to_owned);
			let releases = notes::from_backend(current.as_deref());
			Ok((Availability::Backend(current), releases))
		}
		SOURCE_BUNDLES => Ok((Availability::Bundles, Vec::new())),
		_ => Ok((Availability::Never, Vec::new()))
	}
}

fn alert_filter(project_id: Uuid) -> SimpleExpr {
	Expr::cust_with_values("support_alerts.data->>'project_id' = $1", [
		project_id.to_string()
	])
}

async fn failed(state: &ApiState, project: &support_projects::Model, error: &str) {
	tracing::warn!(project = %project.slug, error, "a release source couldn't be read");
	let count = match record_check(&state.database, project, Err(error)).await {
		Ok(count) => count,
		Err(error) => {
			tracing::warn!(error = %error, "couldn't record a failed release check");
			return;
		}
	};
	let threshold = state.settings.get().support.releases.failures_before_alert;
	if count != threshold {
		return;
	}
	let result = async {
		let open = SupportAlerts::find()
			.filter(support_alerts::Column::Kind.eq(RELEASE_CHECKS_FAILING))
			.filter(support_alerts::Column::ResolvedAt.is_null())
			.filter(alert_filter(project.id))
			.count(&state.database)
			.await?;
		if open > 0 {
			return Ok::<_, DbErr>(None);
		}
		alerts::raise(
			&state.database,
			RELEASE_CHECKS_FAILING,
			json!({
				"project_id": project.id,
				"slug": project.slug,
				"name": project.name,
				"release_source": project.release_source,
				"failures": threshold,
			})
		)
		.await
		.map(Some)
	}
	.await;
	match result {
		Ok(Some(alert)) => alerts::announce(&state.support_runtime, &alert),
		Ok(None) => {}
		Err(error) =>
			tracing::warn!(error = %error, "couldn't raise a release check alert"),
	}
}

async fn succeeded(
	state: &ApiState,
	project: &support_projects::Model,
	latest: Option<String>
) {
	if let Err(error) = record_check(&state.database, project, Ok(latest)).await {
		tracing::warn!(error = %error, "couldn't record a release check");
	}
	let open = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(RELEASE_CHECKS_FAILING))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.filter(alert_filter(project.id))
		.all(&state.database)
		.await;
	match open {
		Ok(open) =>
			for alert in open {
				match alerts::resolve(&state.database, alert).await {
					Ok(resolved) => alerts::announce(&state.support_runtime, &resolved),
					Err(error) =>
						tracing::warn!(error = %error, "couldn't resolve a release check alert"),
				}
			},
		Err(error) => tracing::warn!(error = %error, "couldn't load release check alerts")
	}
}

pub(in crate::api) async fn lock_ticket(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> SupportResult<Option<support_tickets::Model>> {
	let Some(peek) = tickets::by_id(db, ticket_id).await? else {
		return Ok(None);
	};
	contacts::lock(db, peek.contact_id).await?;
	Ok(SupportTickets::find_by_id(ticket_id)
		.filter(support_tickets::Column::ContactId.eq(peek.contact_id))
		.lock_exclusive()
		.one(db)
		.await?)
}

fn watch_text(
	state: &ApiState,
	watch: &support_release_watches::Model,
	project: &support_projects::Model,
	facts: &Facts
) -> String {
	let custom = watch
		.message
		.as_deref()
		.map(str::trim)
		.filter(|message| !message.is_empty())
		.filter(|message| {
			watch.source != SupportWatchSource::Agent
				|| guardrails::check_agent_text(
					message,
					&state.settings.get().support_agent
				)
				.is_ok()
		});
	let text = custom.map_or_else(
		|| {
			if bundled_ticket(project, facts) && project.release_ref.is_some() {
				copy::RELEASE_BUNDLES.to_owned()
			} else {
				default_message(project, &watch.version)
			}
		},
		str::to_owned
	);
	if watch.test_build_id.is_some() {
		format!("{text}\n\n{}", copy::RELEASE_TEST_BUILD)
	} else {
		text
	}
}

async fn told_same_fix(
	db: &impl ConnectionTrait,
	watch: &support_release_watches::Model
) -> Result<bool, DbErr> {
	let mod_filter = match &watch.mod_id {
		Some(mod_id) => support_release_watches::Column::ModId.eq(mod_id.clone()),
		None => support_release_watches::Column::ModId.is_null()
	};
	let told = SupportReleaseWatches::find()
		.filter(support_release_watches::Column::Id.ne(watch.id))
		.filter(support_release_watches::Column::TicketId.eq(watch.ticket_id))
		.filter(support_release_watches::Column::ProjectId.eq(watch.project_id))
		.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
		.filter(support_release_watches::Column::Version.eq(watch.version.clone()))
		.filter(mod_filter)
		.filter(support_release_watches::Column::FiredAt.is_not_null())
		.filter(Expr::cust_with_values(
			"EXISTS (SELECT 1 FROM support_events e WHERE e.kind = $1 AND e.created_at \
			 >= support_release_watches.created_at AND e.data ->> 'action' = 'fired' \
			 AND e.data ->> 'watch_id' = support_release_watches.id::text AND e.data \
			 ->> 'delivered' = 'true')",
			[WATCH_EVENT]
		))
		.count(db)
		.await?;
	Ok(!watch.version.is_empty() && told > 0)
}

pub(in crate::api) async fn fire_watch(
	state: &ApiState,
	watch_id: Uuid
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let Some(peek) = SupportReleaseWatches::find_by_id(watch_id)
		.one(&state.database)
		.await?
		.filter(|watch| watch.fired_at.is_none())
	else {
		return Ok(false);
	};
	let project = SupportProjects::find_by_id(peek.project_id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, peek.ticket_id).await? else {
		return Ok(false);
	};
	let Some(watch) = SupportReleaseWatches::find_by_id(watch_id)
		.filter(support_release_watches::Column::FiredAt.is_null())
		.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
		.one(&txn)
		.await?
	else {
		return Ok(false);
	};
	let now = Utc::now().fixed_offset();
	let skipped = if watch.source != SupportWatchSource::Issue {
		None
	} else if incidents::covers_issue(&txn, &ticket, watch.issue_id).await? {
		Some("incident")
	} else if told_same_fix(&txn, &watch).await? {
		Some("duplicate")
	} else {
		None
	};
	let delivered = if skipped.is_some() {
		None
	} else {
		let text = watch_text(state, &watch, &project, &facts_of(state, &ticket));
		Some(deliver(&txn, cipher, &settings.support, ticket.clone(), &text).await?)
	};
	if let Some(build_id) = watch.test_build_id {
		SupportTestBuilds::update_many()
			.col_expr(support_test_builds::Column::ReleasedAt, Expr::value(now))
			.col_expr(
				support_test_builds::Column::ExpiresAt,
				Expr::cust_with_values("LEAST(expires_at, $1)", [now])
			)
			.filter(support_test_builds::Column::Id.eq(build_id))
			.filter(support_test_builds::Column::ReleasedAt.is_null())
			.exec(&txn)
			.await?;
	}
	let mut active: support_release_watches::ActiveModel = watch.clone().into();
	active.fired_at = Set(Some(now));
	active.update(&txn).await?;
	events::write(
		&txn,
		ticket.id,
		None,
		WATCH_EVENT,
		json!({
			"action": "fired",
			"watch_id": watch.id,
			"project_id": watch.project_id,
			"mod_id": watch.mod_id,
			"version": watch.version,
			"source": watch.source,
			"delivered": delivered.as_ref().is_some_and(|delivered| delivered.message.is_some()),
			"skipped": skipped,
		})
	)
	.await?;
	txn.commit().await?;
	if let Some(delivered) = &delivered {
		after_deliver(state, delivered).await;
	} else {
		state.support_runtime.staff_events().ticket_updated(&ticket);
	}
	if let Some(build_id) = watch.test_build_id {
		test_builds::announce_updated(state, build_id).await;
	}
	Ok(true)
}

async fn fire_snooze(
	state: &ApiState,
	ticket_id: Uuid,
	expected: &SnoozeRelease,
	reason: &'static str
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(false);
	};
	if SnoozeRelease::of(&ticket).as_ref() != Some(expected) {
		return Ok(false);
	}
	let ended = snooze::end(&txn, cipher, ticket, reason).await?;
	txn.commit().await?;
	snooze::after_end(state, &ended).await;
	Ok(true)
}

async fn fire_tracked(
	state: &ApiState,
	ticket_id: Uuid,
	id: i64,
	expected: &SnoozeRelease,
	issue_id: Option<Uuid>,
	reason: &'static str
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(false);
	};
	let Some((key, release)) =
		tracked::reopen_on_release(&txn, id, ticket.id, expected, issue_id).await?
	else {
		return Ok(false);
	};
	let ended =
		snooze::end_tracked(&txn, cipher, ticket, &key, &release.version, reason).await?;
	txn.commit().await?;
	snooze::after_end(state, &ended).await;
	Ok(true)
}

pub(in crate::api) fn fix_text(
	incident: &support_incidents::Model,
	project: Option<&support_projects::Model>
) -> String {
	if let Some(message) = incident
		.fix_message
		.as_deref()
		.map(str::trim)
		.filter(|message| !message.is_empty())
	{
		return message.to_owned();
	}
	match (project, incident.fixed_in_version.as_deref()) {
		(Some(project), Some(version)) => copy::incident_fixed(&project.name, version),
		_ => copy::INCIDENT_FIXED_PLAIN.to_owned()
	}
}

pub(in crate::api) async fn send_incident_fix(
	state: &ApiState,
	incident: &support_incidents::Model,
	ticket_id: Uuid
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let project = match incident.project_id {
		Some(id) => SupportProjects::find_by_id(id).one(&state.database).await?,
		None => None
	};
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(false);
	};
	let Some(sent) = fix_ticket(
		&txn,
		cipher,
		&settings.support,
		incident,
		project.as_ref(),
		ticket
	)
	.await?
	else {
		return Ok(false);
	};
	txn.commit().await?;
	let ticket = &sent.delivered.ticket;
	after_deliver(state, &sent.delivered).await;
	state.support_runtime.agent_events().incident_updated(
		ticket,
		incident.id,
		"fix_sent"
	);
	snooze::wake_after(state, ticket, sent.wake, sent.moved).await;
	Ok(true)
}

pub(in crate::api) struct FixSent {
	pub(in crate::api) delivered: Delivered,
	pub(in crate::api) moved: bool,
	pub(in crate::api) wake: Option<&'static str>
}

/// Sends the incident's fix to the locked `ticket` once and resolves it. A
/// ticket with unfinished tracked issues leaves the incident unresolved
/// instead, so whoever works them still can.
pub(in crate::api) async fn fix_ticket(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	incident: &support_incidents::Model,
	project: Option<&support_projects::Model>,
	ticket: support_tickets::Model
) -> SupportResult<Option<FixSent>> {
	if ticket.incident_id != Some(incident.id) {
		return Ok(None);
	}
	let sent = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq(incidents::EVENT_KIND))
		.filter(Expr::cust_with_values(
			"support_events.data->>'action' = 'fix_sent' AND \
			 support_events.data->>'incident_id' = $1",
			[incident.id.to_string()]
		))
		.count(db)
		.await?;
	if sent > 0 {
		return Ok(None);
	}
	let text = fix_text(incident, project);
	let mut delivered = deliver(db, cipher, settings, ticket, &text).await?;
	let live = !matches!(
		delivered.ticket.status,
		SupportTicketStatus::Resolved | SupportTicketStatus::Closed
	);
	let mut moved = false;
	let mut wake = None;
	if live {
		let resolved = tickets::auto_resolve(
			db,
			delivered.ticket.clone(),
			SupportResolution::KnownIssue,
			None,
			None,
			"incident_fix",
			false
		)
		.await?;
		delivered.ticket = match resolved {
			Ok(resolved) => resolved,
			Err(kept) => {
				let left = incidents::leave(db, kept.ticket, None, "fix").await?;
				moved = left.moved;
				wake = left.wake;
				left.ticket
			}
		};
	}
	events::write(
		db,
		delivered.ticket.id,
		None,
		incidents::EVENT_KIND,
		json!({
			"action": "fix_sent",
			"incident_id": incident.id,
			"delivered": delivered.message.is_some(),
		})
	)
	.await?;
	Ok(Some(FixSent {
		delivered,
		moved,
		wake
	}))
}

fn shipped_match(
	bundles: bool,
	shipped_version: &str,
	shipped_mod: Option<&str>,
	version: &str,
	mod_id: Option<&str>
) -> bool {
	if bundles
		&& !mod_id
			.zip(shipped_mod)
			.is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
	{
		return false;
	}
	at_least(shipped_version, version)
}

pub(in crate::api) async fn shipped(
	state: &ApiState,
	project: &support_projects::Model,
	version: &str,
	mod_id: Option<&str>
) -> SupportResult<Fired> {
	let pending = pending(&state.database, project).await?;
	let bundles = project.release_source == SOURCE_BUNDLES;
	let mut fired = Fired::default();
	for watch in &pending.watches {
		if shipped_match(
			bundles,
			version,
			mod_id,
			&watch.version,
			watch.mod_id.as_deref()
		) && fire_watch(state, watch.id).await?
		{
			fired.watches += 1;
		}
	}
	for (ticket, release) in &pending.snoozes {
		if shipped_match(
			bundles,
			version,
			mod_id,
			&release.version,
			release.mod_id.as_deref()
		) && fire_snooze(state, ticket.id, release, snooze::ENDED_BY_SHIPPED).await?
		{
			fired.snoozes += 1;
		}
	}
	for (ticket, id, release) in &pending.tracked {
		if shipped_match(
			bundles,
			version,
			mod_id,
			&release.version,
			release.mod_id.as_deref()
		) && fire_tracked(state, ticket.id, *id, release, None, snooze::ENDED_BY_SHIPPED)
			.await?
		{
			fired.snoozes += 1;
		}
	}
	for (incident, attached) in &pending.incidents {
		let Some(fixed) = incident.fixed_in_version.as_deref() else {
			continue;
		};
		if !shipped_match(
			bundles,
			version,
			mod_id,
			fixed,
			incident.fixed_mod_id.as_deref()
		) {
			continue;
		}
		for ticket in attached {
			if send_incident_fix(state, incident, ticket.id).await? {
				fired.incident_tickets += 1;
			}
		}
	}
	Ok(fired)
}

pub(in crate::api) async fn issue_shipped(
	state: &ApiState,
	project: &support_projects::Model,
	issue: &support_issues::Model,
	actor: i32
) -> SupportResult<Fired> {
	let project_id = project.id;
	let linked: Vec<Uuid> = SupportTicketIssues::find()
		.filter(support_ticket_issues::Column::IssueId.eq(issue.id))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|link| link.ticket_id)
		.collect();
	let mut fired = Fired::default();
	for ticket_id in linked {
		let Some(ticket) = tickets::by_id(&state.database, ticket_id).await? else {
			continue;
		};
		if incidents::covers_issue(&state.database, &ticket, Some(issue.id)).await? {
			continue;
		}
		let watches = SupportReleaseWatches::find()
			.filter(support_release_watches::Column::TicketId.eq(ticket.id))
			.filter(support_release_watches::Column::ProjectId.eq(project_id))
			.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
			.filter(support_release_watches::Column::IssueId.eq(issue.id))
			.all(&state.database)
			.await?;
		let mut open: Vec<Uuid> = watches
			.iter()
			.filter(|watch| watch.fired_at.is_none())
			.map(|watch| watch.id)
			.collect();
		if watches.is_empty() {
			let watch = support_release_watches::ActiveModel {
				id: Set(Uuid::now_v7()),
				ticket_id: Set(ticket.id),
				project_id: Set(project_id),
				mod_id: Set(issue.fixed_mod_id.clone()),
				version: Set(issue.fixed_in_version.clone().unwrap_or_default()),
				message: Set(None),
				source: Set(SupportWatchSource::Issue),
				test_build_id: Set(None),
				issue_id: Set(Some(issue.id)),
				created_at: Set(Utc::now().fixed_offset()),
				fired_at: Set(None)
			}
			.insert(&state.database)
			.await?;
			events::write(
				&state.database,
				ticket.id,
				Some(actor),
				WATCH_EVENT,
				json!({
					"action": "added",
					"watch_id": watch.id,
					"project_id": project_id,
					"version": watch.version,
					"source": SupportWatchSource::Issue,
					"issue_id": issue.id,
				})
			)
			.await?;
			open.push(watch.id);
		}
		for watch_id in open {
			if fire_watch(state, watch_id).await? {
				fired.watches += 1;
			}
		}
	}
	for (id, ticket_id, release) in
		tracked::release_waits(&state.database, project_id, Some(issue.id)).await?
	{
		// Without a fixed version, staff's word that the fix is out is all there is.
		let reached = issue.fixed_in_version.as_deref().is_none_or(|version| {
			shipped_match(
				project.release_source == SOURCE_BUNDLES,
				version,
				issue.fixed_mod_id.as_deref(),
				&release.version,
				release.mod_id.as_deref()
			)
		});
		if reached
			&& fire_tracked(
				state,
				ticket_id,
				id,
				&release,
				Some(issue.id),
				snooze::ENDED_BY_SHIPPED
			)
			.await?
		{
			fired.snoozes += 1;
		}
	}
	SupportNeedsYou::update_many()
		.col_expr(
			support_needs_you::Column::DoneAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(support_needs_you::Column::IssueId.eq(issue.id))
		.filter(support_needs_you::Column::Kind.eq("fixed_version"))
		.filter(support_needs_you::Column::DoneAt.is_null())
		.exec(&state.database)
		.await?;
	Ok(fired)
}

#[cfg(test)]
mod tests {
	use super::shipped_match;

	#[test]
	fn shipped_versions_cover_older_targets_and_bundles_need_the_mod() {
		assert!(shipped_match(false, "1.4.32", None, "1.4.31", None));
		assert!(!shipped_match(false, "1.4.30", None, "1.4.31", None));
		assert!(shipped_match(
			true,
			"2.0.0",
			Some("vanillahud"),
			"2.0.0",
			Some("VanillaHUD")
		));
		assert!(!shipped_match(
			true,
			"2.0.0",
			Some("polysprint"),
			"2.0.0",
			Some("vanillahud")
		));
		assert!(!shipped_match(
			true,
			"2.0.0",
			None,
			"2.0.0",
			Some("vanillahud")
		));
	}
}
