macro_rules! incident_url_matches {
	() => {
		concat!(
			"rtrim(lower(i.github_issue_url), '/') = ",
			"lower('https://github.com/' || r.full_name || '/issues/' || g.number)"
		)
	};
}

macro_rules! incident_issues {
	() => {
		concat!(
			"SELECT i.id AS incident_id, g.id AS issue_id FROM support_incidents i ",
			"JOIN (github_issues g JOIN github_repos r ON r.id = g.repo_id) ON ",
			incident_url_matches!(),
			" UNION SELECT k.incident_id, g.id FROM support_tickets k ",
			"JOIN support_ticket_issues l ON l.ticket_id = k.id ",
			"JOIN github_issues g ON g.support_issue_id = l.issue_id ",
			"WHERE k.incident_id IS NOT NULL"
		)
	};
}

mod access;
mod alerts;
mod edits;
mod environments;
pub(in crate::api) mod fingerprints;
pub(in crate::api) mod github;
mod guess;
mod haiku;
mod list;
mod model;
mod reach;
mod rescore;
mod routes;
mod score;
mod send;
pub(crate) mod settings;
mod store;
mod sync;
mod views;
pub(in crate::api) mod webhook;
mod workaround;

use std::{
	collections::HashSet,
	fmt,
	sync::{Arc, Mutex, OnceLock, PoisonError},
	time::Duration
};

use aide::axum::ApiRouter;
use moka::future::Cache;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use tokio::sync::{
	Notify,
	mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel}
};
use uuid::Uuid;

pub(in crate::api) use self::send::{
	BatchIssue,
	batch_delivered,
	batch_failed,
	batch_issues,
	batch_skipped,
	delivery_skip
};
pub(in crate::api) use self::workaround::{
	approved_by_number as approved_workarounds_by_number,
	approved_for as approved_workaround,
	approved_on as approved_workaround_on
};
use self::{
	github::{ReadError, TrackerGitHub},
	haiku::Haiku
};
use crate::{
	api::{ApiState, settings::Settings, support::SupportError},
	commands::ServeArgs
};

const LINK_TTL: Duration = Duration::from_secs(600);
const MAX_LINKS: u64 = 10_000;

static ATTACH: OnceLock<UnboundedSender<(String, i32, bool)>> = OnceLock::new();

fn queue_attach(repo: &str, number: Option<i32>, force: bool) {
	let (Some(sender), Some(number)) = (ATTACH.get(), number) else {
		return;
	};
	if sender.send((repo.to_owned(), number, force)).is_err() {
		tracing::debug!(repo, number, "the tracker attach queue is closed");
	}
}

pub(in crate::api) fn settings_changed(state: &ApiState, before: &Settings, after: &Settings) {
	if before.issue_tracker.version != after.issue_tracker.version {
		state.support_runtime.tracker().wake();
	}
}

pub(in crate::api) fn attach_later(repo: &str, number: Option<i32>) {
	queue_attach(repo, number, false);
}

pub(in crate::api) fn force_later(repo: &str, number: Option<i32>) {
	queue_attach(repo, number, true);
}

const INCIDENT_ISSUES_SQL: &str = concat!(
	"SELECT DISTINCT issue_id AS id FROM (",
	incident_issues!(),
	") x WHERE x.incident_id = $1"
);

pub(in crate::api) async fn touch_incident_issues(state: &ApiState, incident_id: Uuid) {
	let found = state
		.database
		.query_all(Statement::from_sql_and_values(
			DbBackend::Postgres,
			INCIDENT_ISSUES_SQL,
			[incident_id.into()]
		))
		.await;
	match found {
		Ok(rows) => state.support_runtime.tracker().mark_dirty(
			rows.iter()
				.filter_map(|row| row.try_get::<Uuid>("", "id").ok())
		),
		Err(error) =>
			tracing::warn!(%error, "couldn't load an incident's issues for the tracker"),
	}
}

pub(in crate::api) async fn guess_incident_issue(state: &ApiState, incident_id: Uuid) {
	if let Err(error) = guess::queue_incident(state, incident_id).await {
		tracing::warn!(%error, "couldn't queue a guess for an incident's issue");
	}
}

#[derive(Clone)]
pub(in crate::api) struct TrackerRuntime {
	inner: Arc<Inner>
}

struct Inner {
	github: TrackerGitHub,
	haiku: Haiku,
	dirty: Mutex<HashSet<Uuid>>,
	forced: Mutex<HashSet<Uuid>>,
	wake: Notify,
	attach: Mutex<Option<UnboundedReceiver<(String, i32, bool)>>>,
	links: Cache<String, i32>
}

impl fmt::Debug for TrackerRuntime {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("TrackerRuntime")
			.field("github", &self.inner.github)
			.field("haiku", &self.inner.haiku)
			.finish_non_exhaustive()
	}
}

impl TrackerRuntime {
	pub(in crate::api) fn from_args(args: &ServeArgs) -> Self {
		let (sender, receiver) = unbounded_channel();
		if ATTACH.set(sender).is_err() {
			tracing::debug!("the tracker attach queue was already set up");
		}
		Self {
			inner: Arc::new(Inner {
				github: TrackerGitHub::from_args(args),
				haiku: Haiku::from_args(args),
				dirty: Mutex::new(HashSet::new()),
				forced: Mutex::new(HashSet::new()),
				wake: Notify::new(),
				attach: Mutex::new(Some(receiver)),
				links: Cache::builder()
					.time_to_live(LINK_TTL)
					.max_capacity(MAX_LINKS)
					.build()
			})
		}
	}

	pub(in crate::api) fn github(&self) -> &TrackerGitHub { &self.inner.github }

	pub(in crate::api) fn haiku(&self) -> &Haiku { &self.inner.haiku }

	pub(in crate::api) fn mark_dirty(&self, issues: impl IntoIterator<Item = Uuid>) {
		let mut added = false;
		{
			let mut dirty = self
				.inner
				.dirty
				.lock()
				.unwrap_or_else(PoisonError::into_inner);
			for issue in issues {
				added |= dirty.insert(issue);
			}
		}
		if added {
			self.inner.wake.notify_one();
		}
	}

	pub(in crate::api) fn force(&self, issues: impl IntoIterator<Item = Uuid>) {
		let issues: Vec<Uuid> = issues.into_iter().collect();
		self.inner
			.forced
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.extend(issues.iter().copied());
		self.mark_dirty(issues);
	}

	pub(in crate::api) fn forced(&self) -> HashSet<Uuid> {
		self.inner
			.forced
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.clone()
	}

	pub(in crate::api) fn unforce(&self, issue: Uuid) {
		self.inner
			.forced
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&issue);
	}

	pub(in crate::api) fn take_dirty(&self) -> Vec<Uuid> {
		self.inner
			.dirty
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.drain()
			.collect()
	}

	pub(in crate::api) async fn woken(&self) { self.inner.wake.notified().await }

	pub(in crate::api) fn wake(&self) { self.inner.wake.notify_one() }

	async fn remember_link(&self, token: String, user_id: i32) {
		self.inner.links.insert(token, user_id).await;
	}

	async fn take_link(&self, token: &str) -> Option<i32> {
		self.inner.links.remove(token).await
	}

	pub(in crate::api) fn take_attach_queue(
		&self
	) -> Option<UnboundedReceiver<(String, i32, bool)>> {
		self.inner
			.attach
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take()
	}
}

pub(in crate::api) fn router() -> ApiRouter<ApiState> { routes::router() }

pub(in crate::api) fn public_router() -> ApiRouter<ApiState> { routes::public_router() }

pub(in crate::api) fn spawn_tracker(state: ApiState) {
	sync::spawn_attach(state.clone());
	rescore::spawn_scorer(state.clone());
	guess::spawn_guesser(state.clone());
	sync::spawn_sync(state);
}

impl From<ReadError> for SupportError {
	fn from(error: ReadError) -> Self {
		match error {
			ReadError::NotConfigured => Self::Unavailable,
			other => Self::BadGateway(other.to_string())
		}
	}
}
