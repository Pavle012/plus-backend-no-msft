use std::{
	collections::{HashMap, HashSet},
	slice,
	sync::{LazyLock, Mutex, PoisonError}
};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with, put_with}
	},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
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
	support_contacts,
	support_issues,
	support_messages,
	support_needs_you,
	support_projects,
	support_release_watches,
	support_ticket_issues,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	ModelTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::{Expr, OnConflict}
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::issues::{
	IssueError,
	IssueFields,
	check_personal,
	clean,
	issue_event,
	mark_filed,
	neutralize,
	owner,
	panel_origin,
	render,
	resolve_filed,
	scrub_fields,
	ticket_blocklist
};
use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		agent::{issues::filed_today, ticket_mode, tracked},
		alerts,
		count_comment,
		events,
		github::{GitHubStatus, IssueLookup},
		issue_sync::{
			self,
			After,
			DUPLICATE_OF,
			EVENT_KIND,
			FIXED_VERSION,
			GITHUB_ERROR,
			IssueRef,
			add_watches,
			find_or_create,
			find_row,
			hold,
			issue_gone,
			linked_tickets,
			lock_issue,
			move_tickets,
			remote_of,
			settle
		},
		messages::{self, NewMessage},
		ownership::{self, Owner},
		player::{announce_messages, announce_ticket},
		read_log::{self, Reach},
		releases::SOURCE_BUNDLES,
		settings::AgentMode,
		snooze,
		staff::access::{
			APPEAL,
			ManageGate,
			Need,
			Ownership,
			StaffGate,
			SupportStaff,
			maintained_projects,
			ownership_of
		}
	}
};

type FixGate = StaffGate<{ perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;
type ListGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;

const MAX_LISTED: u64 = 500;
const MAX_SEARCH_CHARS: usize = 200;
const LIST_ROUTE: &str = "GET /admin/support/issues";
const MAX_SIMILAR: usize = 3;
const RETRY_BATCH: u64 = 20;
const LATER: TimeDelta = TimeDelta::hours(1);
const SIMILAR_AT: f64 = 0.3;
const DUPLICATE_AT: f64 = 0.6;
const MIN_WORD_CHARS: usize = 3;
const MAX_VERSION_CHARS: usize = 64;
const STOP_WORDS: &[&str] = &[
	"the", "and", "with", "when", "for", "not", "from", "that", "this", "after", "while",
	"does", "doesn", "don", "can", "into", "are", "was", "has", "have"
];

static FILING: LazyLock<Mutex<HashSet<Uuid>>> =
	LazyLock::new(|| Mutex::new(HashSet::new()));

struct FilingGuard(Uuid);

impl FilingGuard {
	fn take(id: Uuid) -> Option<Self> {
		FILING
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(id)
			// Built only on success: dropping a guard here would lock `FILING` again.
			.then(|| Self(id))
	}
}

impl Drop for FilingGuard {
	fn drop(&mut self) {
		FILING
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&self.0);
	}
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/admin/support/issues", get_with(list, list_doc))
		.api_route(
			"/admin/support/issues/{id}",
			put_with(update, update_doc).delete_with(discard, discard_doc)
		)
		.api_route(
			"/admin/support/issues/{id}/file",
			post_with(file_draft, file_draft_doc)
		)
		.api_route(
			"/admin/support/issues/{id}/tickets/{ticket_id}",
			post_with(link, link_doc).delete_with(unlink, unlink_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/issue-link",
			post_with(link_existing, link_existing_doc)
		)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IssuePath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IssueTicketPath {
	id: Uuid,
	ticket_id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IssueQuery {
	state: Option<SupportIssueState>,
	project: Option<Uuid>,
	repo: Option<String>,
	q: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IssueTarget {
	repo: String,
	number: i32
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IssueUpdate {
	fields: Option<IssueFields>,
	fixed_in_version: Option<String>,
	mod_id: Option<String>,
	duplicate_of: Option<IssueTarget>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LinkBody {
	issue_id: Option<Uuid>,
	repo: Option<String>,
	number: Option<i32>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct SimilarIssue {
	issue_id: Uuid,
	number: i32,
	title: String,
	state: SupportIssueState,
	ticket_count: usize,
	note: Option<String>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct Delivery {
	released: bool,
	told: usize,
	total: usize,
	note: Option<String>,
	done_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum FiledBy {
	Agent,
	Staff
}

impl FiledBy {
	fn of(issue: &support_issues::Model) -> Option<Self> {
		issue.filed_at?;
		match (issue.created_by, issue.agent_run_id) {
			(Some(_), _) => Some(Self::Staff),
			(None, Some(_)) => Some(Self::Agent),
			(None, None) => None
		}
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct IssueRow {
	pub(super) id: Uuid,
	project_id: Option<Uuid>,
	repo: String,
	number: Option<i32>,
	url: Option<String>,
	title: String,
	state: SupportIssueState,
	draft_reason: Option<String>,
	fields: Value,
	created_at: DateTime<FixedOffset>,
	filed_at: Option<DateTime<FixedOffset>>,
	filed_by: Option<FiledBy>,
	closed_at: Option<DateTime<FixedOffset>>,
	duplicate_of: Option<Uuid>,
	fixed_in_version: Option<String>,
	fixed_mod_id: Option<String>,
	pr_url: Option<String>,
	pr_state: Option<String>,
	gone_at: Option<DateTime<FixedOffset>>,
	gone_reason: Option<String>,
	ticket_count: usize,
	ticket_ids: Vec<Uuid>,
	ticket_numbers: Vec<i64>,
	contact_names: Vec<String>,
	possible_duplicate: Option<SimilarIssue>,
	similar: Vec<SimilarIssue>,
	delivery: Option<Delivery>,
	draft_mode: Option<AgentMode>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IssuePage {
	items: Vec<IssueRow>,
	github: GitHubStatus
}

fn words(text: &str) -> HashSet<String> {
	text.split(|ch: char| !ch.is_alphanumeric())
		.map(str::to_lowercase)
		.filter(|word| word.chars().count() >= MIN_WORD_CHARS)
		.filter(|word| !STOP_WORDS.contains(&word.as_str()))
		.collect()
}

fn similarity(left: &HashSet<String>, right: &HashSet<String>) -> f64 {
	if left.is_empty() || right.is_empty() {
		return 0.0;
	}
	let shared = left.intersection(right).count();
	let all = left.union(right).count();
	shared as f64 / all as f64
}

struct Context {
	links: HashMap<Uuid, Vec<support_tickets::Model>>,
	names: HashMap<Uuid, String>,
	watches: Vec<support_release_watches::Model>,
	candidates: Vec<support_issues::Model>,
	counts: HashMap<Uuid, usize>
}

async fn context(
	db: &impl ConnectionTrait,
	issues: &[support_issues::Model],
	sees_appeals: bool
) -> Result<Context, DbErr> {
	let draft_repos: Vec<String> = issues
		.iter()
		.filter(|issue| issue.state == SupportIssueState::Draft)
		.map(|issue| issue.repo.to_lowercase())
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let candidates = if draft_repos.is_empty() {
		Vec::new()
	} else {
		SupportIssues::find()
			.filter(support_issues::Column::State.eq(SupportIssueState::Open))
			.filter(support_issues::Column::Number.is_not_null())
			.filter(support_issues::Column::GoneAt.is_null())
			.filter(Expr::cust_with_values(
				"lower(support_issues.repo) = ANY($1)",
				[draft_repos]
			))
			.all(db)
			.await?
	};
	let mut ids: Vec<Uuid> = issues.iter().map(|issue| issue.id).collect();
	ids.extend(candidates.iter().map(|issue| issue.id));
	let pairs: Vec<(Uuid, Uuid)> = SupportTicketIssues::find()
		.select_only()
		.columns([
			support_ticket_issues::Column::IssueId,
			support_ticket_issues::Column::TicketId
		])
		.filter(support_ticket_issues::Column::IssueId.is_in(ids))
		.into_tuple()
		.all(db)
		.await?;
	let appeals: HashSet<Uuid> = if sees_appeals || pairs.is_empty() {
		HashSet::new()
	} else {
		SupportTickets::find()
			.select_only()
			.column(support_tickets::Column::Id)
			.filter(
				support_tickets::Column::Id
					.is_in(pairs.iter().map(|(_, ticket_id)| *ticket_id))
			)
			.filter(support_tickets::Column::Category.eq(APPEAL))
			.into_tuple::<Uuid>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	let mut counts: HashMap<Uuid, usize> = HashMap::new();
	for (issue_id, ticket_id) in &pairs {
		if !appeals.contains(ticket_id) {
			*counts.entry(*issue_id).or_default() += 1;
		}
	}
	let shown: HashSet<Uuid> = issues.iter().map(|issue| issue.id).collect();
	let ticket_ids: Vec<Uuid> = pairs
		.iter()
		.filter(|(issue_id, _)| shown.contains(issue_id))
		.map(|(_, ticket_id)| *ticket_id)
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let tickets: HashMap<Uuid, support_tickets::Model> = if ticket_ids.is_empty() {
		HashMap::new()
	} else {
		SupportTickets::find()
			.filter(support_tickets::Column::Id.is_in(ticket_ids.clone()))
			.all(db)
			.await?
			.into_iter()
			.map(|ticket| (ticket.id, ticket))
			.collect()
	};
	let contact_ids: Vec<Uuid> =
		tickets.values().map(|ticket| ticket.contact_id).collect();
	let names: HashMap<Uuid, String> = if contact_ids.is_empty() {
		HashMap::new()
	} else {
		SupportContacts::find()
			.filter(support_contacts::Column::Id.is_in(contact_ids))
			.all(db)
			.await?
			.into_iter()
			.map(|contact| (contact.id, contact.display_name))
			.collect()
	};
	let watches = if ticket_ids.is_empty() {
		Vec::new()
	} else {
		SupportReleaseWatches::find()
			.filter(support_release_watches::Column::TicketId.is_in(ticket_ids))
			.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
			.all(db)
			.await?
	};
	let mut links: HashMap<Uuid, Vec<support_tickets::Model>> = HashMap::new();
	for (issue_id, ticket_id) in pairs {
		if let Some(ticket) = tickets.get(&ticket_id) {
			links.entry(issue_id).or_default().push(ticket.clone());
		}
	}
	for list in links.values_mut() {
		list.sort_by_key(|ticket| ticket.number);
	}
	Ok(Context {
		links,
		names,
		watches,
		candidates,
		counts
	})
}

fn similar_to(
	issue: &support_issues::Model,
	context: &Context
) -> Vec<(f64, SimilarIssue)> {
	if issue.state != SupportIssueState::Draft {
		return Vec::new();
	}
	let mine = words(&issue.title);
	let mut found: Vec<(f64, SimilarIssue)> = context
		.candidates
		.iter()
		.filter(|candidate| {
			candidate.id != issue.id && candidate.repo.eq_ignore_ascii_case(&issue.repo)
		})
		.filter_map(|candidate| {
			let score = similarity(&mine, &words(&candidate.title));
			let number = candidate.number?;
			(score >= SIMILAR_AT).then(|| {
				(score, SimilarIssue {
					issue_id: candidate.id,
					number,
					title: candidate.title.clone(),
					state: candidate.state,
					ticket_count: context.counts.get(&candidate.id).copied().unwrap_or(0),
					note: None
				})
			})
		})
		.collect();
	found.sort_by(|left, right| right.0.total_cmp(&left.0));
	found.truncate(MAX_SIMILAR);
	found
}

fn delivery_of(
	issue: &support_issues::Model,
	tickets: &[support_tickets::Model],
	context: &Context
) -> Option<Delivery> {
	if issue.state != SupportIssueState::ClosedCompleted
		|| issue.fixed_in_version.is_none()
	{
		return None;
	}
	let project_id = issue.project_id?;
	let version = issue.fixed_in_version.clone().unwrap_or_default();
	let waiting: Vec<&support_tickets::Model> = tickets
		.iter()
		.filter(|ticket| ticket.incident_id.is_none())
		.collect();
	let in_incident = tickets.len() - waiting.len();
	let fired: Vec<DateTime<FixedOffset>> = waiting
		.iter()
		.filter_map(|ticket| {
			context
				.watches
				.iter()
				.filter(|watch| {
					watch.ticket_id == ticket.id
						&& watch.issue_id == Some(issue.id)
						&& watch.project_id == project_id
						&& watch.version == version
				})
				.find_map(|watch| watch.fired_at)
		})
		.collect();
	let told = fired.len();
	let total = waiting.len();
	Some(Delivery {
		released: told > 0,
		told,
		total,
		note: (in_incident > 0).then(|| format!("{in_incident} in an incident")),
		done_at: (total > 0 && told >= total)
			.then(|| fired.iter().max().copied())
			.flatten()
	})
}

fn draft_mode(state: &ApiState, issue: &support_issues::Model) -> Option<AgentMode> {
	if issue.draft_reason.as_deref() != Some("mode") {
		return None;
	}
	let mode = state.settings.get().support_agent.issue_mode(issue.project_id);
	matches!(mode, AgentMode::Shadow | AgentMode::Draft).then_some(mode)
}

pub(super) async fn rows(
	state: &ApiState,
	issues: Vec<support_issues::Model>,
	staff: &SupportStaff
) -> SupportResult<Vec<IssueRow>> {
	let full_view = staff.full_view();
	let sees_appeals = staff.sees_appeals();
	let context = context(&state.database, &issues, sees_appeals).await?;
	Ok(issues
		.into_iter()
		.map(|issue| {
			let (tickets, hidden): (Vec<_>, Vec<_>) = context
				.links
				.get(&issue.id)
				.cloned()
				.unwrap_or_default()
				.into_iter()
				.partition(|ticket| {
					sees_appeals || ticket.category.as_deref() != Some(APPEAL)
				});
			let similar = similar_to(&issue, &context);
			let filed_by = FiledBy::of(&issue);
			let possible_duplicate = similar
				.first()
				.filter(|(score, _)| *score >= DUPLICATE_AT)
				.map(|(_, found)| found.clone());
			let delivery = delivery_of(&issue, &tickets, &context);
			let draft_mode = draft_mode(state, &issue);
			let contact_names = if full_view {
				tickets
					.iter()
					.map(|ticket| {
						context
							.names
							.get(&ticket.contact_id)
							.cloned()
							.unwrap_or_default()
					})
					.collect()
			} else {
				Vec::new()
			};
			IssueRow {
				ticket_count: tickets.len(),
				ticket_ids: tickets.iter().map(|ticket| ticket.id).collect(),
				ticket_numbers: tickets.iter().map(|ticket| ticket.number).collect(),
				contact_names,
				possible_duplicate,
				similar: similar.into_iter().map(|(_, found)| found).collect(),
				delivery,
				draft_mode,
				id: issue.id,
				project_id: issue.project_id,
				repo: issue.repo,
				number: issue.number,
				url: issue.url,
				title: issue.title,
				state: issue.state,
				draft_reason: issue.draft_reason,
				fields: if hidden.is_empty() {
					issue.fields
				} else {
					json!({})
				},
				created_at: issue.created_at,
				filed_by,
				filed_at: issue.filed_at,
				closed_at: issue.closed_at,
				duplicate_of: issue.duplicate_of,
				fixed_in_version: issue.fixed_in_version,
				fixed_mod_id: issue.fixed_mod_id,
				pr_url: issue.pr_url,
				pr_state: issue.pr_state,
				gone_at: issue.gone_at,
				gone_reason: issue.gone_reason
			}
		})
		.collect())
}

async fn row(
	state: &ApiState,
	staff: &SupportStaff,
	issue_id: Uuid
) -> SupportResult<IssueRow> {
	let issue = SupportIssues::find_by_id(issue_id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	rows(state, vec![issue], staff)
		.await?
		.pop()
		.ok_or(SupportError::NotFound)
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportIssues")
		.summary("Support's GitHub issues")
		.description(
			"Newest first, at most 500. Filters: `state`, `project`, `repo`, and `q`, \
			 which keeps issues whose repo, number or title contain every word (at \
			 most 200 characters, a leading `#` is ignored). Each row \
			 has its linked tickets (`ticket_ids` and `ticket_numbers` in ticket order, \
			 and `contact_names` in the same order for staff with full ticket access). \
			 Drafts carry `similar`, open support issues in the same repo with a close \
			 title, and `possible_duplicate` when one is very close. `delivery` shows \
			 how many linked tickets got the release message once a fixed version is \
			 set. `draft_mode` is the agent mode that made a `mode` draft. Requires \
			 `VIEW_SUPPORT`, `MANAGE_SUPPORT` or `SUPPORT_DEV`; `SUPPORT_DEV` without \
			 either of the others sees only their projects' issues. `github` says \
			 whether GitHub works: `ok` is false while the app isn't configured or \
			 calls have failed for 10 minutes, and `last_success_at` is the last call \
			 that worked. Without `VIEW_REPORTS`, linked `appeal` tickets are left out \
			 and a row linked to one has empty `fields`. The read is logged in the \
			 support read log."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ListGate,
	Query(query): Query<IssueQuery>
) -> SupportResult<Json<IssuePage>> {
	let mut select =
		SupportIssues::find().order_by_desc(support_issues::Column::CreatedAt);
	if let Some(issue_state) = query.state {
		select = select.filter(support_issues::Column::State.eq(issue_state));
	}
	if let Some(project) = query.project {
		select = select.filter(support_issues::Column::ProjectId.eq(project));
	}
	if let Some(repo) = query
		.repo
		.as_deref()
		.map(str::trim)
		.filter(|repo| !repo.is_empty())
	{
		select = select.filter(Expr::cust_with_values(
			"lower(support_issues.repo) = lower($1)",
			[repo.to_owned()]
		));
	}
	let search = query.q.as_deref().map(str::trim).unwrap_or_default();
	if search.chars().count() > MAX_SEARCH_CHARS {
		return Err(SupportError::invalid("The search is too long"));
	}
	for word in search
		.split_whitespace()
		.map(|word| word.trim_start_matches('#'))
		.filter(|word| !word.is_empty())
	{
		select = select.filter(Expr::cust_with_values(
			"strpos(lower(concat_ws(' ', support_issues.repo, support_issues.number::text, \
			 support_issues.title)), lower($1)) > 0",
			[word.to_owned()]
		));
	}
	if !staff.full_view() {
		let projects = maintained_projects(&state.database, staff.user.id).await?;
		if projects.is_empty() {
			return Ok(Json(IssuePage {
				items: Vec::new(),
				github: state.support_runtime.github().status()
			}));
		}
		select = select.filter(support_issues::Column::ProjectId.is_in(projects));
	}
	let issues = select.limit(MAX_LISTED).all(&state.database).await?;
	let items = rows(&state, issues, &staff).await?;
	read_log::panel_read(
		&state.database,
		&staff,
		LIST_ROUTE,
		Reach::Many,
		items
			.iter()
			.flat_map(|item| item.ticket_ids.iter().copied())
	)
	.await;
	Ok(Json(IssuePage {
		items,
		github: state.support_runtime.github().status()
	}))
}

pub(super) fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportIssue")
		.summary("Edit a draft, set the fixed version, or answer a duplicate question")
		.description(
			"`fields` edits a draft's template fields (`MANAGE_SUPPORT`; the privacy \
			 check runs again, `422 personal_data`; `409 not_draft` on a filed issue). \
			 `fixed_in_version` and `mod_id` answer \"Fixed in which version?\" on an \
			 issue closed as completed (`409 not_completed` otherwise): every linked \
			 ticket outside an incident gets a release watch on that version. `mod_id` \
			 is required for the OneClient bundles project (`422 mod_required`). \
			 `duplicate_of` `{repo, number}` answers \"Duplicate of which issue?\" on \
			 an issue closed as a duplicate (`409 not_asked` when there's no open \
			 question): the target's row is found or created (repo on the allowlist, \
			 `422 repo_not_allowed`) and the linked tickets move to it. `409 \
			 issue_gone` when either issue is gone from GitHub. `MANAGE_SUPPORT`, or \
			 `SUPPORT_DEV` as a maintainer of the issue's project for everything but \
			 `fields`."
		)
		.tag("support")
}

pub(super) async fn update(
	State(state): State<ApiState>,
	StaffGate(staff): FixGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<IssueUpdate>
) -> Result<Json<IssueRow>, IssueError> {
	state.support_runtime.cipher()?;
	let db = &state.database;
	let issue = SupportIssues::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if issue.gone_at.is_some() {
		return Err(issue_gone().into());
	}
	let project = match issue.project_id {
		Some(id) => SupportProjects::find_by_id(id).one(db).await?,
		None => None
	};
	let manage = staff.holds(perm::MANAGE_SUPPORT);
	let maintainer = staff.holds(perm::SUPPORT_DEV)
		&& project
			.as_ref()
			.is_some_and(|project| project.maintainer_ids.contains(&staff.user.id));
	let answers = body.fixed_in_version.is_some()
		|| body.mod_id.is_some()
		|| body.duplicate_of.is_some();
	if body.fields.is_none() && !answers {
		return Err(SupportError::invalid("Nothing to change").into());
	}
	if (body.fields.is_some() && !manage) || (answers && !manage && !maintainer) {
		return Err(SupportError::Forbidden(
			"Only MANAGE_SUPPORT or the project's maintainers can change this issue"
		)
		.into());
	}
	if let Some(fields) = body.fields {
		edit_fields(&state, &staff, &issue, fields).await?;
	}
	if body.fixed_in_version.is_some() || body.mod_id.is_some() {
		set_fix(
			&state,
			&staff,
			issue.id,
			project.as_ref(),
			body.fixed_in_version,
			body.mod_id
		)
		.await?;
	}
	if let Some(target) = body.duplicate_of {
		answer_duplicate(&state, &staff, issue.id, target).await?;
	}
	Ok(Json(row(&state, &staff, issue.id).await?))
}

async fn draft_blocklist(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<Vec<String>, IssueError> {
	let mut blocked = Vec::new();
	for ticket in linked_tickets(db, issue_id).await? {
		blocked.extend(ticket_blocklist(db, &ticket).await?);
	}
	blocked.sort();
	blocked.dedup();
	Ok(blocked)
}

fn not_draft() -> SupportError {
	SupportError::conflict("not_draft", "This issue is already on GitHub")
}

fn filing_now() -> SupportError {
	SupportError::conflict(
		"issue_filing",
		"This issue is being filed right now. Check it again in a moment."
	)
}

async fn edit_fields(
	state: &ApiState,
	staff: &SupportStaff,
	issue: &support_issues::Model,
	fields: IssueFields
) -> Result<(), IssueError> {
	if issue.state != SupportIssueState::Draft {
		return Err(not_draft().into());
	}
	if issue.draft_reason.is_none() {
		return Err(filing_now().into());
	}
	let Some(_guard) = FilingGuard::take(issue.id) else {
		return Err(filing_now().into());
	};
	let db = &state.database;
	for ticket in linked_tickets(db, issue.id).await? {
		staff.require(db, &ticket, Need::Manage).await?;
	}
	let fields = scrub_fields(clean(fields)?);
	check_personal(&fields, &draft_blocklist(db, issue.id).await?)?;
	let stored = serde_json::to_value(&fields)
		.map_err(|error| SupportError::internal(error.to_string()))?;
	let mut active: support_issues::ActiveModel = issue.clone().into();
	active.title = Set(fields.title.clone());
	active.fields = Set(stored);
	let updated = active.update(db).await?;
	issue_sync::tracker_attach(&updated.repo, updated.number);
	Ok(())
}

async fn set_fix(
	state: &ApiState,
	staff: &SupportStaff,
	issue_id: Uuid,
	project: Option<&support_projects::Model>,
	version: Option<String>,
	mod_id: Option<String>
) -> SupportResult<()> {
	let txn = state.database.begin().await?;
	let (issue, mut tickets) = lock_issue(&txn, issue_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	if issue.state != SupportIssueState::ClosedCompleted {
		return Err(SupportError::conflict(
			"not_completed",
			"Only an issue closed as completed takes a fixed version"
		));
	}
	let version = version
		.map(|version| version.trim().to_owned())
		.or(issue.fixed_in_version.clone())
		.filter(|version| !version.is_empty())
		.ok_or_else(|| SupportError::invalid("fixed_in_version can't be empty"))?;
	if version.chars().count() > MAX_VERSION_CHARS {
		return Err(SupportError::invalid(format!(
			"fixed_in_version can be at most {MAX_VERSION_CHARS} characters"
		)));
	}
	let mod_id = mod_id
		.map(|mod_id| mod_id.trim().to_owned())
		.filter(|mod_id| !mod_id.is_empty())
		.or(issue.fixed_mod_id.clone());
	if project.is_some_and(|project| project.release_source == SOURCE_BUNDLES)
		&& mod_id.is_none()
	{
		return Err(SupportError::unprocessable(
			"mod_required",
			"Pick the mod the fix is in"
		));
	}
	let told: HashSet<Uuid> = SupportReleaseWatches::find()
		.filter(support_release_watches::Column::IssueId.eq(issue.id))
		.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
		.filter(support_release_watches::Column::FiredAt.is_not_null())
		.all(&txn)
		.await?
		.into_iter()
		.map(|watch| watch.ticket_id)
		.collect();
	let mut active: support_issues::ActiveModel = issue.into();
	active.fixed_in_version = Set(Some(version));
	active.fixed_mod_id = Set(mod_id);
	let issue = active.update(&txn).await?;
	settle(&txn, issue.id, &[FIXED_VERSION]).await?;
	tickets.retain(|ticket| !told.contains(&ticket.id));
	add_watches(&txn, &issue, &tickets, Some(staff.user.id)).await?;
	txn.commit().await?;
	issue_sync::tracker_attach(&issue.repo, issue.number);
	Ok(())
}

pub(in crate::api::support) async fn remote_target(
	state: &ApiState,
	repo: &str,
	number: i32
) -> Result<issue_sync::Remote, IssueError> {
	let github = state.support_runtime.github();
	if !github.configured() {
		return Err(IssueError::NotConfigured);
	}
	match github.issue(&state.client, repo, number).await {
		// GitHub's issue endpoint answers with pull requests too.
		Ok(IssueLookup::Found(remote)) if remote.pull_request.is_some() =>
			Err(SupportError::invalid(
				"That number is a pull request, not an issue. Link or file the issue."
			)
			.into()),
		Ok(IssueLookup::Found(remote)) => remote_of(&remote).ok_or_else(|| {
			tracing::warn!(repo, number, "GitHub sent an issue that couldn't be read");
			IssueError::GitHubDown
		}),
		Ok(IssueLookup::Gone) => Err(issue_gone().into()),
		Ok(IssueLookup::Moved(_)) => Err(SupportError::conflict(
			"issue_moved",
			"That issue moved on GitHub. Use its new repo and number."
		)
		.into()),
		Err(error) => {
			tracing::warn!(%error, repo, number, "couldn't read a GitHub issue");
			Err(IssueError::GitHubDown)
		}
	}
}

async fn answer_duplicate(
	state: &ApiState,
	staff: &SupportStaff,
	issue_id: Uuid,
	target: IssueTarget
) -> Result<(), IssueError> {
	let repo = issue_sync::require_repo(state, &target.repo).await?;
	let key = IssueRef {
		repo: repo.clone(),
		number: target.number
	};
	let existing = find_row(&state.database, &key).await?;
	let remote = match &existing {
		Some(found) if found.gone_at.is_some() => return Err(issue_gone().into()),
		Some(_) => None,
		None => Some(remote_target(state, &repo, target.number).await?)
	};
	let txn = state.database.begin().await?;
	let (issue, _) = lock_issue(&txn, issue_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let asked = SupportNeedsYou::find()
		.filter(support_needs_you::Column::IssueId.eq(issue.id))
		.filter(support_needs_you::Column::Kind.eq(DUPLICATE_OF))
		.filter(support_needs_you::Column::DoneAt.is_null())
		.one(&txn)
		.await?;
	if issue.state != SupportIssueState::ClosedDuplicate || asked.is_none() {
		return Err(SupportError::conflict(
			"not_asked",
			"This issue has no open \"Duplicate of which issue?\" question"
		)
		.into());
	}
	let found = match (existing, remote) {
		(Some(found), _) => found,
		(None, Some(remote)) => find_or_create(&txn, &remote, issue.project_id).await?,
		(None, None) => return Err(SupportError::NotFound.into())
	};
	if found.id == issue.id {
		return Err(SupportError::invalid("An issue can't duplicate itself").into());
	}
	let mut after = After::default();
	move_tickets(&txn, &issue, &found, Some(staff.user.id), &mut after).await?;
	txn.commit().await?;
	after.run(state).await;
	Ok(())
}

pub(super) fn file_draft_doc(op: TransformOperation) -> TransformOperation {
	op.id("fileSupportIssueDraft")
		.summary("File a draft issue on GitHub")
		.description(
			"Runs the privacy check on the draft's fields again (`422 personal_data`), \
			 files it with the `support` label and the repo's own bug label (`bug` when \
			 it has none) and resolves its linked tickets as `bug_filed`, except those \
			 with unfinished tracked issues, which reopen when only the draft held \
			 them. `409 not_draft` when it's already filed, `409 issue_filing` while \
			 it's being filed, `503 github_not_configured` without the GitHub app, `502 \
			 github_unavailable` when GitHub fails (the draft stays, with \
			 `draft_reason: github_error`, and is retried for a week when GitHub surely \
			 didn't file it), `500 filed_not_recorded` when the issue was filed but its \
			 tickets couldn't be updated. Drafts filed by staff don't count toward the \
			 daily cap. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn file_draft(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IssuePath>
) -> Result<Json<IssueRow>, IssueError> {
	let filed = file_saved(&state, path.id, Some(&staff)).await?;
	Ok(Json(row(&state, &staff, filed).await?))
}

fn finished(ticket: &support_tickets::Model) -> bool {
	matches!(
		ticket.status,
		SupportTicketStatus::Resolved | SupportTicketStatus::Closed
	)
}

fn may_retry(ticket: &support_tickets::Model, agent_draft: bool) -> bool {
	!finished(ticket)
		&& (!agent_draft
			|| (ticket.assignment == Some(SupportAssignment::Agent)
				&& ticket
					.agent_paused_until
					.is_none_or(|until| until <= Utc::now())))
}

fn waits_for_filing(ticket: &support_tickets::Model, agent_draft: bool) -> bool {
	may_retry(ticket, agent_draft)
		&& ticket.status == SupportTicketStatus::OnHold
		&& ticket.snoozed_until.is_none()
		&& ticket.snooze_release.is_none()
		&& ticket.incident_id.is_none()
		&& ticket.escalated_at.is_none()
}

pub(in crate::api::support) async fn retry_filings(
	state: &ApiState
) -> SupportResult<()> {
	if !state.support_runtime.github().configured() {
		return Ok(());
	}
	let db = &state.database;
	let now = Utc::now().fixed_offset();
	let due = SupportIssues::find()
		.filter(support_issues::Column::State.eq(SupportIssueState::Draft))
		.filter(support_issues::Column::DraftReason.eq(GITHUB_ERROR))
		.filter(support_issues::Column::RetryAt.lte(now))
		.order_by_asc(support_issues::Column::RetryAt)
		.limit(RETRY_BATCH)
		.all(db)
		.await?;
	for issue in due {
		let tickets = linked_tickets(db, issue.id).await?;
		let over = now - issue.created_at >= issue_sync::RETRY_FOR
			|| tickets.iter().all(finished);
		let next = (!over).then(|| now + LATER);
		// Matching the old time leaves a draft alone that staff just tried to file.
		let claimed = SupportIssues::update_many()
			.col_expr(support_issues::Column::RetryAt, Expr::value(next))
			.filter(support_issues::Column::Id.eq(issue.id))
			.filter(support_issues::Column::RetryAt.eq(issue.retry_at))
			.exec(db)
			.await?
			.rows_affected;
		if claimed == 0 || over {
			continue;
		}
		let agent_draft = issue.created_by.is_none();
		if !tickets.iter().any(|ticket| may_retry(ticket, agent_draft)) {
			continue;
		}
		let settings = state.settings.get();
		let cap = u64::from(settings.support.issues.daily_cap);
		if agent_draft
			&& (settings.support_agent.issue_mode(issue.project_id) != AgentMode::Send
				|| tickets
					.iter()
					.any(|ticket| ticket_mode(&settings, ticket) != AgentMode::Send)
				|| filed_today(db, &issue.repo).await? >= cap)
		{
			continue;
		}
		if let Err(error) = file_saved(state, issue.id, None).await {
			tracing::warn!(%error, issue_id = %issue.id, "retrying a GitHub filing failed");
			// During an outage every draft would wait for its own timeout.
			break;
		}
	}
	Ok(())
}

async fn file_saved(
	state: &ApiState,
	issue_id: Uuid,
	staff: Option<&SupportStaff>
) -> Result<Uuid, IssueError> {
	let runtime = &state.support_runtime;
	let cipher = runtime.cipher()?;
	let github = runtime.github();
	if !github.configured() {
		return Err(IssueError::NotConfigured);
	}
	let Some(_guard) = FilingGuard::take(issue_id) else {
		return Err(filing_now().into());
	};
	let db = &state.database;
	let issue = SupportIssues::find_by_id(issue_id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if issue.gone_at.is_some() {
		return Err(issue_gone().into());
	}
	if issue.state != SupportIssueState::Draft || issue.number.is_some() {
		return Err(not_draft().into());
	}
	if issue.draft_reason.is_none() || (staff.is_none() && issue.retry_at.is_none()) {
		return Err(filing_now().into());
	}
	let repo = issue_sync::require_repo(state, &issue.repo).await?;
	let fields: IssueFields =
		serde_json::from_value(issue.fields.clone()).map_err(|_| {
			SupportError::invalid("The draft's fields are incomplete. Edit them first.")
		})?;
	let fields = scrub_fields(clean(fields)?);
	check_personal(&fields, &draft_blocklist(db, issue.id).await?)?;
	let tickets = linked_tickets(db, issue.id).await?;
	if let Some(staff) = staff {
		for ticket in &tickets {
			staff.require(db, ticket, Need::Manage).await?;
		}
	}
	let first = tickets
		.iter()
		.find(|ticket| Some(ticket.id) == issue.body_ticket_id)
		.or_else(|| tickets.iter().min_by_key(|ticket| ticket.number))
		.ok_or_else(|| SupportError::invalid("This draft has no tickets"))?;
	let rendered = render(
		&fields,
		Some((first.number, first.id)),
		panel_origin(state).as_deref()
	);
	let title = neutralize(&fields.title);
	// Cleared before GitHub is called: if the result is lost, a retry could file it twice.
	SupportIssues::update_many()
		.col_expr(
			support_issues::Column::RetryAt,
			Expr::value(None::<DateTime<FixedOffset>>)
		)
		.filter(support_issues::Column::Id.eq(issue.id))
		.exec(db)
		.await?;
	let created = match github
		.create_issue(&state.client, &repo, &title, &rendered)
		.await
	{
		Ok(created) => {
			issue_sync::github_worked(state).await;
			created
		}
		Err(error) => {
			tracing::warn!(%error, repo, "filing a draft issue on GitHub failed");
			issue_sync::github_failed(state).await;
			let mut active: support_issues::ActiveModel = issue.clone().into();
			active.draft_reason = Set(Some(GITHUB_ERROR.to_owned()));
			active.retry_at = Set(issue_sync::retry_after(&error, &issue));
			active.update(db).await?;
			return Err(IssueError::GitHubUnavailable { issue_id: issue.id });
		}
	};
	let stored = serde_json::to_value(&fields)
		.map_err(|error| SupportError::internal(error.to_string()))?;
	let recorded: Result<_, IssueError> = async {
		let txn = db.begin().await?;
		let (locked, linked) = lock_issue(&txn, issue.id)
			.await?
			.ok_or(SupportError::NotFound)?;
		let unowned = locked.created_by.is_none();
		let mut active: support_issues::ActiveModel = locked.into();
		active.fields = Set(stored.clone());
		active.title = Set(fields.title.clone());
		active.body_ticket_id = Set(Some(first.id));
		if let Some(staff) = staff.filter(|_| unowned) {
			active.created_by = Set(Some(staff.user.id));
		}
		let filed = mark_filed(&txn, active.update(&txn).await?, &created).await?;
		let mut done = Vec::new();
		for ticket in linked {
			issue_event(&txn, ticket.id, staff.map(|staff| staff.user.id), &filed)
				.await?;
			let (contact, user) = owner(&txn, &ticket).await?;
			let (ticket, lines, wake) =
				if staff.is_none() && !waits_for_filing(&ticket, unowned) {
					(ticket, Vec::new(), None)
				} else {
					resolve_filed(&txn, cipher, staff, &contact, ticket).await?
				};
			done.push((ticket, user, lines, wake));
		}
		txn.commit().await?;
		Ok((filed, done))
	}
	.await;
	let (filed, done) = match recorded {
		Ok(recorded) => recorded,
		Err(error) => {
			tracing::error!(%error, issue_id = %issue.id, number = created.number, url = created.html_url, "a draft was filed on GitHub but its tickets couldn't be updated");
			if let Err(second) = mark_filed(db, issue.clone(), &created).await {
				tracing::error!(error = %second, issue_id = %issue.id, "a filed draft is still a draft");
			}
			return Err(IssueError::FiledNotRecorded {
				issue_id: issue.id,
				number: created.number,
				url: created.html_url.clone()
			});
		}
	};
	runtime.stream().wake();
	for (ticket, user, lines, wake) in done {
		runtime.staff_events().ticket_updated(&ticket);
		if let Some(wake) = wake {
			runtime.agent_events().wake(&ticket, wake);
		}
		runtime.staff_events().messages(&ticket, &lines);
		if let Some(user) = &user {
			announce_messages(state, user, &ticket, lines).await;
			announce_ticket(state, user, &ticket).await;
		}
	}
	issue_sync::tracker_attach(&filed.repo, filed.number);
	Ok(filed.id)
}

pub(super) fn discard_doc(op: TransformOperation) -> TransformOperation {
	op.id("discardSupportIssueDraft")
		.summary("Discard a draft issue")
		.description(
			"Deletes the draft. Each linked ticket that isn't resolved or closed goes \
			 back to `open` and Up for grabs, with a note on the ticket; one still \
			 snoozed or waiting on a tracked issue's release stays `on_hold`. `409 \
			 not_draft` for a filed issue, `409 issue_filing` while it's being filed. \
			 Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn discard(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IssuePath>
) -> SupportResult<StatusCode> {
	let cipher = state.support_runtime.cipher()?;
	let Some(_guard) = FilingGuard::take(path.id) else {
		return Err(filing_now());
	};
	let me = staff.user.id;
	let txn = state.database.begin().await?;
	let (issue, tickets) = lock_issue(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	if issue.state != SupportIssueState::Draft || issue.number.is_some() {
		return Err(not_draft());
	}
	if issue.draft_reason.is_none() {
		return Err(filing_now());
	}
	let mut changed = Vec::new();
	for ticket in tickets {
		staff.require(&txn, &ticket, Need::Manage).await?;
		events::write(
			&txn,
			ticket.id,
			Some(me),
			EVENT_KIND,
			json!({ "action": "discarded", "issue_id": issue.id, "repo": issue.repo })
		)
		.await?;
		if matches!(
			ticket.status,
			SupportTicketStatus::Resolved | SupportTicketStatus::Closed
		) {
			continue;
		}
		let ticket = reopen_to_staff(&txn, ticket, me).await?;
		let note = messages::insert(&txn, cipher, NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(SupportAuthorKind::System),
			channel: Some(SupportChannel::Panel),
			content: "The issue draft was discarded, so this ticket is up for grabs \
			          again.",
			internal: true,
			..Default::default()
		})
		.await?;
		changed.push((ticket, note));
	}
	issue.delete(&txn).await?;
	txn.commit().await?;
	for (ticket, note) in &changed {
		state.support_runtime.staff_events().ticket_updated(ticket);
		state.support_runtime.staff_events().message(ticket, note);
	}
	Ok(StatusCode::NO_CONTENT)
}

async fn reopen_to_staff(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: i32
) -> Result<support_tickets::Model, DbErr> {
	let from = ticket.status;
	let waiting =
		from == SupportTicketStatus::OnHold && snooze::still_waiting(db, &ticket).await?;
	let ticket = if from == SupportTicketStatus::Open || waiting {
		ticket
	} else {
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.status = Set(SupportTicketStatus::Open);
		active.updated_at = Set(Utc::now().fixed_offset());
		active.pending_since = Set(None);
		let ticket = active.update(db).await?;
		events::write(
			db,
			ticket.id,
			Some(actor),
			"status",
			json!({ "from": from, "to": SupportTicketStatus::Open, "reason": "issue_draft_discarded" })
		)
		.await?;
		ticket
	};
	if ownership_of(&ticket) == Ownership::UpForGrabs {
		return Ok(ticket);
	}
	ownership::set_owner(
		db,
		ticket,
		Owner::UpForGrabs,
		Some(actor),
		"release",
		json!({ "reason": "issue_draft_discarded" })
	)
	.await
}

pub(super) fn link_doc(op: TransformOperation) -> TransformOperation {
	op.id("linkSupportIssueTicket")
		.summary("Link a ticket to an issue")
		.description(
			"Links the ticket to this issue row. On an open filed issue, an unsolved \
			 ticket resolves as `bug_filed` unless it has unfinished tracked issues. On \
			 a draft, an open or pending ticket moves to `on_hold`. On an issue closed \
			 as completed with its fixed version set, the ticket gets a release watch. \
			 `409 issue_gone` when the issue is gone from GitHub. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn link(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IssueTicketPath>
) -> SupportResult<Json<IssueRow>> {
	link_ticket(&state, &staff, path.id, path.ticket_id).await?;
	Ok(Json(row(&state, &staff, path.id).await?))
}

pub(super) fn link_existing_doc(op: TransformOperation) -> TransformOperation {
	op.id("linkSupportTicketIssue")
		.summary("Link a ticket to an existing GitHub issue")
		.description(
			"Takes `issue_id` for a support issue row, or `repo` and `number` for any \
			 issue in an allowlisted repo (`422 repo_not_allowed`). A GitHub issue with \
			 no row yet gets one, read from GitHub (`503 github_not_configured`, `502 \
			 github_unavailable`). Then works like linking from the issue. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn link_existing(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<LinkBody>
) -> Result<Json<IssueRow>, IssueError> {
	state.support_runtime.cipher()?;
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
	link_ticket(&state, &staff, issue_id, path.id).await?;
	Ok(Json(row(&state, &staff, issue_id).await?))
}

async fn link_ticket(
	state: &ApiState,
	staff: &SupportStaff,
	issue_id: Uuid,
	ticket_id: Uuid
) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let me = staff.user.id;
	let txn = state.database.begin().await?;
	let ticket = SupportTickets::find_by_id(ticket_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	let issue = SupportIssues::find_by_id(issue_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if issue.gone_at.is_some() {
		return Err(issue_gone());
	}
	staff.require(&txn, &ticket, Need::Manage).await?;
	let inserted = SupportTicketIssues::insert(support_ticket_issues::ActiveModel {
		ticket_id: Set(ticket.id),
		issue_id: Set(issue.id),
		linked_by: Set(Some(me)),
		agent_run_id: Set(None),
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
	.exec_without_returning(&txn)
	.await?;
	let reported =
		issue_sync::after_fix(&txn, &issue, &ticket, inserted == 0, Some(me)).await?;
	if inserted == 0 {
		if let Some(reported) = reported {
			txn.commit().await?;
			reported.announce(state).await;
		}
		return Ok(());
	}
	events::write(
		&txn,
		ticket.id,
		Some(me),
		EVENT_KIND,
		json!({
			"action": "linked",
			"issue_id": issue.id,
			"repo": issue.repo,
			"number": issue.number,
			"url": issue.url,
		})
	)
	.await?;
	let mut finished: Option<(
		support_tickets::Model,
		Option<user::Model>,
		Vec<support_messages::Model>,
		Option<&'static str>
	)> = None;
	let mut fire = Vec::new();
	match issue.state {
		SupportIssueState::Draft => {
			let held = hold(&txn, ticket, Some(me)).await?;
			finished = Some((held, None, Vec::new(), None));
		}
		SupportIssueState::Open => {
			let (contact, user) = owner(&txn, &ticket)
				.await
				.map_err(|_| SupportError::NotFound)?;
			let (ticket, lines, wake) =
				resolve_filed(&txn, cipher, Some(staff), &contact, ticket).await?;
			finished = Some((ticket, user, lines, wake));
		}
		SupportIssueState::ClosedCompleted =>
			if issue.fixed_in_version.is_some() {
				let added =
					add_watches(&txn, &issue, slice::from_ref(&ticket), Some(me)).await?;
				fire = issue_sync::shipped_watches(&txn, &issue, added).await?;
			},
		SupportIssueState::ClosedNotPlanned | SupportIssueState::ClosedDuplicate => {}
	}
	let candidate = alerts::issue_candidate(&txn, &issue).await?;
	txn.commit().await?;
	let runtime = &state.support_runtime;
	if let Some(alert) = &candidate {
		alerts::announce(runtime, alert);
	}
	match reported {
		Some(reported) => reported.announce(state).await,
		None => count_comment::kick()
	}
	if let Some((ticket, user, lines, wake)) = finished {
		runtime.stream().wake();
		runtime.staff_events().ticket_updated(&ticket);
		if let Some(wake) = wake {
			runtime.agent_events().wake(&ticket, wake);
		}
		runtime.staff_events().messages(&ticket, &lines);
		if let Some(user) = &user {
			announce_messages(state, user, &ticket, lines).await;
			announce_ticket(state, user, &ticket).await;
		}
	}
	issue_sync::fire_watches(state, &fire).await;
	issue_sync::tracker_attach(&issue.repo, issue.number);
	Ok(())
}

pub(super) fn unlink_doc(op: TransformOperation) -> TransformOperation {
	op.id("unlinkSupportIssueTicket")
		.summary("Unlink a ticket from an issue")
		.description(
			"Removes the link, also from the ticket's tracked issues. The ticket's \
			 status doesn't change. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn unlink(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IssueTicketPath>
) -> SupportResult<StatusCode> {
	let txn = state.database.begin().await?;
	let ticket = SupportTickets::find_by_id(path.ticket_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	let removed = SupportTicketIssues::delete_many()
		.filter(support_ticket_issues::Column::TicketId.eq(path.ticket_id))
		.filter(support_ticket_issues::Column::IssueId.eq(path.id))
		.exec(&txn)
		.await?
		.rows_affected;
	if removed == 0 {
		return Err(SupportError::NotFound);
	}
	tracked::clear_issue(&txn, ticket.id, path.id).await?;
	events::write(
		&txn,
		ticket.id,
		Some(staff.user.id),
		EVENT_KIND,
		json!({ "action": "unlinked", "issue_id": path.id })
	)
	.await?;
	let issue = SupportIssues::find_by_id(path.id).one(&txn).await?;
	txn.commit().await?;
	count_comment::kick();
	state.support_runtime.staff_events().ticket_updated(&ticket);
	if let Some(issue) = issue {
		issue_sync::tracker_attach(&issue.repo, issue.number);
	}
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{DUPLICATE_AT, FilingGuard, SIMILAR_AT, similarity, words};

	#[test]
	fn a_draft_is_filed_once_at_a_time() {
		let id = Uuid::now_v7();
		let guard = FilingGuard::take(id);
		assert!(guard.is_some());
		assert!(FilingGuard::take(id).is_none());
		assert!(FilingGuard::take(id).is_none());
		drop(guard);
		assert!(FilingGuard::take(id).is_some());
	}

	#[test]
	fn titles_match_on_shared_words() {
		let crash = words("Crash on startup with Sodium");
		let same = words("Startup crash with Sodium installed");
		let other = words("HUD editor loses positions");
		assert!(similarity(&crash, &same) >= SIMILAR_AT);
		assert!(similarity(&crash, &other) < SIMILAR_AT);
		assert!(similarity(&crash, &crash) >= DUPLICATE_AT);
		assert_eq!(similarity(&words(""), &crash), 0.0);
		assert!(!words("the and with").contains("the"));
	}
}
