use std::{slice, time::Duration};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportIssueState},
	support_issues,
	support_messages,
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
	QuerySelect,
	Set,
	Statement,
	TransactionTrait,
	sea_query::OnConflict
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout;
use uuid::Uuid;

use crate::api::{
	ApiState,
	mcp::untrusted::{Source, wrap},
	support::{
		SupportError,
		SupportResult,
		agent::{
			AgentCaller,
			AgentTicketPath,
			drafts::{self, Act, draft_mode},
			require_category,
			require_on,
			tracked,
			turns::hold_turn
		},
		alerts,
		count_comment,
		events,
		github::{FoundIssue, GitHubError},
		issue_sync::{
			self,
			EVENT_KIND,
			GITHUB_ERROR,
			IssueRef,
			add_watches,
			find_or_create,
			find_row,
			issue_gone
		},
		player::announce_ticket,
		settings::AgentMode,
		staff::{
			issue_admin::remote_target,
			issues::{
				IssueError,
				IssueFields,
				NewIssue,
				clean,
				filing_in_progress,
				insert_pending,
				mark_filed,
				owner,
				prepare
			}
		},
		tracker::approved_workarounds_by_number
	}
};

pub(super) const ACTION: &str = "issue_linked";
const MODE_REASON: &str = "mode";
const CAP_REASON: &str = "cap";
const MAX_RESULTS: usize = 20;
const MAX_PULL_REQUESTS: usize = 5;
const PULL_REQUEST_WAIT: Duration = Duration::from_secs(5);
pub(super) const MAX_QUERY_CHARS: usize = 256;
const FILED_TODAY_SQL: &str =
	"SELECT count(*) AS n FROM support_issues WHERE agent_run_id IS NOT NULL AND \
	 created_by IS NULL AND lower(repo) = lower($1) AND filed_at >= date_trunc('day', \
	 now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'";

#[derive(Debug, FromQueryResult)]
struct Count {
	n: i64
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IssueSearch {
	repo: String,
	q: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IssueHit {
	number: u64,
	title: String,
	labels: Vec<String>,
	workaround: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PullHit {
	number: u64,
	title: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IssueHits {
	repo: String,
	items: Vec<IssueHit>,
	pull_requests: Vec<PullHit>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentFileIssue {
	turn_id: Uuid,
	repo: String,
	fields: IssueFields,
	key: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentLinkIssue {
	turn_id: Uuid,
	issue_id: Option<Uuid>,
	repo: Option<String>,
	number: Option<i32>,
	key: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentIssueResult {
	issue_id: Uuid,
	repo: String,
	number: Option<i32>,
	url: Option<String>,
	state: SupportIssueState,
	draft_reason: Option<String>,
	linked: bool,
	drafted: bool,
	workaround: Option<String>
}

impl AgentIssueResult {
	fn of(issue: &support_issues::Model, linked: bool, drafted: bool) -> Self {
		Self {
			issue_id: issue.id,
			repo: issue.repo.clone(),
			number: issue.number,
			url: issue.url.clone(),
			state: issue.state,
			draft_reason: issue.draft_reason.clone(),
			linked,
			drafted,
			workaround: None
		}
	}

	async fn with_workaround(mut self, db: &impl ConnectionTrait) -> Result<Self, DbErr> {
		if let Some(number) = self.number {
			self.workaround =
				approved_workarounds_by_number(db, &self.repo, vec![number])
					.await?
					.remove(&number);
		}
		Ok(self)
	}
}

pub(super) fn search_words(query: &str) -> SupportResult<String> {
	let words: Vec<&str> = query
		.split_whitespace()
		.filter(|word| !word.contains(':'))
		.collect();
	let joined = words.join(" ");
	if joined.is_empty() {
		return Err(SupportError::invalid("q needs at least one search word"));
	}
	if joined.chars().count() > MAX_QUERY_CHARS {
		return Err(SupportError::invalid(format!(
			"q can be at most {MAX_QUERY_CHARS} characters"
		)));
	}
	Ok(joined)
}

pub(super) fn github_error(error: GitHubError) -> IssueError {
	match error {
		GitHubError::NotConfigured => IssueError::NotConfigured,
		GitHubError::Status { status, .. } if status.as_u16() == 404 =>
			SupportError::NotFound.into(),
		error => {
			tracing::warn!(%error, "an agent GitHub read failed");
			IssueError::GitHubDown
		}
	}
}

fn hits(repo: &str, found: Vec<FoundIssue>) -> Vec<IssueHit> {
	let suffix = format!("/repos/{}", repo.to_lowercase());
	found
		.into_iter()
		.filter(|issue| issue.pull_request.is_none())
		.filter(|issue| issue.repository_url.to_lowercase().ends_with(&suffix))
		.take(MAX_RESULTS)
		.map(|issue| IssueHit {
			number: issue.number,
			title: wrap(Source::Github, &issue.title),
			labels: issue
				.labels
				.iter()
				.map(|label| wrap(Source::Github, &label.name))
				.collect(),
			workaround: None
		})
		.collect()
}

fn pull_hits(repo: &str, found: Vec<FoundIssue>) -> Vec<PullHit> {
	let suffix = format!("/repos/{}", repo.to_lowercase());
	found
		.into_iter()
		.filter(|pull| pull.pull_request.is_some())
		.filter(|pull| pull.repository_url.to_lowercase().ends_with(&suffix))
		.map(|pull| PullHit {
			number: pull.number,
			title: wrap(Source::Github, &pull.title)
		})
		.collect()
}

fn agent_owned(ticket: &support_tickets::Model) -> SupportResult<()> {
	if ticket.assignment == Some(SupportAssignment::Agent) {
		return Ok(());
	}
	Err(if ticket.info_gathering_since.is_some() {
		SupportError::conflict(
			"gathering_only",
			"Only replies, requests and notes are allowed while gathering info"
		)
	} else {
		SupportError::conflict("not_agent_owned", "The agent doesn't own this ticket")
	})
}

pub(in crate::api::support) async fn filed_today(
	db: &impl ConnectionTrait,
	repo: &str
) -> Result<u64, DbErr> {
	let count = Count::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		FILED_TODAY_SQL,
		[repo.into()]
	))
	.one(db)
	.await?
	.map_or(0, |count| count.n);
	Ok(u64::try_from(count).unwrap_or(0))
}

async fn link_row(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	issue: &support_issues::Model,
	run_id: Uuid
) -> Result<bool, DbErr> {
	let inserted = SupportTicketIssues::insert(support_ticket_issues::ActiveModel {
		ticket_id: Set(ticket_id),
		issue_id: Set(issue.id),
		linked_by: Set(None),
		agent_run_id: Set(Some(run_id)),
		created_at: Set(Utc::now().fixed_offset()),
		after_fix_at: Set(None)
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
	Ok(inserted > 0)
}

async fn issue_event(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	action: &str,
	issue: &support_issues::Model,
	run_id: Uuid
) -> Result<(), DbErr> {
	events::write(
		db,
		ticket_id,
		None,
		EVENT_KIND,
		json!({
			"action": action,
			"issue_id": issue.id,
			"repo": issue.repo,
			"number": issue.number,
			"url": issue.url,
			"draft_reason": issue.draft_reason,
			"by": "agent",
			"run_id": run_id,
		})
	)
	.await?;
	Ok(())
}

async fn effects(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	issue: &support_issues::Model
) -> Result<(support_tickets::Model, Vec<Uuid>), DbErr> {
	if issue.gone_at.is_some() {
		return Ok((ticket, Vec::new()));
	}
	match issue.state {
		SupportIssueState::Draft =>
			Ok((issue_sync::hold(db, ticket, None).await?, Vec::new())),
		SupportIssueState::ClosedCompleted if issue.fixed_in_version.is_some() => {
			let added = add_watches(db, issue, slice::from_ref(&ticket), None).await?;
			let fire = issue_sync::shipped_watches(db, issue, added).await?;
			Ok((ticket, fire))
		}
		_ => Ok((ticket, Vec::new()))
	}
}

fn has_effect(issue: &support_issues::Model) -> bool {
	issue.gone_at.is_none()
		&& match issue.state {
			SupportIssueState::Draft => true,
			SupportIssueState::ClosedCompleted => issue.fixed_in_version.is_some(),
			_ => false
		}
}

fn queued_on(draft: &support_messages::Model, issue_id: Uuid) -> bool {
	draft
		.draft_actions
		.as_ref()
		.and_then(|value| value.get("actions"))
		.and_then(Value::as_array)
		.is_some_and(|actions| {
			actions.iter().any(|action| {
				action.get("kind").and_then(Value::as_str) == Some(ACTION)
					&& action
						.get("issue_id")
						.and_then(Value::as_str)
						.and_then(|id| Uuid::parse_str(id).ok())
						== Some(issue_id)
			})
		})
}

pub(super) async fn queued(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	action: &Value
) -> Result<(support_tickets::Model, Vec<Uuid>), DbErr> {
	let Some(issue_id) = action
		.get("issue_id")
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok())
	else {
		return Ok((ticket, Vec::new()));
	};
	let linked = SupportTicketIssues::find()
		.filter(support_ticket_issues::Column::TicketId.eq(ticket.id))
		.filter(support_ticket_issues::Column::IssueId.eq(issue_id))
		.count(db)
		.await?;
	if linked == 0 {
		return Ok((ticket, Vec::new()));
	}
	match SupportIssues::find_by_id(issue_id).one(db).await? {
		Some(issue) => effects(db, ticket, &issue).await,
		None => Ok((ticket, Vec::new()))
	}
}

async fn after_hold(
	state: &ApiState,
	before: &support_tickets::Model,
	ticket: &support_tickets::Model,
	attached: bool
) {
	let moved = before.status != ticket.status;
	if moved || attached {
		state.support_runtime.staff_events().ticket_updated(ticket);
	}
	if !moved {
		return;
	}
	let user = match owner(&state.database, ticket).await {
		Ok((_, user)) => user,
		Err(error) => {
			tracing::warn!(%error, ticket_id = %ticket.id, "couldn't load the ticket's player");
			None
		}
	};
	if let Some(user) = &user {
		announce_ticket(state, user, ticket).await;
	}
}

pub(super) fn search_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentSearchIssues")
		.summary("Search open issues")
		.description(
			"Open GitHub issues in an allowlisted repo (`422 repo_not_allowed`), filed \
			 by support or not, best match first, at most 20. Only `number`, `title`, \
			 `labels` and `workaround` (the issue's staff-approved workaround for the \
			 bug-filed reply, or null), never bodies or comments. Titles and labels \
			 come wrapped as `<untrusted source=\"github\">`. Search qualifiers in `q` (anything with a \
			 `:`) are dropped. `pull_requests` has the number and title of open pull \
			 requests that match, at most 5: a fix may be on its way. A ticket can't be \
			 linked to one. It's empty when that search fails. `503 github_not_configured` while the GitHub app isn't \
			 set up, `502 github_unavailable` when GitHub can't be reached."
		)
		.tag("support-agent")
}

pub(super) async fn search(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Query(query): Query<IssueSearch>
) -> Result<Json<IssueHits>, IssueError> {
	let repo = issue_sync::require_repo(&state, &query.repo).await?;
	let words = search_words(&query.q)?;
	let github = state.support_runtime.github();
	if !github.configured() {
		return Err(IssueError::NotConfigured);
	}
	let found = github
		.search::<FoundIssue>(
			&state.client,
			&repo,
			"issues",
			&format!("repo:{repo} is:issue is:open {words}"),
			MAX_RESULTS
		)
		.await
		.map_err(github_error)?;
	// Runs second and with a short limit, so it can't cost the agent the issues.
	let pull_query = format!("repo:{repo} is:pr is:open {words}");
	let pulls = github.search::<FoundIssue>(
		&state.client,
		&repo,
		"issues",
		&pull_query,
		MAX_PULL_REQUESTS
	);
	let pulls = match timeout(PULL_REQUEST_WAIT, pulls).await {
		Ok(Ok(page)) => pull_hits(&repo, page.items),
		Ok(Err(error)) => {
			tracing::warn!(%error, repo, "couldn't search the open pull requests");
			Vec::new()
		}
		Err(_) => {
			tracing::warn!(repo, "the open pull request search took too long");
			Vec::new()
		}
	};
	let mut items = hits(&repo, found.items);
	let numbers = items
		.iter()
		.filter_map(|hit| i32::try_from(hit.number).ok())
		.collect();
	let mut workarounds =
		approved_workarounds_by_number(&state.database, &repo, numbers).await?;
	for hit in &mut items {
		hit.workaround = i32::try_from(hit.number)
			.ok()
			.and_then(|number| workarounds.remove(&number));
	}
	Ok(Json(IssueHits {
		items,
		pull_requests: pulls,
		repo
	}))
}

pub(super) fn file_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentFileIssue")
		.summary("File a bug issue")
		.description(
			"Files a GitHub issue from the template fields in an allowlisted repo (`422 \
			 repo_not_allowed`) and links the ticket to it. The backend renders the \
			 body and checks every field for personal data first (`422 personal_data` \
			 names the field). The ticket doesn't resolve on its own: resolve it as \
			 `bug_filed` once the issue is filed. The issue is saved as a draft instead \
			 when the ticket or the issue's project is in shadow or draft mode \
			 (`draft_reason: mode`), or when the agent already filed \
			 `support.issues.daily_cap` issues in the repo today (`draft_reason: cap`); \
			 the ticket then goes `on_hold`, in shadow and draft only once staff send \
			 the turn's draft (`drafted`). When GitHub refuses, is down or the app \
			 isn't set up, the issue is saved as a draft (`draft_reason: \
			 github_error`), the ticket goes `on_hold`, and the route answers `502 \
			 github_unavailable` with the draft's `issue_id`. `409 issue_filing` while \
			 another filing for the ticket runs, `409 reply_first` in shadow and draft \
			 until the turn has a reply, `409 turn_stale`, `409 gathering_only`, `409 \
			 not_agent_owned`, `409 category_first` as for a reply, `403` when the \
			 agent is off for the repo's bug issues. `key` attaches the issue to that \
			 tracked issue (`support_agent_issues`), creating it `open` when new, which \
			 a resolved or closed ticket refuses (`409 resolved`)."
		)
		.tag("support-agent")
}

pub(super) async fn file(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentFileIssue>
) -> Result<(StatusCode, Json<AgentIssueResult>), IssueError> {
	state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let repo = issue_sync::require_repo(&state, &body.repo).await?;
	let fields = clean(body.fields)?;
	let key = body.key.as_deref().map(tracked::clean_key).transpose()?;
	let ticket = SupportTickets::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let prepared = prepare(&state, &ticket, &repo, fields).await?;
	let github = state.support_runtime.github();

	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, body.turn_id).await?;
	let ticket = held.ticket;
	agent_owned(&ticket)?;
	let mode = require_on(&settings, &ticket)?;
	require_category(&settings, &ticket, mode)?;
	let act = drafts::act(&txn, mode, &held.turn).await?;
	if filing_in_progress(&txn, ticket.id).await? {
		return Err(SupportError::conflict(
			"issue_filing",
			"An issue for this ticket is being filed right now"
		)
		.into());
	}
	let project_mode = settings.support_agent.issue_mode(prepared.project_id);
	if project_mode == AgentMode::Off {
		return Err(SupportError::Forbidden(
			"The support agent is off for bug issues in this repository"
		)
		.into());
	}
	let draft_reason = if matches!(act, Act::Draft(_)) || draft_mode(project_mode) {
		Some(MODE_REASON)
	} else if filed_today(&txn, &repo).await?
		>= u64::from(settings.support.issues.daily_cap)
	{
		Some(CAP_REASON)
	} else if !github.configured() {
		Some(GITHUB_ERROR)
	} else {
		None
	};
	let issue = insert_pending(&txn, NewIssue {
		project_id: prepared.project_id,
		repo: &repo,
		title: &prepared.title,
		fields: prepared.fields,
		created_by: None,
		agent_run_id: Some(caller.run_id),
		draft_reason,
		body_ticket_id: Some(ticket.id)
	})
	.await?;
	link_row(&txn, ticket.id, &issue, caller.run_id).await?;
	let before = ticket.clone();
	let ticket = match &key {
		Some(key) => tracked::attach(&txn, ticket, key, issue.id).await?.ticket,
		None => ticket
	};

	if let Some(reason) = draft_reason {
		issue_event(&txn, ticket.id, "draft", &issue, caller.run_id).await?;
		let (ticket, drafted) = match &act {
			Act::Draft(draft) => {
				drafts::queue(
					&txn,
					draft,
					json!({ "kind": ACTION, "issue_id": issue.id })
				)
				.await?;
				(ticket, true)
			}
			Act::Now => (issue_sync::hold(&txn, ticket, None).await?, false)
		};
		txn.commit().await?;
		after_hold(&state, &before, &ticket, key.is_some()).await;
		issue_sync::tracker_attach(&issue.repo, issue.number);
		if reason == GITHUB_ERROR {
			return Err(IssueError::GitHubUnavailable { issue_id: issue.id });
		}
		return Ok((
			StatusCode::CREATED,
			Json(AgentIssueResult::of(&issue, true, drafted))
		));
	}
	txn.commit().await?;
	after_hold(&state, &before, &ticket, key.is_some()).await;

	let filed = github
		.create_issue(
			&state.client,
			&repo,
			&prepared.github_title,
			&prepared.body
		)
		.await;
	match filed {
		Ok(created) => {
			issue_sync::github_worked(&state).await;
			let recorded: SupportResult<support_issues::Model> = async {
				let txn = state.database.begin().await?;
				let (locked, _) = issue_sync::lock_issue(&txn, issue.id)
					.await?
					.ok_or(SupportError::NotFound)?;
				let issue = mark_filed(&txn, locked, &created).await?;
				issue_event(&txn, ticket.id, "filed", &issue, caller.run_id).await?;
				txn.commit().await?;
				Ok(issue)
			}
			.await;
			match recorded {
				Ok(filed) => {
					state.support_runtime.staff_events().ticket_updated(&ticket);
					issue_sync::tracker_attach(&filed.repo, filed.number);
					Ok((
						StatusCode::CREATED,
						Json(AgentIssueResult::of(&filed, true, false))
					))
				}
				Err(error) => {
					tracing::error!(
						%error,
						issue_id = %issue.id,
						repo,
						number = created.number,
						url = created.html_url,
						"the agent's GitHub issue was filed but its row is still a draft"
					);
					Err(IssueError::FiledNotRecorded {
						issue_id: issue.id,
						number: created.number,
						url: created.html_url
					})
				}
			}
		}
		Err(error) => {
			tracing::warn!(%error, repo, "the agent's GitHub filing failed");
			issue_sync::github_failed(&state).await;
			let txn = state.database.begin().await?;
			let (locked, tickets) = issue_sync::lock_issue(&txn, issue.id)
				.await?
				.ok_or(SupportError::NotFound)?;
			let retry_at = issue_sync::retry_after(&error, &locked);
			let mut active: support_issues::ActiveModel = locked.into();
			active.draft_reason = Set(Some(GITHUB_ERROR.to_owned()));
			active.retry_at = Set(retry_at);
			let issue = active.update(&txn).await?;
			// Staff can unlink the ticket while GitHub is called.
			let mut held = None;
			if let Some(before) =
				tickets.into_iter().find(|linked| linked.id == ticket.id)
			{
				issue_event(&txn, ticket.id, "draft", &issue, caller.run_id).await?;
				let ticket = issue_sync::hold(&txn, before.clone(), None).await?;
				held = Some((before, ticket));
			}
			txn.commit().await?;
			if let Some((before, ticket)) = &held {
				after_hold(&state, before, ticket, false).await;
			}
			Err(IssueError::GitHubUnavailable { issue_id: issue.id })
		}
	}
}

pub(super) fn link_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentLinkIssue")
		.summary("Link the ticket to an existing issue")
		.description(
			"Takes `issue_id` for a support issue row, or `repo` and `number` for any \
			 issue in an allowlisted repo (`422 repo_not_allowed`); a GitHub issue with \
			 no row yet gets one, read from GitHub (`503 github_not_configured`, `502 \
			 github_unavailable`). Linking a ticket that's already linked answers \
			 `linked: false` and applies any missing effect below again. On a draft \
			 issue the ticket goes `on_hold`; on an issue closed as completed with its \
			 fixed version set, the ticket gets a release watch. In shadow and draft \
			 modes those wait with the turn's draft (`drafted`, `409 reply_first` until \
			 the turn has one). `409 category_first` as for a reply. The ticket doesn't \
			 resolve on its own: resolve it as `bug_filed` when the issue is open. \
			 `workaround` is the issue's staff-approved workaround for the bug-filed \
			 reply, or null. Five tickets linked to one issue within 24 hours raise an \
			 incident candidate. `key` attaches the issue to that tracked issue \
			 (`support_agent_issues`), creating it `open` when new, which a resolved or \
			 closed ticket refuses (`409 resolved`). `409 issue_gone` when the issue is \
			 gone from GitHub, `409 turn_stale`, `409 gathering_only`, `409 \
			 not_agent_owned`."
		)
		.tag("support-agent")
}

pub(super) async fn link(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentLinkIssue>
) -> Result<Json<AgentIssueResult>, IssueError> {
	let settings = state.settings.get();
	let key = body.key.as_deref().map(tracked::clean_key).transpose()?;
	let issue_id = match (body.issue_id, body.repo.as_deref(), body.number) {
		(Some(issue_id), ..) => issue_id,
		(None, Some(repo), Some(number)) => {
			let repo = issue_sync::require_repo(&state, repo).await?;
			let key = IssueRef {
				repo: repo.clone(),
				number
			};
			match find_row(&state.database, &key).await? {
				Some(found) => found.id,
				None => {
					let remote = remote_target(&state, &repo, number).await?;
					let txn = state.database.begin().await?;
					let ticket = SupportTickets::find_by_id(path.id)
						.one(&txn)
						.await?
						.ok_or(SupportError::NotFound)?;
					let created = find_or_create(
						&txn,
						&remote,
						ticket.project_ids.first().copied()
					)
					.await?;
					txn.commit().await?;
					issue_sync::tracker_attach(&created.repo, created.number);
					created.id
				}
			}
		}
		_ => return Err(SupportError::invalid("Send issue_id, or repo and number").into())
	};

	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, body.turn_id).await?;
	let ticket = held.ticket;
	agent_owned(&ticket)?;
	let mode = require_on(&settings, &ticket)?;
	require_category(&settings, &ticket, mode)?;
	let act = drafts::act(&txn, mode, &held.turn).await?;
	let issue = SupportIssues::find_by_id(issue_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if issue.gone_at.is_some() {
		return Err(issue_gone().into());
	}
	let linked = link_row(&txn, ticket.id, &issue, caller.run_id).await?;
	let before = ticket.clone();
	let ticket = match &key {
		Some(key) => tracked::attach(&txn, ticket, key, issue.id).await?.ticket,
		None => ticket
	};
	let reported = issue_sync::after_fix(&txn, &issue, &ticket, !linked, None).await?;
	if !linked {
		let mut fire = Vec::new();
		let (ticket, drafted) = match &act {
			Act::Draft(draft) if has_effect(&issue) => {
				if !queued_on(draft, issue.id) {
					drafts::queue(
						&txn,
						draft,
						json!({ "kind": ACTION, "issue_id": issue.id })
					)
					.await?;
				}
				(ticket, true)
			}
			Act::Draft(_) => (ticket, false),
			Act::Now => {
				let (ticket, added) = effects(&txn, ticket, &issue).await?;
				fire = added;
				(ticket, false)
			}
		};
		txn.commit().await?;
		if let Some(reported) = reported {
			reported.announce(&state).await;
		}
		after_hold(&state, &before, &ticket, key.is_some()).await;
		issue_sync::fire_watches(&state, &fire).await;
		let result = AgentIssueResult::of(&issue, false, drafted)
			.with_workaround(&state.database)
			.await?;
		return Ok(Json(result));
	}
	issue_event(&txn, ticket.id, "linked", &issue, caller.run_id).await?;
	let mut fire = Vec::new();
	let (ticket, drafted) = match &act {
		Act::Draft(draft) => {
			drafts::queue(&txn, draft, json!({ "kind": ACTION, "issue_id": issue.id }))
				.await?;
			(ticket, true)
		}
		Act::Now => {
			let (ticket, added) = effects(&txn, ticket, &issue).await?;
			fire = added;
			(ticket, false)
		}
	};
	let candidate = alerts::issue_candidate(&txn, &issue).await?;
	txn.commit().await?;
	if let Some(alert) = &candidate {
		alerts::announce(&state.support_runtime, alert);
	}
	match reported {
		Some(reported) => reported.announce(&state).await,
		None => count_comment::kick()
	}
	after_hold(&state, &before, &ticket, true).await;
	issue_sync::fire_watches(&state, &fire).await;
	issue_sync::tracker_attach(&issue.repo, issue.number);
	let result = AgentIssueResult::of(&issue, true, drafted)
		.with_workaround(&state.database)
		.await?;
	Ok(Json(result))
}

#[cfg(test)]
mod tests {
	use serde_json::{from_value, json};

	use super::{FoundIssue, hits, pull_hits};

	#[test]
	fn issues_and_pull_requests_stay_apart() {
		let found = || -> Vec<FoundIssue> {
			from_value(json!([
				{
					"number": 12,
					"title": "Crash on start",
					"repository_url": "https://api.github.com/repos/Polyfrost/Polydium"
				},
				{
					"number": 13,
					"title": "Fix the crash",
					"repository_url": "https://api.github.com/repos/Polyfrost/Polydium",
					"pull_request": {}
				},
				{
					"number": 14,
					"title": "Another repo",
					"repository_url": "https://api.github.com/repos/Polyfrost/OneConfig",
					"pull_request": {}
				}
			]))
			.expect("the fixture parses")
		};
		let issues: Vec<u64> = hits("polyfrost/polydium", found())
			.iter()
			.map(|hit| hit.number)
			.collect();
		let pulls: Vec<u64> = pull_hits("polyfrost/polydium", found())
			.iter()
			.map(|hit| hit.number)
			.collect();
		assert_eq!(issues, [12]);
		assert_eq!(pulls, [13]);
	}
}
