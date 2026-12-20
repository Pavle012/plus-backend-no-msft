use std::{
	collections::HashSet,
	sync::LazyLock,
	time::{Duration, Instant}
};

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportChannel,
		SupportIssueState,
		SupportTicketStatus,
		SupportWatchSource
	},
	support_alerts,
	support_events,
	support_issues,
	support_messages,
	support_needs_you,
	support_projects,
	support_release_watches,
	support_ticket_issues,
	support_tickets
};
use regex::Regex;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DatabaseTransaction,
	DbBackend,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	Statement,
	TransactionTrait,
	sea_query::{Expr, OnConflict}
};
use serde_json::{Map, Value, json};
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		agent::tracked,
		alerts::{
			self,
			FIXED_VERSION_UNANSWERED,
			GITHUB_FAILING,
			GITHUB_SUSPENDED,
			ISSUE_NOT_FILED
		},
		contacts,
		copy,
		count_comment,
		events,
		github::{Followed, GitHubError, IssueLookup, RemoteIssue},
		history,
		incidents,
		issue_edits,
		messages::{self, NewMessage},
		player::announce_ticket,
		push::{self, Audience, PushKind},
		releases::{self, Delivered, SOURCE_NONE, WATCH_EVENT, after_deliver, deliver},
		snooze,
		staff::issue_admin::retry_filings,
		tracker::{attach_later, force_later},
		webhooks
	}
};

pub(super) const EVENT_KIND: &str = "issue";
pub(super) const FIXED_VERSION: &str = "fixed_version";
pub(super) const DUPLICATE_OF: &str = "duplicate_of";
pub(super) const FILING_WINDOW: TimeDelta = TimeDelta::minutes(2);
pub(super) const GITHUB_ERROR: &str = "github_error";
const HELD_FOR_DRAFT: &str = "issue_draft";
const GONE_DELETED: &str = "deleted";
const GONE_TRANSFERRED: &str = "transferred_out";
const TICK: Duration = Duration::from_secs(60);
const HOURLY: Duration = Duration::from_secs(60 * 60);
const FIRST_RETRY: TimeDelta = TimeDelta::minutes(2);
const SLOWEST_RETRY: TimeDelta = TimeDelta::hours(6);
pub(super) const RETRY_FOR: TimeDelta = TimeDelta::days(7);
const RECENT_CLOSE: TimeDelta = TimeDelta::days(30);
const REASK_AFTER: TimeDelta = TimeDelta::days(7);
const ALERT_AFTER: TimeDelta = TimeDelta::days(14);
const FAILURES_BEFORE_ALERT: u32 = 3;
const LOCK_TRIES: u32 = 5;
const CLOSING_COMMENT_WINDOW: TimeDelta = TimeDelta::minutes(2);
const CLOSING_COMMENT_CHARS: usize = 1500;
const DUPLICATE_QUERY: &str = concat!(
	"query($owner: String!, $name: String!, $number: Int!) { ",
	"repository(owner: $owner, name: $name) { issue(number: $number) { ",
	"timelineItems(last: 1, itemTypes: [CLOSED_EVENT]) { nodes { ... on ClosedEvent { ",
	"duplicateOf { __typename ... on Issue { number url title state stateReason ",
	"repository { nameWithOwner } } } } } } } } }"
);
const CLOSING_QUERY: &str = concat!(
	"query($owner: String!, $name: String!, $number: Int!) { ",
	"repository(owner: $owner, name: $name) { issue(number: $number) { ",
	"timelineItems(last: 10, itemTypes: [CLOSED_EVENT, ISSUE_COMMENT]) { nodes { ",
	"__typename ... on ClosedEvent { createdAt actor { login } } ",
	"... on IssueComment { createdAt body author { login } } } } } } }"
);
const RENAME_ISSUES_SQL: &str = concat!(
	"UPDATE support_issues SET repo = $2, url = regexp_replace(url, ",
	"'^https://github\\.com/[^/]+/[^/]+/', 'https://github.com/' || $2 || '/') ",
	"WHERE lower(repo) = lower($1)"
);
const RENAME_PROJECTS_SQL: &str =
	"UPDATE support_projects SET github_repo = $2 WHERE lower(github_repo) = lower($1)";
const RENAME_RELEASES_SQL: &str = concat!(
	"UPDATE support_projects SET release_ref = $2 ",
	"WHERE release_source = 'github_releases' AND lower(release_ref) = lower($1)"
);

static CLOSING: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(
		r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?\s+(?:https://github\.com/([\w.-]+/[\w.-]+)/issues/|([\w.-]+/[\w.-]+)?#)(\d+)\b"
	)
	.ok()
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IssueRef {
	pub(super) repo: String,
	pub(super) number: i32
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Remote {
	pub(super) repo: String,
	pub(super) number: i32,
	pub(super) url: String,
	pub(super) title: String,
	pub(super) state: SupportIssueState
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Change {
	State {
		issue: IssueRef,
		state: SupportIssueState,
		title: String
	},
	Title {
		issue: IssueRef,
		title: String
	},
	Transferred {
		issue: IssueRef,
		to: Option<Remote>
	},
	Deleted {
		issue: IssueRef
	},
	PullRequest {
		url: String,
		state: &'static str,
		closes: Vec<IssueRef>
	},
	Renamed {
		from: String,
		to: String
	},
	Suspended(bool),
	Ignored
}

fn text_at<'a>(payload: &'a Value, pointer: &str) -> Option<&'a str> {
	payload.pointer(pointer).and_then(Value::as_str)
}

fn number_at(payload: &Value, pointer: &str) -> Option<i32> {
	payload
		.pointer(pointer)
		.and_then(Value::as_i64)
		.and_then(|number| i32::try_from(number).ok())
}

fn owner(repo: &str) -> &str { repo.split_once('/').map_or(repo, |(owner, _)| owner) }

fn same_owner(left: &str, right: &str) -> bool {
	owner(left).eq_ignore_ascii_case(owner(right))
}

pub(super) fn closed_state(reason: Option<&str>) -> SupportIssueState {
	match reason.map(str::to_ascii_lowercase).as_deref() {
		Some("not_planned") => SupportIssueState::ClosedNotPlanned,
		Some("duplicate") => SupportIssueState::ClosedDuplicate,
		_ => SupportIssueState::ClosedCompleted
	}
}

pub(super) fn parse(event: &str, payload: &Value) -> Change {
	let action = text_at(payload, "/action").unwrap_or_default();
	let parsed = match event {
		"issues" => parse_issue(action, payload),
		"pull_request" => parse_pull(action, payload),
		"repository" if action == "renamed" => parse_rename(payload),
		"installation" => Some(match action {
			"suspend" => Change::Suspended(true),
			"unsuspend" => Change::Suspended(false),
			_ => Change::Ignored
		}),
		_ => None
	};
	parsed.unwrap_or(Change::Ignored)
}

fn parse_issue(action: &str, payload: &Value) -> Option<Change> {
	let issue = IssueRef {
		repo: text_at(payload, "/repository/full_name")?.to_owned(),
		number: number_at(payload, "/issue/number")?
	};
	let title = text_at(payload, "/issue/title")
		.unwrap_or_default()
		.to_owned();
	Some(match action {
		"closed" => Change::State {
			issue,
			state: closed_state(text_at(payload, "/issue/state_reason")),
			title
		},
		"reopened" => Change::State {
			issue,
			state: SupportIssueState::Open,
			title
		},
		"edited" => Change::Title { issue, title },
		"transferred" => {
			let to = moved_to(&issue, payload);
			Change::Transferred { issue, to }
		}
		"deleted" => Change::Deleted { issue },
		_ => Change::Ignored
	})
}

fn moved_to(from: &IssueRef, payload: &Value) -> Option<Remote> {
	let repo = text_at(payload, "/changes/new_repository/full_name")?;
	if !same_owner(&from.repo, repo) {
		return None;
	}
	let state = match text_at(payload, "/changes/new_issue/state") {
		Some("closed") =>
			closed_state(text_at(payload, "/changes/new_issue/state_reason")),
		_ => SupportIssueState::Open
	};
	Some(Remote {
		repo: repo.to_owned(),
		number: number_at(payload, "/changes/new_issue/number")?,
		url: text_at(payload, "/changes/new_issue/html_url")?.to_owned(),
		title: text_at(payload, "/changes/new_issue/title")
			.unwrap_or_default()
			.to_owned(),
		state
	})
}

fn parse_pull(action: &str, payload: &Value) -> Option<Change> {
	if !matches!(
		action,
		"opened" | "reopened" | "closed" | "edited" | "ready_for_review"
	) {
		return Some(Change::Ignored);
	}
	let repo = text_at(payload, "/repository/full_name")?;
	let url = text_at(payload, "/pull_request/html_url")?.to_owned();
	let merged = payload
		.pointer("/pull_request/merged")
		.and_then(Value::as_bool)
		.unwrap_or(false);
	let state = if merged {
		"merged"
	} else if text_at(payload, "/pull_request/state") == Some("closed") {
		"closed"
	} else {
		"open"
	};
	let closes = closing_refs(
		repo,
		text_at(payload, "/pull_request/body").unwrap_or_default()
	);
	Some(
		if closes.is_empty() && action == "opened" {
			Change::Ignored
		} else {
			Change::PullRequest { url, state, closes }
		}
	)
}

pub(super) fn closing_refs(repo: &str, body: &str) -> Vec<IssueRef> {
	let Some(regex) = CLOSING.as_ref() else {
		return Vec::new();
	};
	let mut found: Vec<IssueRef> = Vec::new();
	for captures in regex.captures_iter(body) {
		let target = captures
			.get(1)
			.or_else(|| captures.get(2))
			.map_or(repo, |found| found.as_str());
		let Some(number) = captures
			.get(3)
			.and_then(|found| found.as_str().parse::<i32>().ok())
		else {
			continue;
		};
		let issue = IssueRef {
			repo: target.to_owned(),
			number
		};
		if !found.iter().any(|seen| {
			seen.number == issue.number && seen.repo.eq_ignore_ascii_case(&issue.repo)
		}) {
			found.push(issue);
		}
	}
	found
}

fn parse_rename(payload: &Value) -> Option<Change> {
	let to = text_at(payload, "/repository/full_name")?.to_owned();
	let from_name = text_at(payload, "/changes/repository/name/from")?;
	let login = text_at(payload, "/repository/owner/login").unwrap_or_else(|| owner(&to));
	Some(Change::Renamed {
		from: format!("{login}/{from_name}"),
		to
	})
}

pub(super) fn duplicate_of(data: &Value) -> Option<Remote> {
	let target = data
		.pointer("/repository/issue/timelineItems/nodes")?
		.as_array()?
		.last()?
		.get("duplicateOf")?;
	if text_at(target, "/__typename") != Some("Issue") {
		return None;
	}
	let state = match text_at(target, "/state") {
		Some("OPEN") => SupportIssueState::Open,
		Some("CLOSED") => closed_state(text_at(target, "/stateReason")),
		_ => return None
	};
	Some(Remote {
		repo: text_at(target, "/repository/nameWithOwner")?.to_owned(),
		number: number_at(target, "/number")?,
		url: text_at(target, "/url")?.to_owned(),
		title: text_at(target, "/title").unwrap_or_default().to_owned(),
		state
	})
}

pub(super) fn remote_state(issue: &RemoteIssue) -> SupportIssueState {
	if issue.state == "closed" {
		closed_state(issue.state_reason.as_deref())
	} else {
		SupportIssueState::Open
	}
}

pub(super) fn remote_of(issue: &RemoteIssue) -> Option<Remote> {
	Some(Remote {
		repo: issue.repo()?,
		number: i32::try_from(issue.number).ok()?,
		url: issue.html_url.clone(),
		title: issue.title.clone(),
		state: remote_state(issue)
	})
}

fn escape_untrusted(text: &str) -> String {
	text.replace('&', "&amp;")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
}

pub(super) async fn allowed_repo(
	state: &ApiState,
	repo: &str
) -> Result<Option<String>, DbErr> {
	let repo = repo.trim();
	let listed = state
		.settings
		.get()
		.support
		.github_repos
		.iter()
		.find(|allowed| allowed.eq_ignore_ascii_case(repo))
		.cloned();
	if listed.is_some() || repo.is_empty() {
		return Ok(listed);
	}
	let project = SupportProjects::find()
		.filter(support_projects::Column::GithubRepo.is_not_null())
		.filter(Expr::cust_with_values(
			"lower(support_projects.github_repo) = lower($1)",
			[repo.to_owned()]
		))
		.one(&state.database)
		.await?;
	Ok(project.and_then(|project| project.github_repo))
}

pub(super) async fn require_repo(state: &ApiState, repo: &str) -> SupportResult<String> {
	allowed_repo(state, repo)
		.await?
		.ok_or_else(repo_not_allowed)
}

pub(super) fn repo_not_allowed() -> SupportError {
	SupportError::unprocessable(
		"repo_not_allowed",
		"That repo isn't on the support allowlist. Add it in Support settings, or set \
		 it as a project's repo."
	)
}

pub(super) fn tracker_attach(repo: &str, number: Option<i32>) { attach_later(repo, number); }

fn attach_row(row: &support_issues::Model) { tracker_attach(&row.repo, row.number); }

pub(super) async fn find_row(
	db: &impl ConnectionTrait,
	issue: &IssueRef
) -> Result<Option<support_issues::Model>, DbErr> {
	SupportIssues::find()
		.filter(Expr::cust_with_values(
			"lower(support_issues.repo) = lower($1)",
			[issue.repo.clone()]
		))
		.filter(support_issues::Column::Number.eq(issue.number))
		.one(db)
		.await
}

async fn lock_row(
	db: &impl ConnectionTrait,
	id: Uuid
) -> Result<Option<support_issues::Model>, DbErr> {
	SupportIssues::find_by_id(id).lock_exclusive().one(db).await
}

pub(super) async fn project_for_repo(
	db: &impl ConnectionTrait,
	repo: &str
) -> Result<Option<Uuid>, DbErr> {
	let matching: Vec<Uuid> = SupportProjects::find()
		.select_only()
		.column(support_projects::Column::Id)
		.filter(Expr::cust_with_values(
			"lower(support_projects.github_repo) = lower($1)",
			[repo.to_owned()]
		))
		.into_tuple()
		.all(db)
		.await?;
	Ok(match matching.as_slice() {
		[only] => Some(*only),
		_ => None
	})
}

pub(super) async fn linked_tickets(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<Vec<support_tickets::Model>, DbErr> {
	SupportTickets::find()
		.inner_join(SupportTicketIssues)
		.filter(support_ticket_issues::Column::IssueId.eq(issue_id))
		.all(db)
		.await
}

/// Locks an issue and the tickets linked to it. Anything that writes to both
/// goes through here: tickets are locked by id and before the issue, as the
/// routes that start from a ticket do. A link added while this waited for the
/// issue releases the locks and starts over, so no ticket is locked after it.
pub(super) async fn lock_issue(
	txn: &DatabaseTransaction,
	id: Uuid
) -> SupportResult<Option<(support_issues::Model, Vec<support_tickets::Model>)>> {
	for _ in 0..LOCK_TRIES {
		let attempt = txn.begin().await?;
		let linked = SupportTicketIssues::find()
			.select_only()
			.column(support_ticket_issues::Column::TicketId)
			.filter(support_ticket_issues::Column::IssueId.eq(id))
			.into_query();
		let mut tickets = SupportTickets::find()
			.filter(support_tickets::Column::Id.in_subquery(linked))
			.order_by_asc(support_tickets::Column::Id)
			.lock_exclusive()
			.all(&attempt)
			.await?;
		let Some(issue) = lock_row(&attempt, id).await? else {
			return Ok(None);
		};
		let linked: HashSet<Uuid> = linked_tickets(&attempt, id)
			.await?
			.into_iter()
			.map(|ticket| ticket.id)
			.collect();
		tickets.retain(|ticket| linked.contains(&ticket.id));
		if tickets.len() == linked.len() {
			attempt.commit().await?;
			return Ok(Some((issue, tickets)));
		}
		attempt.rollback().await?;
	}
	Err(SupportError::Unavailable)
}

pub(super) async fn ask(
	db: &impl ConnectionTrait,
	kind: &str,
	issue: &support_issues::Model
) -> Result<(), DbErr> {
	let open = SupportNeedsYou::find()
		.filter(support_needs_you::Column::IssueId.eq(issue.id))
		.filter(support_needs_you::Column::Kind.eq(kind))
		.filter(support_needs_you::Column::DoneAt.is_null())
		.count(db)
		.await?;
	if open > 0 {
		return Ok(());
	}
	support_needs_you::ActiveModel {
		id: Set(Uuid::now_v7()),
		kind: Set(kind.to_owned()),
		issue_id: Set(Some(issue.id)),
		ticket_id: Set(None),
		project_id: Set(issue.project_id),
		incident_id: Set(None),
		asked_at: Set(Utc::now().fixed_offset()),
		reasked_at: Set(None),
		done_at: Set(None),
		data: Set(None)
	}
	.insert(db)
	.await?;
	Ok(())
}

pub(super) async fn settle(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	kinds: &[&str]
) -> Result<(), DbErr> {
	let mut update = SupportNeedsYou::update_many()
		.col_expr(
			support_needs_you::Column::DoneAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(support_needs_you::Column::IssueId.eq(issue_id))
		.filter(support_needs_you::Column::DoneAt.is_null());
	if !kinds.is_empty() {
		update =
			update.filter(support_needs_you::Column::Kind.is_in(kinds.iter().copied()));
	}
	update.exec(db).await?;
	Ok(())
}

pub(super) async fn find_or_create(
	db: &impl ConnectionTrait,
	remote: &Remote,
	fallback_project: Option<Uuid>
) -> SupportResult<support_issues::Model> {
	let key = IssueRef {
		repo: remote.repo.clone(),
		number: remote.number
	};
	if let Some(row) = find_row(db, &key).await? {
		if row.gone_at.is_some() {
			return Err(issue_gone());
		}
		return Ok(row);
	}
	let project_id = project_for_repo(db, &remote.repo)
		.await?
		.or(fallback_project);
	let now = Utc::now().fixed_offset();
	let closed = remote.state != SupportIssueState::Open;
	let row = support_issues::ActiveModel {
		id: Set(Uuid::now_v7()),
		project_id: Set(project_id),
		repo: Set(remote.repo.clone()),
		number: Set(Some(remote.number)),
		url: Set(Some(remote.url.clone())),
		title: Set(remote.title.clone()),
		state: Set(remote.state),
		duplicate_of: Set(None),
		fields: Set(json!({})),
		draft_reason: Set(None),
		fixed_in_version: Set(None),
		fixed_mod_id: Set(None),
		pr_url: Set(None),
		pr_state: Set(None),
		created_by: Set(None),
		agent_run_id: Set(None),
		created_at: Set(now),
		filed_at: Set(None),
		closed_at: Set(closed.then_some(now)),
		gone_at: Set(None),
		gone_reason: Set(None),
		count_comment_id: Set(None),
		count_comment_due_at: Set(None),
		after_fix_at: Set(None),
		body_ticket_id: Set(None),
		retry_at: Set(None)
	}
	.insert(db)
	.await?;
	if row.state == SupportIssueState::ClosedCompleted {
		ask(db, FIXED_VERSION, &row).await?;
	}
	Ok(row)
}

pub(super) fn issue_gone() -> SupportError {
	SupportError::conflict(
		"issue_gone",
		"That issue was deleted on GitHub or moved out of Polyfrost"
	)
}

#[derive(Default)]
pub(super) struct After {
	delivered: Vec<Delivered>,
	notes: Vec<(support_tickets::Model, support_messages::Model)>,
	fire: Vec<Uuid>,
	rows: Vec<support_issues::Model>,
	candidates: Vec<support_alerts::Model>,
	moved: Vec<support_issues::Model>
}

impl After {
	pub(super) async fn run(self, state: &ApiState) {
		for delivered in &self.delivered {
			after_deliver(state, delivered).await;
		}
		let runtime = &state.support_runtime;
		for alert in &self.candidates {
			alerts::announce(runtime, alert);
		}
		for (ticket, message) in &self.notes {
			runtime.staff_events().message(ticket, message);
		}
		for watch_id in self.fire {
			if let Err(error) = releases::fire_watch(state, watch_id).await {
				tracing::warn!(%error, %watch_id, "a moved ticket's release watch didn't fire");
			}
		}
		for row in &self.rows {
			attach_row(row);
		}
		for row in &self.moved {
			force_later(&row.repo, row.number);
		}
		let issue_ids: Vec<Uuid> = self
			.rows
			.iter()
			.map(|row| row.id)
			.collect::<HashSet<_>>()
			.into_iter()
			.collect();
		if let Err(error) = announce_linked(state, issue_ids).await {
			tracing::warn!(%error, "couldn't tell players about a changed issue");
		}
		count_comment::kick();
	}
}

pub(super) struct AfterFix {
	issue: support_issues::Model,
	ticket: support_tickets::Model,
	first: bool
}

impl AfterFix {
	pub(super) async fn announce(self, state: &ApiState) {
		count_comment::kick();
		if !self.first {
			return;
		}
		match after_fix_audience(&state.database, &self.issue).await {
			Ok(users) if !users.is_empty() => state.support_runtime.push().ticket(
				Audience::Users(users),
				PushKind::Escalation,
				&self.ticket,
				Some(format!(
					"Ticket #{} still has the bug after the fix for {}.",
					self.ticket.number,
					issue_name(&self.issue)
				))
			),
			Ok(_) => {}
			Err(error) => {
				tracing::warn!(%error, issue_id = %self.issue.id, "couldn't find who to tell about a report after the fix");
			}
		}
	}
}

async fn after_fix_audience(
	db: &impl ConnectionTrait,
	issue: &support_issues::Model
) -> Result<Vec<i32>, DbErr> {
	let maintainers = match issue.project_id {
		Some(id) => SupportProjects::find_by_id(id)
			.one(db)
			.await?
			.map(|project| project.maintainer_ids)
			.unwrap_or_default(),
		None => Vec::new()
	};
	if !maintainers.is_empty() {
		return Ok(maintainers);
	}
	let mut managers = Vec::new();
	for user_id in push::subscribers(db).await? {
		if push::still_staff(db, user_id)
			.await?
			.is_some_and(|staff| staff.holds(perm::MANAGE_SUPPORT))
		{
			managers.push(user_id);
		}
	}
	Ok(managers)
}

async fn told_fixed(
	db: &impl ConnectionTrait,
	issue: &support_issues::Model,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	let Some(project_id) = issue.project_id else {
		return Ok(false);
	};
	let fired = SupportReleaseWatches::find()
		.filter(support_release_watches::Column::TicketId.eq(ticket.id))
		.filter(support_release_watches::Column::ProjectId.eq(project_id))
		.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
		.filter(support_release_watches::Column::IssueId.eq(issue.id))
		.filter(support_release_watches::Column::FiredAt.is_not_null())
		.count(db)
		.await?;
	Ok(fired > 0)
}

pub(super) async fn after_fix(
	db: &impl ConnectionTrait,
	issue: &support_issues::Model,
	ticket: &support_tickets::Model,
	was_linked: bool,
	actor: Option<i32>
) -> Result<Option<AfterFix>, DbErr> {
	if issue.gone_at.is_some() || issue.state != SupportIssueState::ClosedCompleted {
		return Ok(None);
	}
	let Some(link) = SupportTicketIssues::find_by_id((ticket.id, issue.id))
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	if link.after_fix_at.is_some() {
		return Ok(None);
	}
	let shipped = if was_linked {
		shipped_already(db, issue).await?
	} else {
		told_fixed(db, issue, ticket).await?
	};
	if !shipped {
		return Ok(None);
	}
	let now = Utc::now().fixed_offset();
	let mut active: support_ticket_issues::ActiveModel = link.into();
	active.after_fix_at = Set(Some(now));
	active.update(db).await?;
	let first = SupportIssues::update_many()
		.col_expr(support_issues::Column::AfterFixAt, Expr::value(now))
		.filter(support_issues::Column::Id.eq(issue.id))
		.filter(support_issues::Column::AfterFixAt.is_null())
		.exec(db)
		.await?
		.rows_affected
		> 0;
	events::write(
		db,
		ticket.id,
		actor,
		EVENT_KIND,
		json!({
			"action": "after_fix",
			"issue_id": issue.id,
			"repo": issue.repo,
			"number": issue.number,
			"fixed_in_version": issue.fixed_in_version,
		})
	)
	.await?;
	Ok(Some(AfterFix {
		issue: issue.clone(),
		ticket: ticket.clone(),
		first
	}))
}

async fn announce_linked(state: &ApiState, issue_ids: Vec<Uuid>) -> SupportResult<()> {
	if issue_ids.is_empty() {
		return Ok(());
	}
	let db = &state.database;
	let tickets = SupportTickets::find()
		.inner_join(SupportTicketIssues)
		.filter(support_ticket_issues::Column::IssueId.is_in(issue_ids))
		.all(db)
		.await?;
	let mut seen = HashSet::new();
	for ticket in tickets {
		if !seen.insert(ticket.id) {
			continue;
		}
		let Some(user_id) = contacts::by_id(db, ticket.contact_id)
			.await?
			.and_then(|contact| contact.user_id)
		else {
			continue;
		};
		if let Some(user) = User::find_by_id(user_id).one(db).await? {
			announce_ticket(state, &user, &ticket).await;
		}
	}
	Ok(())
}

async fn note(
	db: &impl ConnectionTrait,
	state: &ApiState,
	ticket: &support_tickets::Model,
	text: &str,
	to_agent: bool,
	after: &mut After
) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let message = messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::System),
		channel: Some(SupportChannel::Panel),
		content: text,
		internal: true,
		to_agent,
		..Default::default()
	})
	.await?;
	after.notes.push((ticket.clone(), message));
	Ok(())
}

fn issue_name(row: &support_issues::Model) -> String {
	match row.number {
		Some(number) => format!("{}#{number}", row.repo),
		None => row.repo.clone()
	}
}

async fn state_events(
	db: &impl ConnectionTrait,
	row: &support_issues::Model,
	tickets: &[support_tickets::Model],
	previous: SupportIssueState
) -> Result<(), DbErr> {
	for ticket in tickets {
		events::write(
			db,
			ticket.id,
			None,
			EVENT_KIND,
			json!({
				"action": "state",
				"issue_id": row.id,
				"from": previous,
				"to": row.state,
			})
		)
		.await?;
	}
	Ok(())
}

async fn not_planned(
	db: &impl ConnectionTrait,
	state: &ApiState,
	row: &support_issues::Model,
	tickets: Vec<support_tickets::Model>,
	reason: Option<&str>,
	after: &mut After
) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let reason = match reason {
		Some(reason) => format!(
			"Their closing comment:\n<untrusted source=\"github\">{}</untrusted>",
			escape_untrusted(reason)
		),
		None => "They didn't leave a closing comment.".to_owned()
	};
	for ticket in tickets {
		let agent_owned = ticket.status != SupportTicketStatus::Closed
			&& ticket.assignment == Some(SupportAssignment::Agent);
		if agent_owned {
			let text = format!(
				"The developers closed {} as not planned. Tell the player in plain \
				 words and resolve as wont_fix.\n<untrusted \
				 source=\"github\">{}</untrusted>\n{reason}",
				issue_name(row),
				escape_untrusted(&row.title)
			);
			note(db, state, &ticket, &text, true, after).await?;
		} else {
			let delivered = deliver(
				db,
				cipher,
				&settings.support,
				ticket,
				copy::ISSUE_NOT_PLANNED
			)
			.await?;
			after.delivered.push(delivered);
		}
	}
	Ok(())
}

async fn fixed_question_done(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<bool, DbErr> {
	let items = SupportNeedsYou::find()
		.filter(support_needs_you::Column::IssueId.eq(issue_id))
		.filter(support_needs_you::Column::Kind.eq(FIXED_VERSION))
		.all(db)
		.await?;
	Ok(!items.is_empty() && items.iter().all(|item| item.done_at.is_some()))
}

pub(super) async fn add_watches(
	db: &impl ConnectionTrait,
	issue: &support_issues::Model,
	tickets: &[support_tickets::Model],
	actor: Option<i32>
) -> Result<Vec<Uuid>, DbErr> {
	let Some(project_id) = issue.project_id else {
		return Ok(Vec::new());
	};
	let Some(project) = SupportProjects::find_by_id(project_id).one(db).await? else {
		return Ok(Vec::new());
	};
	let version = match (&issue.fixed_in_version, project.release_source.as_str()) {
		(Some(version), _) => version.clone(),
		(None, SOURCE_NONE) => String::new(),
		(None, _) => return Ok(Vec::new())
	};
	let mut added = Vec::new();
	for ticket in tickets {
		if incidents::covers_issue(db, ticket, Some(issue.id)).await? {
			continue;
		}
		let watches = SupportReleaseWatches::find()
			.filter(support_release_watches::Column::TicketId.eq(ticket.id))
			.filter(support_release_watches::Column::ProjectId.eq(project_id))
			.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
			.filter(support_release_watches::Column::IssueId.eq(issue.id))
			.all(db)
			.await?;
		if watches
			.iter()
			.any(|watch| watch.version == version && watch.mod_id == issue.fixed_mod_id)
		{
			continue;
		}
		if let Some(open) = watches.into_iter().find(|watch| watch.fired_at.is_none()) {
			let mut active: support_release_watches::ActiveModel = open.into();
			active.version = Set(version.clone());
			active.mod_id = Set(issue.fixed_mod_id.clone());
			let watch = active.update(db).await?;
			watch_event(db, &watch, issue.id, actor, "updated").await?;
			added.push(watch.id);
			continue;
		}
		let watch = support_release_watches::ActiveModel {
			id: Set(Uuid::now_v7()),
			ticket_id: Set(ticket.id),
			project_id: Set(project_id),
			mod_id: Set(issue.fixed_mod_id.clone()),
			version: Set(version.clone()),
			message: Set(None),
			source: Set(SupportWatchSource::Issue),
			test_build_id: Set(None),
			issue_id: Set(Some(issue.id)),
			created_at: Set(Utc::now().fixed_offset()),
			fired_at: Set(None)
		}
		.insert(db)
		.await?;
		watch_event(db, &watch, issue.id, actor, "added").await?;
		added.push(watch.id);
	}
	Ok(added)
}

async fn watch_event(
	db: &impl ConnectionTrait,
	watch: &support_release_watches::Model,
	issue_id: Uuid,
	actor: Option<i32>,
	action: &str
) -> Result<(), DbErr> {
	events::write(
		db,
		watch.ticket_id,
		actor,
		WATCH_EVENT,
		json!({
			"action": action,
			"watch_id": watch.id,
			"project_id": watch.project_id,
			"version": watch.version,
			"source": SupportWatchSource::Issue,
			"issue_id": issue_id,
		})
	)
	.await?;
	Ok(())
}

pub(super) async fn shipped_watches(
	db: &impl ConnectionTrait,
	issue: &support_issues::Model,
	added: Vec<Uuid>
) -> Result<Vec<Uuid>, DbErr> {
	if added.is_empty() {
		return Ok(added);
	}
	let none_project = match issue.project_id {
		Some(id) => SupportProjects::find_by_id(id)
			.one(db)
			.await?
			.is_some_and(|project| project.release_source == SOURCE_NONE),
		None => false
	};
	if none_project && shipped_already(db, issue).await? {
		Ok(added)
	} else {
		Ok(Vec::new())
	}
}

pub(super) async fn fire_watches(state: &ApiState, watch_ids: &[Uuid]) {
	for watch_id in watch_ids {
		if let Err(error) = releases::fire_watch(state, *watch_id).await {
			tracing::warn!(%error, %watch_id, "a linked ticket's release watch didn't fire");
		}
	}
}

async fn shipped_already(
	db: &impl ConnectionTrait,
	issue: &support_issues::Model
) -> Result<bool, DbErr> {
	let Some(project_id) = issue.project_id else {
		return Ok(false);
	};
	let linked = SupportTicketIssues::find()
		.select_only()
		.column(support_ticket_issues::Column::TicketId)
		.filter(support_ticket_issues::Column::IssueId.eq(issue.id))
		.into_query();
	let fired = SupportReleaseWatches::find()
		.filter(support_release_watches::Column::ProjectId.eq(project_id))
		.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
		.filter(support_release_watches::Column::IssueId.eq(issue.id))
		.filter(support_release_watches::Column::FiredAt.is_not_null())
		.filter(support_release_watches::Column::TicketId.in_subquery(linked))
		.count(db)
		.await?;
	Ok(fired > 0)
}

pub(super) async fn move_tickets(
	db: &impl ConnectionTrait,
	from: &support_issues::Model,
	target: &support_issues::Model,
	actor: Option<i32>,
	after: &mut After
) -> SupportResult<support_issues::Model> {
	if target.gone_at.is_some() {
		return Err(issue_gone());
	}
	let links = SupportTicketIssues::find()
		.filter(support_ticket_issues::Column::IssueId.eq(from.id))
		.all(db)
		.await?;
	let now = Utc::now().fixed_offset();
	let mut moved_ids = Vec::new();
	for link in links {
		SupportTicketIssues::insert(support_ticket_issues::ActiveModel {
			ticket_id: Set(link.ticket_id),
			issue_id: Set(target.id),
			linked_by: Set(link.linked_by),
			agent_run_id: Set(link.agent_run_id),
			created_at: Set(now),
			after_fix_at: Set(link.after_fix_at)
		})
		.on_conflict(
			OnConflict::columns([
				support_ticket_issues::Column::TicketId,
				support_ticket_issues::Column::IssueId
			])
			.do_nothing()
			.to_owned()
		)
		.exec_without_returning(db)
		.await?;
		SupportTicketIssues::delete_many()
			.filter(support_ticket_issues::Column::TicketId.eq(link.ticket_id))
			.filter(support_ticket_issues::Column::IssueId.eq(from.id))
			.exec(db)
			.await?;
		db.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"UPDATE support_tracked_issues SET issue_id = $1 WHERE ticket_id = $2 AND \
			 issue_id = $3",
			[target.id.into(), link.ticket_id.into(), from.id.into()]
		))
		.await?;
		events::write(
			db,
			link.ticket_id,
			actor,
			EVENT_KIND,
			json!({ "action": "moved", "from": from.id, "to": target.id })
		)
		.await?;
		moved_ids.push(link.ticket_id);
	}
	if !moved_ids.is_empty() {
		let pending = SupportReleaseWatches::find()
			.filter(support_release_watches::Column::IssueId.eq(from.id))
			.filter(support_release_watches::Column::TicketId.is_in(moved_ids.clone()))
			.filter(support_release_watches::Column::FiredAt.is_null())
			.all(db)
			.await?;
		for watch in pending {
			SupportReleaseWatches::delete_by_id(watch.id)
				.exec(db)
				.await?;
			watch_event(db, &watch, from.id, actor, "removed").await?;
		}
	}
	let mut active: support_issues::ActiveModel = from.clone().into();
	active.duplicate_of = Set(Some(target.id));
	let from = active.update(db).await?;
	settle(db, from.id, &[DUPLICATE_OF]).await?;
	if target.state == SupportIssueState::ClosedCompleted
		&& fixed_question_done(db, target.id).await?
		&& !moved_ids.is_empty()
	{
		let moved = SupportTickets::find()
			.filter(support_tickets::Column::Id.is_in(moved_ids))
			.all(db)
			.await?;
		let added = add_watches(db, target, &moved, actor).await?;
		after.fire.extend(shipped_watches(db, target, added).await?);
	}
	if let Some(alert) = alerts::issue_candidate(db, target).await? {
		after.candidates.push(alert);
	}
	after.rows.push(target.clone());
	after.rows.push(from.clone());
	after.moved.push(target.clone());
	after.moved.push(from.clone());
	Ok(from)
}

async fn duplicate_target(
	state: &ApiState,
	row: &support_issues::Model
) -> Option<Remote> {
	let github = state.support_runtime.github();
	let number = row.number?;
	if !github.configured() {
		return None;
	}
	let (owner, name) = row.repo.split_once('/')?;
	let data = match github
		.graphql(
			&state.client,
			&row.repo,
			DUPLICATE_QUERY,
			json!({ "owner": owner, "name": name, "number": number })
		)
		.await
	{
		Ok(data) => data,
		Err(error) => {
			tracing::warn!(%error, repo = row.repo, number, "couldn't read an issue's duplicate");
			return None;
		}
	};
	let target = duplicate_of(&data)?;
	match allowed_repo(state, &target.repo).await {
		Ok(repo) => repo.map(|repo| Remote { repo, ..target }),
		Err(error) => {
			tracing::warn!(%error, repo = target.repo, "couldn't check a duplicate's repo");
			None
		}
	}
}

async fn closing_reason(state: &ApiState, row: &support_issues::Model) -> Option<String> {
	let github = state.support_runtime.github();
	let number = row.number?;
	if !github.configured() {
		return None;
	}
	let (owner, name) = row.repo.split_once('/')?;
	let data = match github
		.graphql(
			&state.client,
			&row.repo,
			CLOSING_QUERY,
			json!({ "owner": owner, "name": name, "number": number })
		)
		.await
	{
		Ok(data) => data,
		Err(error) => {
			tracing::warn!(%error, repo = row.repo, number, "couldn't read an issue's closing comment");
			return None;
		}
	};
	closing_comment(&data)
}

fn closing_comment(data: &Value) -> Option<String> {
	let nodes = data
		.pointer("/repository/issue/timelineItems/nodes")?
		.as_array()?;
	let closed = nodes
		.iter()
		.rposition(|node| text_at(node, "/__typename") == Some("ClosedEvent"))?;
	let event = &nodes[closed];
	let comment = nodes.get(closed.checked_sub(1)?)?;
	let author = text_at(comment, "/author/login")?;
	if text_at(comment, "/__typename") != Some("IssueComment")
		|| text_at(event, "/actor/login") != Some(author)
	{
		return None;
	}
	let closed_at = DateTime::parse_from_rfc3339(text_at(event, "/createdAt")?).ok()?;
	let commented_at =
		DateTime::parse_from_rfc3339(text_at(comment, "/createdAt")?).ok()?;
	if closed_at - commented_at > CLOSING_COMMENT_WINDOW {
		return None;
	}
	let body = text_at(comment, "/body")?.trim();
	(!body.is_empty()).then(|| body.chars().take(CLOSING_COMMENT_CHARS).collect())
}

pub(super) async fn handle_delivery(
	state: &ApiState,
	event: &str,
	payload: &Value
) -> SupportResult<()> {
	apply(state, parse(event, payload)).await
}

pub(super) async fn apply(state: &ApiState, change: Change) -> SupportResult<()> {
	match change {
		Change::State {
			issue,
			state: next,
			title
		} => sync_state(state, &issue, next, Some(title)).await,
		Change::Title { issue, title } => retitle(state, &issue, &title).await,
		Change::Transferred { issue, to } => match to {
			Some(to) => transfer(state, &issue, &to).await,
			None => gone(state, &issue, GONE_TRANSFERRED).await
		},
		Change::Deleted { issue } => gone(state, &issue, GONE_DELETED).await,
		Change::PullRequest {
			url,
			state: pr_state,
			closes
		} => pull_request(state, &url, pr_state, &closes).await,
		Change::Renamed { from, to } => rename(state, &from, &to).await,
		Change::Suspended(suspended) => suspension(state, suspended).await,
		Change::Ignored => Ok(())
	}
}

pub(super) async fn sync_state(
	state: &ApiState,
	issue: &IssueRef,
	next: SupportIssueState,
	title: Option<String>
) -> SupportResult<()> {
	let db = &state.database;
	let Some(row) = find_row(db, issue).await? else {
		return Ok(());
	};
	if row.gone_at.is_some() || row.state == SupportIssueState::Draft {
		return Ok(());
	}
	let title = title.filter(|title| !title.trim().is_empty());
	if row.state == next {
		if let Some(title) = title {
			return retitle(state, issue, &title).await;
		}
		return Ok(());
	}
	let target = if next == SupportIssueState::ClosedDuplicate {
		duplicate_target(state, &row).await
	} else {
		None
	};
	let reason = if next == SupportIssueState::ClosedNotPlanned {
		closing_reason(state, &row).await
	} else {
		None
	};
	let txn = db.begin().await?;
	let Some((row, tickets)) = lock_issue(&txn, row.id).await? else {
		return Ok(());
	};
	if row.gone_at.is_some() || row.state == next {
		return Ok(());
	}
	let previous = row.state;
	let mut active: support_issues::ActiveModel = row.into();
	active.state = Set(next);
	active.closed_at =
		Set((next != SupportIssueState::Open).then(|| Utc::now().fixed_offset()));
	if let Some(title) = title {
		active.title = Set(title);
	}
	let row = active.update(&txn).await?;
	state_events(&txn, &row, &tickets, previous).await?;
	let mut after = After::default();
	match next {
		SupportIssueState::ClosedCompleted => ask(&txn, FIXED_VERSION, &row).await?,
		SupportIssueState::ClosedNotPlanned =>
			not_planned(&txn, state, &row, tickets, reason.as_deref(), &mut after).await?,
		SupportIssueState::ClosedDuplicate => {
			let found = match &target {
				Some(target) =>
					match find_or_create(&txn, target, row.project_id).await {
						Ok(found) if found.id != row.id => Some(found),
						Ok(_) | Err(SupportError::Conflict { .. }) => None,
						Err(error) => return Err(error)
					},
				None => None
			};
			match found {
				Some(found) => {
					move_tickets(&txn, &row, &found, None, &mut after).await?;
				}
				None => ask(&txn, DUPLICATE_OF, &row).await?
			}
		}
		SupportIssueState::Open => {
			settle(&txn, row.id, &[FIXED_VERSION, DUPLICATE_OF]).await?;
			let text = format!("The GitHub issue {} was reopened.", issue_name(&row));
			for ticket in &tickets {
				note(&txn, state, ticket, &text, false, &mut after).await?;
			}
		}
		SupportIssueState::Draft => {}
	}
	txn.commit().await?;
	after.rows.push(row);
	after.run(state).await;
	Ok(())
}

async fn retitle(state: &ApiState, issue: &IssueRef, title: &str) -> SupportResult<()> {
	let title = title.trim();
	if title.is_empty() {
		return Ok(());
	}
	let Some(row) = find_row(&state.database, issue).await? else {
		return Ok(());
	};
	if row.gone_at.is_some() || row.title == title {
		return Ok(());
	}
	let mut active: support_issues::ActiveModel = row.into();
	active.title = Set(title.to_owned());
	let row = active.update(&state.database).await?;
	attach_row(&row);
	Ok(())
}

async fn transfer(state: &ApiState, from: &IssueRef, to: &Remote) -> SupportResult<()> {
	let txn = state.database.begin().await?;
	let Some(row) = find_row(&txn, from).await? else {
		return Ok(());
	};
	let Some(row) = lock_row(&txn, row.id).await? else {
		return Ok(());
	};
	if row.gone_at.is_some() {
		return Ok(());
	}
	let key = IssueRef {
		repo: to.repo.clone(),
		number: to.number
	};
	if let Some(existing) = find_row(&txn, &key).await?
		&& existing.id != row.id
	{
		tracing::warn!(
			from = issue_name(&row),
			to = issue_name(&existing),
			"an issue moved onto a number that already has a support row"
		);
		return Ok(());
	}
	let project_id = project_for_repo(&txn, &to.repo).await?.or(row.project_id);
	let mut active: support_issues::ActiveModel = row.into();
	active.repo = Set(to.repo.clone());
	active.number = Set(Some(to.number));
	active.url = Set(Some(to.url.clone()));
	active.project_id = Set(project_id);
	if !to.title.trim().is_empty() {
		active.title = Set(to.title.clone());
	}
	let row = active.update(&txn).await?;
	txn.commit().await?;
	attach_row(&row);
	Ok(())
}

async fn gone(state: &ApiState, issue: &IssueRef, reason: &str) -> SupportResult<()> {
	let txn = state.database.begin().await?;
	let Some(row) = find_row(&txn, issue).await? else {
		return Ok(());
	};
	let Some((row, tickets)) = lock_issue(&txn, row.id).await? else {
		return Ok(());
	};
	if row.gone_at.is_some() {
		return Ok(());
	}
	let mut active: support_issues::ActiveModel = row.into();
	active.gone_at = Set(Some(Utc::now().fixed_offset()));
	active.gone_reason = Set(Some(reason.to_owned()));
	let row = active.update(&txn).await?;
	settle(&txn, row.id, &[]).await?;
	for ticket in tickets {
		events::write(
			&txn,
			ticket.id,
			None,
			EVENT_KIND,
			json!({ "action": "gone", "issue_id": row.id, "reason": reason })
		)
		.await?;
	}
	txn.commit().await?;
	attach_row(&row);
	Ok(())
}

async fn pull_request(
	state: &ApiState,
	url: &str,
	pr_state: &str,
	closes: &[IssueRef]
) -> SupportResult<()> {
	let linked = SupportIssues::find()
		.filter(support_issues::Column::PrUrl.eq(url))
		.all(&state.database)
		.await?;
	for row in linked {
		let still_closes = closes.iter().any(|issue| {
			row.number == Some(issue.number) && row.repo.eq_ignore_ascii_case(&issue.repo)
		});
		if still_closes {
			continue;
		}
		let mut active: support_issues::ActiveModel = row.into();
		active.pr_url = Set(None);
		active.pr_state = Set(None);
		let row = active.update(&state.database).await?;
		attach_row(&row);
	}
	for issue in closes {
		let Some(row) = find_row(&state.database, issue).await? else {
			continue;
		};
		if row.gone_at.is_some() {
			continue;
		}
		let other_open = row.pr_url.as_deref().is_some_and(|current| current != url)
			&& row.pr_state.as_deref() != Some("closed");
		if other_open && pr_state == "closed" {
			continue;
		}
		if row.pr_url.as_deref() == Some(url) && row.pr_state.as_deref() == Some(pr_state)
		{
			continue;
		}
		let mut active: support_issues::ActiveModel = row.into();
		active.pr_url = Set(Some(url.to_owned()));
		active.pr_state = Set(Some(pr_state.to_owned()));
		let row = active.update(&state.database).await?;
		attach_row(&row);
	}
	Ok(())
}

async fn rename(state: &ApiState, from: &str, to: &str) -> SupportResult<()> {
	if from == to {
		return Ok(());
	}
	let txn = state.database.begin().await?;
	for sql in [RENAME_ISSUES_SQL, RENAME_PROJECTS_SQL, RENAME_RELEASES_SQL] {
		txn.execute(Statement::from_sql_and_values(DbBackend::Postgres, sql, [
			from.into(),
			to.into()
		]))
		.await?;
	}
	txn.commit().await?;
	let renamed = SupportIssues::find()
		.filter(Expr::cust_with_values(
			"lower(support_issues.repo) = lower($1)",
			[to.to_owned()]
		))
		.all(&state.database)
		.await?;
	for row in &renamed {
		attach_row(row);
	}
	let repos = state.settings.get().support.github_repos.clone();
	if repos.iter().any(|repo| repo.eq_ignore_ascii_case(from)) {
		let mut seen = HashSet::new();
		let next: Vec<String> = repos
			.into_iter()
			.map(|repo| {
				if repo.eq_ignore_ascii_case(from) {
					to.to_owned()
				} else {
					repo
				}
			})
			.filter(|repo| seen.insert(repo.to_lowercase()))
			.collect();
		let mut extra = Map::new();
		extra.insert("from".to_owned(), json!(from));
		extra.insert("to".to_owned(), json!(to));
		history::system_change(
			state,
			json!({ "support": { "github_repos": next } }),
			"github_rename",
			extra
		)
		.await?;
	}
	Ok(())
}

async fn open_alerts(
	db: &impl ConnectionTrait,
	kind: &str
) -> Result<Vec<support_alerts::Model>, DbErr> {
	SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(kind))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.all(db)
		.await
}

async fn raise_once(state: &ApiState, kind: &str, data: Value) -> SupportResult<()> {
	if !open_alerts(&state.database, kind).await?.is_empty() {
		return Ok(());
	}
	let alert = alerts::raise(&state.database, kind, data).await?;
	alerts::announce(&state.support_runtime, &alert);
	Ok(())
}

async fn clear_alerts(state: &ApiState, kind: &str) -> SupportResult<()> {
	for alert in open_alerts(&state.database, kind).await? {
		let resolved = alerts::resolve(&state.database, alert).await?;
		alerts::announce(&state.support_runtime, &resolved);
	}
	Ok(())
}

async fn suspension(state: &ApiState, suspended: bool) -> SupportResult<()> {
	if suspended {
		raise_once(state, GITHUB_SUSPENDED, json!({})).await
	} else {
		clear_alerts(state, GITHUB_SUSPENDED).await
	}
}

pub(super) fn retry_after(
	error: &GitHubError,
	issue: &support_issues::Model
) -> Option<DateTime<FixedOffset>> {
	error
		.safe_to_retry()
		.then(|| next_retry(issue.created_at, Utc::now().fixed_offset()))
		.flatten()
}

/// Waits as long as the draft is old, so the gap doubles, and stops after a week.
fn next_retry(
	created_at: DateTime<FixedOffset>,
	now: DateTime<FixedOffset>
) -> Option<DateTime<FixedOffset>> {
	let age = now - created_at;
	(age < RETRY_FOR).then(|| now + age.clamp(FIRST_RETRY, SLOWEST_RETRY))
}

pub(super) async fn github_failed(state: &ApiState) {
	let failures = state.support_runtime.github().note_failure();
	if failures < FAILURES_BEFORE_ALERT {
		return;
	}
	if let Err(error) =
		raise_once(state, GITHUB_FAILING, json!({ "failures": failures })).await
	{
		tracing::warn!(%error, "couldn't raise the GitHub failure alert");
	}
}

pub(super) async fn github_worked(state: &ApiState) {
	state.support_runtime.github().note_success();
	if let Err(error) = clear_alerts(state, GITHUB_FAILING).await {
		tracing::warn!(%error, "couldn't clear the GitHub failure alert");
	}
}

pub(super) async fn hold(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>
) -> Result<support_tickets::Model, DbErr> {
	let from = ticket.status;
	if !matches!(
		from,
		SupportTicketStatus::Open | SupportTicketStatus::Pending
	) {
		return Ok(ticket);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(SupportTicketStatus::OnHold);
	active.updated_at = Set(Utc::now().fixed_offset());
	active.pending_since = Set(None);
	active.reminded_at = Set(None);
	active.greeting_hold_at = Set(None);
	let held = active.update(db).await?;
	events::write(
		db,
		held.id,
		actor,
		"status",
		json!({ "from": from, "to": SupportTicketStatus::OnHold, "reason": HELD_FOR_DRAFT })
	)
	.await?;
	Ok(held)
}

/// Ends the hold [`hold`] put on a ticket once none of its issues is a draft. A
/// ticket held for anything else stays on hold.
pub(super) async fn end_hold(
	db: &impl ConnectionTrait,
	kept: tracked::Reconciled,
	actor: Option<i32>
) -> Result<tracked::Reconciled, DbErr> {
	let ticket = &kept.ticket;
	let held = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq("status"))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
		.is_some_and(|event| event.data["reason"] == HELD_FOR_DRAFT);
	if !held || ticket.incident_id.is_some() || has_draft(db, ticket.id).await? {
		return Ok(kept);
	}
	snooze::end_hold(db, kept, actor, "issue_filed").await
}

pub(super) async fn has_draft(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(SupportTicketIssues::find()
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket_id))
		.filter(support_issues::Column::State.eq(SupportIssueState::Draft))
		.count(db)
		.await?
		> 0)
}

enum Outcome {
	Fine,
	Failed
}

async fn reconcile_row(state: &ApiState, row: &support_issues::Model) -> Outcome {
	let github = state.support_runtime.github();
	let Some(number) = row.number else {
		return Outcome::Fine;
	};
	let issue = IssueRef {
		repo: row.repo.clone(),
		number
	};
	let result: SupportResult<()> = async {
		match github.issue(&state.client, &row.repo, number).await {
			Ok(IssueLookup::Found(remote)) => {
				let next = remote_state(&remote);
				if next != row.state {
					sync_state(state, &issue, next, Some(remote.title)).await
				} else {
					retitle(state, &issue, &remote.title).await
				}
			}
			Ok(IssueLookup::Gone) => gone(state, &issue, GONE_DELETED).await,
			Ok(IssueLookup::Moved(location)) => {
				if let Some(renamed) =
					github
						.renamed_to(&state.client, &row.repo)
						.await
						.map_err(|error| SupportError::BadGateway(error.to_string()))?
				{
					return rename(state, &row.repo, &renamed).await;
				}
				match github
					.follow(&state.client, owner(&row.repo), &location)
					.await
					.map_err(|error| SupportError::BadGateway(error.to_string()))?
				{
					Followed::Found(remote) => match remote_of(&remote)
						.filter(|remote| same_owner(&row.repo, &remote.repo))
					{
						Some(to) => transfer(state, &issue, &to).await,
						None => gone(state, &issue, GONE_TRANSFERRED).await
					},
					Followed::Hidden => gone(state, &issue, GONE_TRANSFERRED).await
				}
			}
			Err(error) => Err(SupportError::BadGateway(error.to_string()))
		}
	}
	.await;
	match result {
		Ok(()) => Outcome::Fine,
		Err(SupportError::BadGateway(error)) => {
			tracing::warn!(
				error,
				repo = row.repo,
				number,
				"couldn't reconcile a GitHub issue"
			);
			Outcome::Failed
		}
		Err(error) => {
			tracing::warn!(%error, repo = row.repo, number, "couldn't apply a reconciled GitHub issue");
			Outcome::Fine
		}
	}
}

async fn reconcile(state: &ApiState) -> SupportResult<()> {
	if !state.support_runtime.github().configured() {
		return Ok(());
	}
	let since = (Utc::now() - RECENT_CLOSE).fixed_offset();
	let rows = SupportIssues::find()
		.filter(support_issues::Column::Number.is_not_null())
		.filter(support_issues::Column::GoneAt.is_null())
		.filter(support_issues::Column::State.ne(SupportIssueState::Draft))
		.filter(
			Condition::any()
				.add(support_issues::Column::State.eq(SupportIssueState::Open))
				.add(support_issues::Column::ClosedAt.gt(since))
		)
		.all(&state.database)
		.await?;
	if rows.is_empty() {
		return Ok(());
	}
	let mut failed = false;
	for row in &rows {
		if matches!(reconcile_row(state, row).await, Outcome::Failed) {
			failed = true;
		}
	}
	if failed {
		github_failed(state).await;
	} else {
		github_worked(state).await;
	}
	Ok(())
}

async fn sweep_crashed_filings(state: &ApiState) -> SupportResult<()> {
	let cutoff = (Utc::now() - FILING_WINDOW).fixed_offset();
	let stuck = SupportIssues::find()
		.filter(support_issues::Column::State.eq(SupportIssueState::Draft))
		.filter(support_issues::Column::DraftReason.is_null())
		.filter(support_issues::Column::Number.is_null())
		.filter(support_issues::Column::CreatedAt.lte(cutoff))
		.all(&state.database)
		.await?;
	for row in stuck {
		let txn = state.database.begin().await?;
		let Some((row, tickets)) = lock_issue(&txn, row.id).await? else {
			continue;
		};
		if row.draft_reason.is_some() || row.number.is_some() {
			continue;
		}
		let mut active: support_issues::ActiveModel = row.into();
		active.draft_reason = Set(Some(GITHUB_ERROR.to_owned()));
		let row = active.update(&txn).await?;
		let mut held = Vec::new();
		for ticket in tickets {
			events::write(
				&txn,
				ticket.id,
				None,
				EVENT_KIND,
				json!({
					"action": "draft",
					"issue_id": row.id,
					"repo": row.repo,
					"draft_reason": GITHUB_ERROR,
				})
			)
			.await?;
			held.push(hold(&txn, ticket, None).await?);
		}
		txn.commit().await?;
		for ticket in &held {
			state.support_runtime.staff_events().ticket_updated(ticket);
		}
		attach_row(&row);
	}
	Ok(())
}

async fn sweep_unfiled(state: &ApiState) -> SupportResult<()> {
	let stuck = SupportIssues::find()
		.filter(support_issues::Column::State.eq(SupportIssueState::Draft))
		.filter(support_issues::Column::DraftReason.eq(GITHUB_ERROR))
		.filter(support_issues::Column::GoneAt.is_null())
		.one(&state.database)
		.await?;
	match stuck {
		Some(_) => raise_once(state, ISSUE_NOT_FILED, json!({})).await,
		None => clear_alerts(state, ISSUE_NOT_FILED).await
	}
}

async fn sweep_questions(state: &ApiState) -> SupportResult<()> {
	let db = &state.database;
	let now = Utc::now();
	let reask = (now - REASK_AFTER).fixed_offset();
	SupportNeedsYou::update_many()
		.col_expr(
			support_needs_you::Column::ReaskedAt,
			Expr::value(now.fixed_offset())
		)
		.filter(support_needs_you::Column::Kind.eq(FIXED_VERSION))
		.filter(support_needs_you::Column::DoneAt.is_null())
		.filter(support_needs_you::Column::ReaskedAt.is_null())
		.filter(support_needs_you::Column::AskedAt.lte(reask))
		.exec(db)
		.await?;
	let late = (now - ALERT_AFTER).fixed_offset();
	let waiting = SupportNeedsYou::find()
		.filter(support_needs_you::Column::Kind.eq(FIXED_VERSION))
		.filter(support_needs_you::Column::DoneAt.is_null())
		.filter(support_needs_you::Column::AskedAt.lte(late))
		.all(db)
		.await?;
	let raised: HashSet<String> = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(FIXED_VERSION_UNANSWERED))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|alert| {
			alert
				.data
				.get("needs_you_id")
				.and_then(Value::as_str)
				.map(str::to_owned)
		})
		.collect();
	for item in waiting {
		if raised.contains(&item.id.to_string()) {
			continue;
		}
		let issue = match item.issue_id {
			Some(id) => SupportIssues::find_by_id(id).one(db).await?,
			None => None
		};
		let alert = alerts::raise(
			db,
			FIXED_VERSION_UNANSWERED,
			json!({
				"needs_you_id": item.id,
				"issue_id": item.issue_id,
				"project_id": item.project_id,
				"repo": issue.as_ref().map(|issue| issue.repo.clone()),
				"number": issue.as_ref().and_then(|issue| issue.number),
				"title": issue.as_ref().map(|issue| issue.title.clone()),
				"asked_at": item.asked_at,
			})
		)
		.await?;
		alerts::announce(&state.support_runtime, &alert);
	}
	for alert in open_alerts(db, FIXED_VERSION_UNANSWERED).await? {
		let Some(item_id) = alert
			.data
			.get("needs_you_id")
			.and_then(Value::as_str)
			.and_then(|id| id.parse::<Uuid>().ok())
		else {
			continue;
		};
		let open = SupportNeedsYou::find_by_id(item_id)
			.one(db)
			.await?
			.is_some_and(|item| item.done_at.is_none());
		if !open {
			let resolved = alerts::resolve(db, alert).await?;
			alerts::announce(&state.support_runtime, &resolved);
		}
	}
	Ok(())
}

async fn hourly(state: &ApiState) {
	if let Err(error) = reconcile(state).await {
		tracing::warn!(%error, "the GitHub issue reconciliation failed");
	}
	if let Err(error) = sweep_questions(state).await {
		tracing::warn!(%error, "the Needs you sweep failed");
	}
	match webhooks::purge(&state.database).await {
		Ok(removed) if removed > 0 =>
			tracing::debug!(removed, "old GitHub webhooks removed"),
		Ok(_) => {}
		Err(error) => tracing::warn!(%error, "couldn't remove old GitHub webhooks")
	}
}

pub(in crate::api) fn spawn_issue_sync(state: ApiState) {
	count_comment::start(&state);
	tokio::spawn(async move {
		webhooks::replay(&state).await;
		let mut ticker = tokio::time::interval(TICK);
		ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
		let mut last_hourly: Option<Instant> = None;
		loop {
			ticker.tick().await;
			if let Err(error) = sweep_crashed_filings(&state).await {
				tracing::warn!(%error, "the crashed issue filing sweep failed");
			}
			if let Err(error) = sweep_unfiled(&state).await {
				tracing::warn!(%error, "the unfiled issue check failed");
			}
			if let Err(error) = retry_filings(&state).await {
				tracing::warn!(%error, "retrying the failed GitHub filings failed");
			}
			if let Err(error) = issue_edits::retry_due(&state).await {
				tracing::warn!(%error, "the GitHub issue edit retry failed");
			}
			if let Err(error) = count_comment::tick(&state).await {
				tracing::warn!(%error, "the GitHub count comment check failed");
			}
			if last_hourly.is_none_or(|at| at.elapsed() >= HOURLY) {
				last_hourly = Some(Instant::now());
				hourly(&state).await;
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, Utc};
	use entities::sea_orm_active_enums::SupportIssueState;
	use serde_json::json;

	use super::{
		Change,
		IssueRef,
		Remote,
		closed_state,
		closing_refs,
		duplicate_of,
		next_retry,
		parse
	};

	fn issue(repo: &str, number: i32) -> IssueRef {
		IssueRef {
			repo: repo.to_owned(),
			number
		}
	}

	#[test]
	fn filing_retries_slow_down_and_stop_after_a_week() {
		let now = Utc::now().fixed_offset();
		let wait = |age| next_retry(now - age, now).map(|at| at - now);
		assert_eq!(wait(TimeDelta::zero()), Some(TimeDelta::minutes(2)));
		assert_eq!(wait(TimeDelta::minutes(30)), Some(TimeDelta::minutes(30)));
		assert_eq!(wait(TimeDelta::days(2)), Some(TimeDelta::hours(6)));
		assert_eq!(wait(TimeDelta::days(7)), None);
	}

	#[test]
	fn issue_closes_carry_the_reason() {
		let payload = json!({
			"action": "closed",
			"issue": { "number": 12, "title": "Crash", "state_reason": "not_planned" },
			"repository": { "full_name": "Polyfrost/PolyPlus" }
		});
		assert_eq!(parse("issues", &payload), Change::State {
			issue: issue("Polyfrost/PolyPlus", 12),
			state: SupportIssueState::ClosedNotPlanned,
			title: "Crash".to_owned()
		});
		assert_eq!(closed_state(None), SupportIssueState::ClosedCompleted);
		assert_eq!(
			closed_state(Some("duplicate")),
			SupportIssueState::ClosedDuplicate
		);
		let reopened = json!({
			"action": "reopened",
			"issue": { "number": 12, "title": "Crash" },
			"repository": { "full_name": "Polyfrost/PolyPlus" }
		});
		assert!(matches!(parse("issues", &reopened), Change::State {
			state: SupportIssueState::Open,
			..
		}));
		assert_eq!(
			parse("issues", &json!({ "action": "labeled" })),
			Change::Ignored
		);
	}

	#[test]
	fn transfers_inside_the_org_move_and_others_go() {
		let inside = json!({
			"action": "transferred",
			"issue": { "number": 3, "title": "Old" },
			"repository": { "full_name": "Polyfrost/PolyPlus" },
			"changes": {
				"new_repository": { "full_name": "Polyfrost/OneConfig" },
				"new_issue": {
					"number": 40,
					"title": "Moved",
					"state": "open",
					"html_url": "https://github.com/Polyfrost/OneConfig/issues/40"
				}
			}
		});
		assert_eq!(parse("issues", &inside), Change::Transferred {
			issue: issue("Polyfrost/PolyPlus", 3),
			to: Some(Remote {
				repo: "Polyfrost/OneConfig".to_owned(),
				number: 40,
				url: "https://github.com/Polyfrost/OneConfig/issues/40".to_owned(),
				title: "Moved".to_owned(),
				state: SupportIssueState::Open
			})
		});
		let outside = json!({
			"action": "transferred",
			"issue": { "number": 3 },
			"repository": { "full_name": "Polyfrost/PolyPlus" },
			"changes": {
				"new_repository": { "full_name": "someone/fork" },
				"new_issue": { "number": 1, "html_url": "https://github.com/someone/fork/issues/1" }
			}
		});
		assert_eq!(parse("issues", &outside), Change::Transferred {
			issue: issue("Polyfrost/PolyPlus", 3),
			to: None
		});
		let deleted = json!({
			"action": "deleted",
			"issue": { "number": 9 },
			"repository": { "full_name": "Polyfrost/PolyPlus" }
		});
		assert_eq!(parse("issues", &deleted), Change::Deleted {
			issue: issue("Polyfrost/PolyPlus", 9)
		});
	}

	#[test]
	fn renames_and_installation_events_parse() {
		let renamed = json!({
			"action": "renamed",
			"changes": { "repository": { "name": { "from": "PolyPlus" } } },
			"repository": { "full_name": "Polyfrost/Plus", "owner": { "login": "Polyfrost" } }
		});
		assert_eq!(parse("repository", &renamed), Change::Renamed {
			from: "Polyfrost/PolyPlus".to_owned(),
			to: "Polyfrost/Plus".to_owned()
		});
		assert_eq!(
			parse("installation", &json!({ "action": "suspend" })),
			Change::Suspended(true)
		);
		assert_eq!(
			parse("installation", &json!({ "action": "unsuspend" })),
			Change::Suspended(false)
		);
		assert_eq!(
			parse("issue_comment", &json!({ "action": "created" })),
			Change::Ignored
		);
	}

	#[test]
	fn pull_requests_link_the_issues_they_close() {
		let refs = closing_refs(
			"Polyfrost/PolyPlus",
			"Fixes #12, closes Polyfrost/OneConfig#4 and resolves \
			 https://github.com/Polyfrost/Hytils/issues/7. See #99. fixes #12"
		);
		assert_eq!(refs, vec![
			issue("Polyfrost/PolyPlus", 12),
			issue("Polyfrost/OneConfig", 4),
			issue("Polyfrost/Hytils", 7)
		]);
		let merged = json!({
			"action": "closed",
			"repository": { "full_name": "Polyfrost/PolyPlus" },
			"pull_request": {
				"html_url": "https://github.com/Polyfrost/PolyPlus/pull/5",
				"state": "closed",
				"merged": true,
				"body": "Fixes #12"
			}
		});
		assert_eq!(parse("pull_request", &merged), Change::PullRequest {
			url: "https://github.com/Polyfrost/PolyPlus/pull/5".to_owned(),
			state: "merged",
			closes: vec![issue("Polyfrost/PolyPlus", 12)]
		});
		let unrelated = json!({
			"action": "opened",
			"repository": { "full_name": "Polyfrost/PolyPlus" },
			"pull_request": { "html_url": "u", "state": "open", "body": "Refactor" }
		});
		assert_eq!(parse("pull_request", &unrelated), Change::Ignored);
	}

	#[test]
	fn the_duplicate_target_comes_from_the_last_closed_event() {
		let data = json!({ "repository": { "issue": { "timelineItems": { "nodes": [{
			"duplicateOf": {
				"__typename": "Issue",
				"number": 8,
				"url": "https://github.com/Polyfrost/PolyPlus/issues/8",
				"title": "Same crash",
				"state": "CLOSED",
				"stateReason": "COMPLETED",
				"repository": { "nameWithOwner": "Polyfrost/PolyPlus" }
			}
		}] } } } });
		assert_eq!(
			duplicate_of(&data),
			Some(Remote {
				repo: "Polyfrost/PolyPlus".to_owned(),
				number: 8,
				url: "https://github.com/Polyfrost/PolyPlus/issues/8".to_owned(),
				title: "Same crash".to_owned(),
				state: SupportIssueState::ClosedCompleted
			})
		);
		let pull = json!({ "repository": { "issue": { "timelineItems": { "nodes": [{
			"duplicateOf": { "__typename": "PullRequest" }
		}] } } } });
		assert_eq!(duplicate_of(&pull), None);
		let empty = json!({ "repository": { "issue": { "timelineItems": { "nodes": [{
			"duplicateOf": null
		}] } } } });
		assert_eq!(duplicate_of(&empty), None);
	}

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	#[tokio::test]
	async fn moving_a_duplicates_tickets_waits_for_an_edit_without_a_deadlock() {
		use std::time::Duration;

		use migrations::{Migrator, MigratorTrait};
		use sea_orm::{
			ConnectionTrait,
			Database,
			DbBackend,
			EntityTrait,
			Statement,
			TransactionTrait
		};
		use tokio::time::sleep;
		use uuid::Uuid;

		use super::{After, SupportIssues, lock_issue, move_tickets};
		use crate::api::support::releases;

		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let [contact, ticket, from, target] = [(); 4].map(|()| Uuid::new_v4());
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{contact}', \
			 '{contact}'); INSERT INTO support_tickets (id, contact_id, source, status) \
			 VALUES ('{ticket}', '{contact}', 'discord', 'open'); INSERT INTO \
			 support_issues (id, repo, number, title, state) VALUES ('{from}', \
			 'test/{from}', 1, 'Crash', 'closed_duplicate'), ('{target}', \
			 'test/{from}', 2, 'Crash', 'open'); INSERT INTO support_ticket_issues \
			 (ticket_id, issue_id) VALUES ('{ticket}', '{from}'); INSERT INTO \
			 support_tracked_issues (ticket_id, key) VALUES ('{ticket}', 'crash')"
		))
		.await
		.expect("test step");

		let edit = db.begin().await.expect("test step");
		releases::lock_ticket(&edit, ticket)
			.await
			.expect("test step");
		let mover = tokio::spawn({
			let db = db.clone();
			async move {
				let txn = db.begin().await.expect("test step");
				let (from, _) = lock_issue(&txn, from)
					.await
					.expect("test step")
					.expect("test step");
				let target = SupportIssues::find_by_id(target)
					.one(&txn)
					.await
					.expect("test step")
					.expect("test step");
				move_tickets(&txn, &from, &target, None, &mut After::default())
					.await
					.expect("test step");
				txn.commit().await.expect("test step");
			}
		});
		sleep(Duration::from_millis(300)).await;
		edit.execute_unprepared(&format!(
			"UPDATE support_tracked_issues SET issue_id = '{from}' WHERE ticket_id = \
			 '{ticket}'"
		))
		.await
		.expect("test step");
		edit.commit().await.expect("test step");
		mover.await.expect("test step");
		let moved: Uuid = db
			.query_one(Statement::from_sql_and_values(
				DbBackend::Postgres,
				"SELECT issue_id FROM support_tracked_issues WHERE ticket_id = $1",
				[ticket.into()]
			))
			.await
			.expect("test step")
			.expect("test step")
			.try_get("", "issue_id")
			.expect("test step");
		assert_eq!(moved, target);
	}

	#[tokio::test]
	async fn a_link_added_while_waiting_for_the_issue_is_locked_too() {
		use std::time::Duration;

		use migrations::{Migrator, MigratorTrait};
		use sea_orm::{ConnectionTrait, Database, TransactionTrait};
		use tokio::time::sleep;
		use uuid::Uuid;

		use super::{lock_issue, lock_row};
		use crate::api::support::releases;

		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let [contact, first, second, issue] = [(); 4].map(|()| Uuid::new_v4());
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{contact}', \
			 '{contact}'); INSERT INTO support_tickets (id, contact_id, source, status) \
			 VALUES ('{first}', '{contact}', 'discord', 'open'), ('{second}', \
			 '{contact}', 'discord', 'open'); INSERT INTO support_issues (id, repo, \
			 number, title, state) VALUES ('{issue}', 'test/{issue}', 1, 'Crash', \
			 'open'); INSERT INTO support_ticket_issues (ticket_id, issue_id) VALUES \
			 ('{first}', '{issue}')"
		))
		.await
		.expect("test step");

		let link = db.begin().await.expect("test step");
		releases::lock_ticket(&link, second)
			.await
			.expect("test step");
		lock_row(&link, issue).await.expect("test step");
		link.execute_unprepared(&format!(
			"INSERT INTO support_ticket_issues (ticket_id, issue_id) VALUES \
			 ('{second}', '{issue}')"
		))
		.await
		.expect("test step");
		let locker = tokio::spawn({
			let db = db.clone();
			async move {
				let txn = db.begin().await.expect("test step");
				let (_, tickets) = lock_issue(&txn, issue)
					.await
					.expect("test step")
					.expect("test step");
				let taken = db
					.execute_unprepared(&format!(
						"SELECT 1 FROM support_tickets WHERE id = '{second}' FOR UPDATE \
						 NOWAIT"
					))
					.await
					.is_err();
				txn.commit().await.expect("test step");
				(tickets.len(), taken)
			}
		});
		sleep(Duration::from_millis(300)).await;
		link.commit().await.expect("test step");
		assert_eq!(locker.await.expect("test step"), (2, true));
	}
}
