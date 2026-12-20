use std::sync::LazyLock;

use aide::{OperationIo, transform::TransformOperation};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
	response::{IntoResponse, Response}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportIssueState, SupportResolution, SupportTicketStatus},
	support_attachments,
	support_contacts,
	support_issues,
	support_messages,
	support_projects,
	support_ticket_issues,
	support_tickets,
	user
};
use regex::{Captures, Regex};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DatabaseConnection,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QuerySelect,
	Set,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			contacts,
			copy,
			discord,
			events,
			github::{CreatedIssue, GitHubError},
			issue_sync::{self, FILING_WINDOW, GITHUB_ERROR},
			messages,
			player::{announce_messages, announce_ticket},
			redaction,
			staff::{
				TicketPath,
				access::{ManageGate, Need, StaffGate, SupportStaff},
				public_name,
				tickets::solved_lines
			},
			tickets
		}
	},
	utils::encryption::MessageCipher
};

const MAX_TITLE_CHARS: usize = 200;
const MAX_FIELD_CHARS: usize = 4000;
const MAX_STEPS: usize = 30;
const MAX_LOG_LINES: usize = 100;
const MAX_LOG_CHARS: usize = 30_000;
const MIN_SUBSTRING_CHARS: usize = 3;
const ZERO_WIDTH: char = '\u{200B}';

static UUID: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
		.ok()
});
static CONNECTING: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"(?i)(connecting to\s+)[^\s,]+").ok());
static HOST_PORT: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"(?i)\b(?:[a-z0-9-]+\.)+[a-z]{2,}\.?:\d{2,5}\b").ok());
static GH_REFERENCE: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"(?i)\b(gh)-(\d)").ok());
static HOSTNAME: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(
		r"(?i)\b[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)+\b"
	)
	.ok()
});

const SERVER_TLDS: &[&str] = &[
	"com", "net", "org", "io", "gg", "me", "co", "uk", "de", "eu", "us", "fr", "nl",
	"pl", "ru", "br", "es", "it", "ca", "au", "cc", "tv", "xyz", "club", "fun", "pro",
	"info", "biz", "online", "site", "host", "games", "network", "live", "world", "top",
	"dev", "app", "cloud", "space", "store", "tech", "mc", "lol", "wtf", "rip", "zone",
	"icu", "vip", "fyi", "ch", "se", "fi", "dk", "cz", "sk", "hu", "ro", "lt", "lv",
	"ee", "nz", "jp", "kr", "cn", "tw", "hk", "sg", "ph", "vn", "mx", "cl", "ua", "su",
	"kz", "tk", "pw", "ws", "gl"
];
const PACKAGE_ROOTS: &[&str] = &["com", "net", "org", "io", "dev", "me"];
const PUBLIC_DOMAINS: &[&str] = &[
	"github.com",
	"githubusercontent.com",
	"modrinth.com",
	"curseforge.com",
	"forgecdn.net",
	"polyfrost.org",
	"polyfrost.cc",
	"minecraft.net",
	"mojang.com",
	"minecraftservices.com",
	"fabricmc.net",
	"quiltmc.org",
	"neoforged.net",
	"minecraftforge.net",
	"ornithemc.net",
	"discord.com",
	"discord.gg",
	"discordapp.com",
	"microsoft.com",
	"live.com",
	"xboxlive.com",
	"adoptium.net",
	"oracle.com",
	"java.com",
	"spongepowered.org"
];

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(in crate::api::support) struct IssueFields {
	pub(super) title: String,
	summary: String,
	steps: Vec<String>,
	expected: String,
	actual: String,
	versions: String,
	#[serde(default)]
	logs: Option<String>,
	#[serde(default)]
	pub(super) log_attachment_id: Option<Uuid>,
	#[serde(default)]
	problem_areas: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IssueRequest {
	repo: String,
	fields: IssueFields
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IssueView {
	id: Uuid,
	project_id: Option<Uuid>,
	repo: String,
	number: Option<i32>,
	url: Option<String>,
	title: String,
	state: SupportIssueState,
	draft_reason: Option<String>,
	fields: Value,
	created_at: DateTime<FixedOffset>,
	filed_at: Option<DateTime<FixedOffset>>
}

impl IssueView {
	fn of(issue: support_issues::Model) -> Self {
		Self {
			id: issue.id,
			project_id: issue.project_id,
			repo: issue.repo,
			number: issue.number,
			url: issue.url,
			title: issue.title,
			state: issue.state,
			draft_reason: issue.draft_reason,
			fields: issue.fields,
			created_at: issue.created_at,
			filed_at: issue.filed_at
		}
	}
}

#[derive(Debug, thiserror::Error, OperationIo)]
pub(in crate::api::support) enum IssueError {
	#[error(transparent)]
	Support(#[from] SupportError),
	#[error("The GitHub app isn't set up yet, so issues can't be filed.")]
	NotConfigured,
	#[error("{field} may contain personal data. Remove it and try again.")]
	PersonalData { field: &'static str },
	#[error("GitHub didn't take the issue, so it was saved as a draft.")]
	GitHubUnavailable { issue_id: Uuid },
	#[error("GitHub couldn't be reached. Try again in a minute.")]
	GitHubDown,
	#[error(
		"The issue is on GitHub, but the ticket couldn't be updated. Resolve it by hand."
	)]
	FiledNotRecorded {
		issue_id: Uuid,
		number: u64,
		url: String
	}
}

impl From<DbErr> for IssueError {
	fn from(error: DbErr) -> Self { Self::Support(error.into()) }
}

impl IntoResponse for IssueError {
	fn into_response(self) -> Response {
		let message = self.to_string();
		let (status, code, extra) = match self {
			Self::Support(error) => return error.into_response(),
			Self::NotConfigured => (
				StatusCode::SERVICE_UNAVAILABLE,
				"github_not_configured",
				json!({})
			),
			Self::PersonalData { field } => (
				StatusCode::UNPROCESSABLE_ENTITY,
				"personal_data",
				json!({ "field": field })
			),
			Self::GitHubUnavailable { issue_id } => (
				StatusCode::BAD_GATEWAY,
				"github_unavailable",
				json!({ "issue_id": issue_id })
			),
			Self::GitHubDown =>
				(StatusCode::BAD_GATEWAY, "github_unavailable", json!({})),
			Self::FiledNotRecorded {
				issue_id,
				number,
				url
			} => (
				StatusCode::INTERNAL_SERVER_ERROR,
				"filed_not_recorded",
				json!({ "issue_id": issue_id, "number": number, "url": url })
			)
		};
		let mut body = json!({ "error": code, "message": message });
		if let (Some(fields), Value::Object(extra)) = (body.as_object_mut(), extra) {
			fields.extend(extra);
		}
		(status, Json(body)).into_response()
	}
}

pub(super) fn file_doc(op: TransformOperation) -> TransformOperation {
	op.id("fileSupportGitHubIssue")
		.summary("File a GitHub issue from a ticket")
		.description(
			"Renders the issue body from the template fields, checks every field for \
			 personal data, files it through the GitHub app with the `support` label \
			 and the repo's own bug label (`bug` when it has none), and links the \
			 ticket to the new `support_issues` row. Once filed, an unsolved ticket \
			 without unfinished tracked issues resolves as `bug_filed` and the player \
			 is told on Discord and in game. One that stays unsolved reopens when only \
			 an earlier draft held it. `repo` must be on `support.github_repos` or be a \
			 support project's `github_repo`. `422 personal_data` names the field to \
			 fix. `409 issue_filing` while another filing for the same ticket is still \
			 running. `503 github_not_configured` while the GitHub app isn't set up. \
			 When GitHub refuses or is down, the issue is saved as a draft \
			 (`draft_reason: github_error`), an open or pending ticket moves to \
			 `on_hold`, and the route answers `502 github_unavailable` with the draft's \
			 `issue_id`. When the issue is filed but the ticket can't be updated, the \
			 route answers `500 filed_not_recorded` with the issue's `issue_id`, \
			 `number` and `url`, so the ticket can be resolved by hand. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn file(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<IssueRequest>
) -> Result<(StatusCode, Json<IssueView>), IssueError> {
	let runtime = &state.support_runtime;
	runtime.cipher()?;
	let github = runtime.github();
	if !github.configured() {
		return Err(IssueError::NotConfigured);
	}
	let repo = issue_sync::require_repo(&state, &body.repo).await?;
	let fields = clean(body.fields)?;

	let db = &state.database;
	let ticket = SupportTickets::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Manage).await?;
	let prepared = prepare(&state, &ticket, &repo, fields).await?;

	let pending = start_filing(db, &staff, ticket.id, NewIssue {
		project_id: prepared.project_id,
		repo: &repo,
		title: &prepared.title,
		fields: prepared.fields,
		created_by: Some(staff.user.id),
		agent_run_id: None,
		draft_reason: None,
		body_ticket_id: Some(ticket.id)
	})
	.await?;
	let filed = github
		.create_issue(
			&state.client,
			&repo,
			&prepared.github_title,
			&prepared.body
		)
		.await;
	let filer = Filer {
		state: &state,
		staff: &staff,
		ticket_id: ticket.id
	};
	match filed {
		Ok(created) => {
			issue_sync::github_worked(&state).await;
			filer.filed(pending, &created).await
		}
		Err(error) => {
			tracing::warn!(%error, repo, "filing a support issue on GitHub failed");
			issue_sync::github_failed(&state).await;
			filer.failed(pending, &error).await
		}
	}
}

pub(in crate::api::support) struct Prepared {
	pub(in crate::api::support) project_id: Option<Uuid>,
	pub(in crate::api::support) title: String,
	pub(in crate::api::support) github_title: String,
	pub(in crate::api::support) body: String,
	pub(in crate::api::support) fields: Value
}

pub(in crate::api::support) async fn prepare(
	state: &ApiState,
	ticket: &support_tickets::Model,
	repo: &str,
	fields: IssueFields
) -> Result<Prepared, IssueError> {
	let db = &state.database;
	if let Some(attachment_id) = fields.log_attachment_id
		&& !attachment_on_ticket(db, attachment_id, ticket.id).await?
	{
		return Err(SupportError::invalid(
			"log_attachment_id isn't a file on this ticket"
		)
		.into());
	}
	let fields = scrub_fields(fields);
	check_personal(&fields, &ticket_blocklist(db, ticket).await?)?;
	let panel = panel_origin(state);
	let body = render(&fields, Some((ticket.number, ticket.id)), panel.as_deref());
	let project_id = project_for(db, repo, ticket).await?;
	let stored = serde_json::to_value(&fields)
		.map_err(|error| SupportError::internal(error.to_string()))?;
	Ok(Prepared {
		project_id,
		github_title: neutralize(&fields.title),
		title: fields.title,
		body,
		fields: stored
	})
}

pub(in crate::api::support) struct NewIssue<'a> {
	pub(in crate::api::support) project_id: Option<Uuid>,
	pub(in crate::api::support) repo: &'a str,
	pub(in crate::api::support) title: &'a str,
	pub(in crate::api::support) fields: Value,
	pub(in crate::api::support) created_by: Option<i32>,
	pub(in crate::api::support) agent_run_id: Option<Uuid>,
	pub(in crate::api::support) draft_reason: Option<&'a str>,
	pub(in crate::api::support) body_ticket_id: Option<Uuid>
}

async fn start_filing(
	db: &DatabaseConnection,
	staff: &SupportStaff,
	ticket_id: Uuid,
	new: NewIssue<'_>
) -> Result<support_issues::Model, IssueError> {
	let txn = db.begin().await?;
	let ticket = SupportTickets::find_by_id(ticket_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	if filing_in_progress(&txn, ticket.id).await? {
		return Err(SupportError::conflict(
			"issue_filing",
			"An issue for this ticket is being filed right now. Check the ticket in a \
			 moment."
		)
		.into());
	}
	let issue = insert_pending(&txn, new).await?;
	SupportTicketIssues::insert(support_ticket_issues::ActiveModel {
		ticket_id: Set(ticket.id),
		issue_id: Set(issue.id),
		linked_by: Set(Some(staff.user.id)),
		agent_run_id: Set(None),
		created_at: Set(Utc::now().fixed_offset()),
		after_fix_at: Set(None)
	})
	.exec_without_returning(&txn)
	.await?;
	txn.commit().await?;
	Ok(issue)
}

pub(in crate::api::support) async fn filing_in_progress(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	let since = (Utc::now() - FILING_WINDOW).fixed_offset();
	let pending = SupportTicketIssues::find()
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket_id))
		.filter(support_issues::Column::State.eq(SupportIssueState::Draft))
		.filter(support_issues::Column::DraftReason.is_null())
		.filter(support_issues::Column::Number.is_null())
		.filter(support_issues::Column::CreatedAt.gt(since))
		.count(db)
		.await?;
	Ok(pending > 0)
}

pub(in crate::api::support) async fn insert_pending(
	db: &impl ConnectionTrait,
	new: NewIssue<'_>
) -> Result<support_issues::Model, DbErr> {
	support_issues::ActiveModel {
		id: Set(Uuid::now_v7()),
		project_id: Set(new.project_id),
		repo: Set(new.repo.to_owned()),
		number: Set(None),
		url: Set(None),
		title: Set(new.title.to_owned()),
		state: Set(SupportIssueState::Draft),
		duplicate_of: Set(None),
		fields: Set(new.fields),
		draft_reason: Set(new.draft_reason.map(str::to_owned)),
		fixed_in_version: Set(None),
		fixed_mod_id: Set(None),
		pr_url: Set(None),
		pr_state: Set(None),
		created_by: Set(new.created_by),
		agent_run_id: Set(new.agent_run_id),
		created_at: Set(Utc::now().fixed_offset()),
		filed_at: Set(None),
		closed_at: Set(None),
		gone_at: Set(None),
		gone_reason: Set(None),
		count_comment_id: Set(None),
		count_comment_due_at: Set(None),
		after_fix_at: Set(None),
		body_ticket_id: Set(new.body_ticket_id),
		retry_at: Set(
			(new.draft_reason == Some(GITHUB_ERROR)).then(|| Utc::now().fixed_offset())
		)
	}
	.insert(db)
	.await
}

pub(in crate::api::support) async fn mark_filed(
	db: &impl ConnectionTrait,
	issue: support_issues::Model,
	created: &CreatedIssue
) -> Result<support_issues::Model, DbErr> {
	let mut active: support_issues::ActiveModel = issue.into();
	active.state = Set(SupportIssueState::Open);
	active.number = Set(i32::try_from(created.number).ok());
	active.url = Set(Some(created.html_url.clone()));
	active.draft_reason = Set(None);
	active.retry_at = Set(None);
	active.filed_at = Set(Some(Utc::now().fixed_offset()));
	active.update(db).await
}

pub(super) async fn issue_event(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	actor: Option<i32>,
	issue: &support_issues::Model
) -> Result<(), DbErr> {
	let action = if issue.state == SupportIssueState::Draft {
		"draft"
	} else {
		"filed"
	};
	events::write(
		db,
		ticket_id,
		actor,
		"issue",
		json!({
			"action": action,
			"issue_id": issue.id,
			"repo": issue.repo,
			"number": issue.number,
			"url": issue.url,
			"draft_reason": issue.draft_reason,
		})
	)
	.await?;
	Ok(())
}

struct Filer<'a> {
	state: &'a ApiState,
	staff: &'a SupportStaff,
	ticket_id: Uuid
}

struct Recorded {
	issue: support_issues::Model,
	ticket: support_tickets::Model,
	user: Option<user::Model>,
	lines: Vec<support_messages::Model>,
	wake: Option<&'static str>
}

impl Filer<'_> {
	async fn filed(
		&self,
		pending: support_issues::Model,
		created: &CreatedIssue
	) -> Result<(StatusCode, Json<IssueView>), IssueError> {
		let recorded = match self.record_filed(pending.clone(), created).await {
			Ok(recorded) => recorded,
			Err(error) => {
				tracing::error!(
					%error,
					issue_id = %pending.id,
					repo = pending.repo,
					number = created.number,
					url = created.html_url,
					"the GitHub issue was filed but resolving its ticket failed"
				);
				if let Err(second) =
					mark_filed(&self.state.database, pending.clone(), created).await
				{
					tracing::error!(
						error = %second,
						issue_id = %pending.id,
						repo = pending.repo,
						number = created.number,
						url = created.html_url,
						"the GitHub issue was filed but its row is still a draft"
					);
				}
				return Err(IssueError::FiledNotRecorded {
					issue_id: pending.id,
					number: created.number,
					url: created.html_url.clone()
				});
			}
		};
		let runtime = &self.state.support_runtime;
		runtime.stream().wake();
		runtime.staff_events().ticket_updated(&recorded.ticket);
		if let Some(wake) = recorded.wake {
			runtime.agent_events().wake(&recorded.ticket, wake);
		}
		runtime
			.staff_events()
			.messages(&recorded.ticket, &recorded.lines);
		if let Some(user) = &recorded.user {
			announce_messages(self.state, user, &recorded.ticket, recorded.lines).await;
			announce_ticket(self.state, user, &recorded.ticket).await;
		}
		issue_sync::tracker_attach(&recorded.issue.repo, recorded.issue.number);
		Ok((StatusCode::CREATED, Json(IssueView::of(recorded.issue))))
	}

	async fn record_filed(
		&self,
		pending: support_issues::Model,
		created: &CreatedIssue
	) -> Result<Recorded, IssueError> {
		let cipher = self.state.support_runtime.cipher()?;
		let me = self.staff.user.id;
		let txn = self.state.database.begin().await?;
		let ticket = locked_ticket(&txn, self.ticket_id).await?;
		let (contact, user) = owner(&txn, &ticket).await?;
		let issue = mark_filed(&txn, pending, created).await?;
		issue_event(&txn, ticket.id, Some(me), &issue).await?;
		let (ticket, lines, wake) =
			resolve_filed(&txn, cipher, Some(self.staff), &contact, ticket).await?;
		txn.commit().await?;
		Ok(Recorded {
			issue,
			ticket,
			user,
			lines,
			wake
		})
	}

	async fn failed(
		&self,
		pending: support_issues::Model,
		error: &GitHubError
	) -> Result<(StatusCode, Json<IssueView>), IssueError> {
		let me = self.staff.user.id;
		let txn = self.state.database.begin().await?;
		let ticket = locked_ticket(&txn, self.ticket_id).await?;
		let (_, user) = owner(&txn, &ticket).await?;
		let issue_id = pending.id;
		let retry_at = issue_sync::retry_after(error, &pending);
		let mut active: support_issues::ActiveModel = pending.into();
		active.draft_reason = Set(Some(GITHUB_ERROR.to_owned()));
		active.retry_at = Set(retry_at);
		let issue = active.update(&txn).await?;
		issue_event(&txn, ticket.id, Some(me), &issue).await?;
		let held = hold(&txn, ticket, me).await?;
		txn.commit().await?;

		self.state
			.support_runtime
			.staff_events()
			.ticket_updated(&held);
		if let Some(user) = &user {
			announce_ticket(self.state, user, &held).await;
		}
		Err(IssueError::GitHubUnavailable { issue_id })
	}
}

type Filed = (
	support_tickets::Model,
	Vec<support_messages::Model>,
	Option<&'static str>
);

pub(in crate::api::support) async fn resolve_filed(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	staff: Option<&SupportStaff>,
	contact: &support_contacts::Model,
	ticket: support_tickets::Model
) -> Result<Filed, DbErr> {
	let resolution = SupportResolution::BugFiled;
	if ticket.status == SupportTicketStatus::Closed
		|| (ticket.status == SupportTicketStatus::Resolved
			&& ticket.resolution == Some(resolution))
	{
		return Ok((ticket, Vec::new(), None));
	}
	let (actor, reason) = match staff {
		Some(staff) => (Some(staff.user.id), "staff"),
		None => (None, "issue_filed")
	};
	let ticket =
		match tickets::auto_resolve(db, ticket, resolution, None, actor, reason, false)
			.await?
		{
			Ok(resolved) => resolved,
			Err(kept) => {
				let kept = issue_sync::end_hold(db, kept, actor).await?;
				return Ok((kept.ticket, Vec::new(), kept.wake));
			}
		};
	let (in_game, on_discord, rating) = match staff {
		Some(staff) =>
			solved_lines(resolution, &public_name::shown_name(db, &staff.user).await?),
		None => (
			copy::BUG_FILED_SOLVED.to_owned(),
			copy::BUG_FILED_SOLVED,
			true
		)
	};
	let line = messages::system_line(db, cipher, ticket.id, &in_game).await?;
	discord::solved_line(db, cipher, contact, &ticket, on_discord, rating).await?;
	Ok((ticket, vec![line], None))
}

pub(super) async fn locked_ticket(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<support_tickets::Model, IssueError> {
	Ok(SupportTickets::find_by_id(ticket_id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?)
}

pub(in crate::api::support) async fn ticket_blocklist(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Vec<String>, IssueError> {
	let (contact, user) = owner(db, ticket).await?;
	let discord_name = match &user {
		Some(user) => contacts::discord_link_of(db, user.id)
			.await?
			.and_then(|link| link.username),
		None => None
	};
	Ok(blocklist(&contact, user.as_ref(), discord_name.as_deref()))
}

pub(super) fn panel_origin(state: &ApiState) -> Option<String> {
	state
		.dashboard_origins
		.first()
		.and_then(|origin| origin.to_str().ok())
		.map(|origin| origin.trim_end_matches('/').to_owned())
}

pub(in crate::api::support) async fn owner(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<(support_contacts::Model, Option<user::Model>), IssueError> {
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	Ok((contact, user))
}

async fn hold(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: i32
) -> Result<support_tickets::Model, IssueError> {
	Ok(issue_sync::hold(db, ticket, Some(actor)).await?)
}

pub(super) async fn attachment_on_ticket(
	db: &impl ConnectionTrait,
	attachment_id: Uuid,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	let found = SupportAttachments::find()
		.inner_join(SupportMessages)
		.filter(support_attachments::Column::Id.eq(attachment_id))
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.count(db)
		.await?;
	Ok(found > 0)
}

async fn project_for(
	db: &impl ConnectionTrait,
	repo: &str,
	ticket: &support_tickets::Model
) -> Result<Option<Uuid>, DbErr> {
	let matching: Vec<Uuid> = SupportProjects::find()
		.filter(support_projects::Column::GithubRepo.eq(repo))
		.select_only()
		.column(support_projects::Column::Id)
		.into_tuple()
		.all(db)
		.await?;
	if let [only] = matching.as_slice() {
		return Ok(Some(*only));
	}
	Ok(ticket
		.project_ids
		.iter()
		.find(|id| matching.contains(id))
		.or_else(|| ticket.project_ids.first())
		.copied())
}

fn text(field: &'static str, value: String, max: usize) -> Result<String, SupportError> {
	let value = value.replace("\r\n", "\n").trim().to_owned();
	if value.is_empty() {
		return Err(SupportError::invalid(format!("{field} can't be empty")));
	}
	if value.chars().count() > max {
		return Err(SupportError::invalid(format!(
			"{field} can be at most {max} characters"
		)));
	}
	Ok(value)
}

fn optional(
	field: &'static str,
	value: Option<String>,
	max: usize
) -> Result<Option<String>, SupportError> {
	match value {
		Some(value) if !value.trim().is_empty() => text(field, value, max).map(Some),
		_ => Ok(None)
	}
}

pub(in crate::api::support) fn clean(
	fields: IssueFields
) -> Result<IssueFields, SupportError> {
	let title = text("title", fields.title, MAX_TITLE_CHARS)?;
	if title.contains('\n') {
		return Err(SupportError::invalid("title must be one line"));
	}
	let steps: Vec<String> = fields
		.steps
		.into_iter()
		.filter(|step| !step.trim().is_empty())
		.map(|step| text("steps", step, MAX_FIELD_CHARS))
		.collect::<Result<_, _>>()?;
	if steps.is_empty() || steps.len() > MAX_STEPS {
		return Err(SupportError::invalid(format!(
			"steps needs between 1 and {MAX_STEPS} entries"
		)));
	}
	let logs = optional("logs", fields.logs, MAX_LOG_CHARS)?;
	if logs
		.as_ref()
		.is_some_and(|logs| logs.lines().count() > MAX_LOG_LINES)
	{
		return Err(SupportError::invalid(format!(
			"logs can hold at most {MAX_LOG_LINES} lines"
		)));
	}
	Ok(IssueFields {
		title,
		summary: text("summary", fields.summary, MAX_FIELD_CHARS)?,
		steps,
		expected: text("expected", fields.expected, MAX_FIELD_CHARS)?,
		actual: text("actual", fields.actual, MAX_FIELD_CHARS)?,
		versions: text("versions", fields.versions, MAX_FIELD_CHARS)?,
		logs,
		log_attachment_id: fields.log_attachment_id,
		problem_areas: optional("problem_areas", fields.problem_areas, MAX_FIELD_CHARS)?
	})
}

fn replace_all(regex: &LazyLock<Option<Regex>>, text: &str, with: &str) -> String {
	match regex.as_ref() {
		Some(regex) => regex.replace_all(text, with).into_owned(),
		None => text.to_owned()
	}
}

fn scrub(text: &str) -> String {
	let kept: Vec<&str> = text
		.split('\n')
		.filter(|line| !line.contains("[CHAT]"))
		.collect();
	let text = kept.join("\n");
	let text = replace_all(&UUID, &text, "<uuid>");
	let text = replace_all(&CONNECTING, &text, "${1}<server>");
	let Some(regex) = HOST_PORT.as_ref() else {
		return text;
	};
	regex
		.replace_all(&text, |found: &Captures<'_>| {
			if source_line(&found[0]) {
				found[0].to_owned()
			} else {
				"<server>".to_owned()
			}
		})
		.into_owned()
}

fn source_line(text: &str) -> bool {
	text.rsplit_once(':')
		.is_some_and(|(file, _)| {
			[".java", ".kt", ".scala"].iter().any(|end| file.ends_with(end))
		})
}

pub(super) fn scrub_fields(fields: IssueFields) -> IssueFields {
	IssueFields {
		title: scrub(&fields.title),
		summary: scrub(&fields.summary),
		steps: fields.steps.iter().map(|step| scrub(step)).collect(),
		expected: scrub(&fields.expected),
		actual: scrub(&fields.actual),
		versions: scrub(&fields.versions),
		logs: fields.logs.as_deref().map(scrub),
		log_attachment_id: fields.log_attachment_id,
		problem_areas: fields.problem_areas.as_deref().map(scrub)
	}
}

pub(super) fn blocklist(
	contact: &support_contacts::Model,
	user: Option<&user::Model>,
	discord_name: Option<&str>
) -> Vec<String> {
	let mut names = vec![contact.display_name.clone()];
	names.extend(contact.discord_username.clone());
	names.extend(discord_name.map(str::to_owned));
	names.extend(contact.discord_user_id.clone());
	if let Some(user) = user {
		names.extend(user.username.clone());
		names.push(user.minecraft_uuid.hyphenated().to_string());
		names.push(user.minecraft_uuid.simple().to_string());
	}
	let mut blocked: Vec<String> = names
		.into_iter()
		.map(|name| name.trim().to_lowercase())
		.filter(|name| !name.is_empty())
		.collect();
	blocked.sort();
	blocked.dedup();
	blocked
}

fn public_domain(host: &str) -> bool {
	PUBLIC_DOMAINS.iter().any(|domain| {
		host == *domain
			|| host
				.strip_suffix(domain)
				.is_some_and(|rest| rest.ends_with('.'))
	})
}

fn server_host(text: &str) -> bool {
	let Some(regex) = HOSTNAME.as_ref() else {
		return false;
	};
	regex.find_iter(text).any(|found| {
		let host = found.as_str().to_lowercase();
		let labels: Vec<&str> = host.split('.').collect();
		let package = labels.len() > 2
			&& labels
				.first()
				.is_some_and(|root| PACKAGE_ROOTS.contains(root));
		labels.last().is_some_and(|tld| SERVER_TLDS.contains(tld))
			&& !package
			&& !public_domain(&host)
	})
}

fn personal(text: &str, blocked: &[String]) -> bool {
	if redaction::redact(text) != text || server_host(text) {
		return true;
	}
	let lower = text.to_lowercase();
	blocked.iter().any(|name| {
		if name.chars().count() >= MIN_SUBSTRING_CHARS {
			lower.contains(name.as_str())
		} else {
			whole_word(&lower, name)
		}
	})
}

fn word_char(ch: Option<char>) -> bool {
	ch.is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
}

fn whole_word(text: &str, word: &str) -> bool {
	text.match_indices(word).any(|(start, found)| {
		!word_char(text[..start].chars().next_back())
			&& !word_char(text[start + found.len()..].chars().next())
	})
}

pub(in crate::api::support) fn public_value(
	text: &str,
	blocked: &[String]
) -> Option<String> {
	let text = text.trim();
	(!text.is_empty() && scrub(text) == text && !personal(text, blocked))
		.then(|| prose(text))
}

pub(super) fn check_personal(
	fields: &IssueFields,
	blocked: &[String]
) -> Result<(), IssueError> {
	let checks: [(&'static str, Vec<&str>); 8] = [
		("title", vec![fields.title.as_str()]),
		("summary", vec![fields.summary.as_str()]),
		("steps", fields.steps.iter().map(String::as_str).collect()),
		("expected", vec![fields.expected.as_str()]),
		("actual", vec![fields.actual.as_str()]),
		("versions", vec![fields.versions.as_str()]),
		("logs", fields.logs.as_deref().into_iter().collect()),
		(
			"problem_areas",
			fields.problem_areas.as_deref().into_iter().collect()
		)
	];
	for (field, values) in checks {
		if values.into_iter().any(|value| personal(value, blocked)) {
			return Err(IssueError::PersonalData { field });
		}
	}
	Ok(())
}

pub(super) fn neutralize(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	for ch in text.chars() {
		out.push(ch);
		if matches!(ch, '@' | '#') {
			out.push(ZERO_WIDTH);
		}
	}
	let out = replace_all(&GH_REFERENCE, &out, &format!("${{1}}{ZERO_WIDTH}-${{2}}"));
	out.replace("github.com", &format!("github{ZERO_WIDTH}.com"))
}

fn prose(text: &str) -> String {
	let mut escaped = String::with_capacity(text.len());
	for ch in text.chars() {
		match ch {
			'\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '~' | '!' => {
				escaped.push('\\');
				escaped.push(ch);
			}
			'&' => escaped.push_str("&amp;"),
			_ => escaped.push(ch)
		}
	}
	neutralize(&escaped)
}

fn fence(text: &str) -> String {
	let mut longest = 0;
	let mut run = 0;
	for ch in text.chars() {
		if ch == '`' {
			run += 1;
			longest = longest.max(run);
		} else {
			run = 0;
		}
	}
	"`".repeat((longest + 1).max(3))
}

impl IssueFields {
	pub(super) fn without_ticket_details(self) -> Self {
		Self {
			versions: String::new(),
			logs: None,
			log_attachment_id: None,
			..self
		}
	}
}

pub(super) fn render(
	fields: &IssueFields,
	ticket: Option<(i64, Uuid)>,
	panel: Option<&str>
) -> String {
	let mut body = String::new();
	body.push_str("### Summary\n\n");
	body.push_str(&prose(&fields.summary));
	body.push_str("\n\n### Steps to reproduce\n\n");
	for (index, step) in fields.steps.iter().enumerate() {
		body.push_str(&format!("{}. {}\n", index + 1, prose(step)));
	}
	body.push_str("\n### Expected / actual\n\n");
	body.push_str(&format!("Expected: {}\n\n", prose(&fields.expected)));
	body.push_str(&format!("Actual: {}\n\n", prose(&fields.actual)));
	if !fields.versions.trim().is_empty() {
		body.push_str("### Affected versions\n\n");
		body.push_str(&prose(&fields.versions));
		body.push_str("\n\n");
	}
	if fields.logs.is_some() || fields.log_attachment_id.is_some() {
		body.push_str("### Logs\n\n");
		if let Some(logs) = &fields.logs {
			let fence = fence(logs);
			body.push_str(&format!(
				"<details>\n<summary>Log \
				 lines</summary>\n\n{fence}\n{logs}\n{fence}\n\n</details>\n\n"
			));
		}
		if let (Some(attachment_id), Some(panel), Some((_, ticket_id))) =
			(fields.log_attachment_id, panel, ticket)
		{
			body.push_str(&format!(
				"[Full redacted \
				 log]({panel}/support/{ticket_id}?attachment={attachment_id})\n\n"
			));
		}
	}
	if let Some(areas) = &fields.problem_areas {
		body.push_str("### Likely problem areas\n\n");
		body.push_str(&prose(areas));
		body.push_str("\n\n");
	}
	if let Some((number, ticket_id)) = ticket {
		body.push_str("### Ticket\n\n");
		let label = format!("Support ticket #{ZERO_WIDTH}{number}");
		match panel {
			Some(panel) =>
				body.push_str(&format!("[{label}]({panel}/support/{ticket_id})\n")),
			None => body.push_str(&format!("{label}\n"))
		}
	}
	body
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{
		IssueFields,
		fence,
		neutralize,
		personal,
		prose,
		render,
		scrub,
		server_host
	};

	fn fields() -> IssueFields {
		IssueFields {
			title: "Crash on start".to_owned(),
			summary: "The game crashes @everyone see #12".to_owned(),
			steps: vec!["Open the game".to_owned()],
			expected: "It starts".to_owned(),
			actual: "It crashes".to_owned(),
			versions: "PolyPlus 1.2.3".to_owned(),
			logs: Some("line ``` one".to_owned()),
			log_attachment_id: None,
			problem_areas: None
		}
	}

	#[test]
	fn the_pass_drops_chat_and_replaces_ids_and_servers() {
		let log = "[CHAT] hello\nUUID of player is \
		           069a79f4-44e9-4726-a5be-fca90e38aaf5\nConnecting to mc.example.net., \
		           25565\njoined play.example.org:25565";
		let scrubbed = scrub(log);
		assert!(!scrubbed.contains("[CHAT]"));
		assert!(scrubbed.contains("<uuid>"));
		assert!(scrubbed.contains("Connecting to <server>"));
		assert!(scrubbed.contains("joined <server>"));
		assert!(!scrubbed.contains("example"));
	}

	#[test]
	fn the_pass_keeps_stack_frame_line_numbers() {
		let frames = "at net.minecraft.client.Minecraft.run(Minecraft.java:842)\n\
		              at org.polyfrost.Main.start(Main.kt:17)";
		assert_eq!(scrub(frames), frames);
		assert!(!personal(frames, &[]));
		assert_eq!(scrub("lost play.example.org:25565"), "lost <server>");
	}

	#[test]
	fn mentions_and_references_are_neutralised() {
		let text = neutralize(
			"@dev see #12, owner/repo#3 and GH-4 at https://github.com/a/b/issues/5"
		);
		assert!(!text.contains("@dev"));
		assert!(!text.contains("#12"));
		assert!(!text.contains("repo#3"));
		assert!(!text.contains("GH-4"));
		assert!(!text.contains("github.com"));
		assert_eq!(prose("*bold* [x](y)"), "\\*bold\\* \\[x\\](y)");
	}

	#[test]
	fn logs_get_a_fence_longer_than_any_backtick_run() {
		assert_eq!(fence("no ticks"), "```");
		assert_eq!(fence("a ```` b"), "`````");
		let body = render(
			&fields(),
			Some((1234, Uuid::nil())),
			Some("https://panel.example")
		);
		assert!(body.contains("````\nline ``` one\n````"));
		assert!(body.contains("/support/00000000-0000-0000-0000-000000000000)"));
		assert!(!body.contains("@everyone"));
		let removed = render(
			&fields().without_ticket_details(),
			None,
			Some("https://panel.example")
		);
		assert!(!removed.contains("### Affected versions"));
		assert!(!removed.contains("### Logs"));
		assert!(!removed.contains("### Ticket"));
		assert!(!removed.contains("/support/"));
		assert!(removed.contains("### Summary"));
		assert!(personal("Played as Notch today", &["notch".to_owned()]));
		assert!(!personal("Played today", &["notch".to_owned()]));
	}

	#[test]
	fn server_hosts_count_as_personal_but_public_sites_and_packages_do_not() {
		assert!(server_host("I play on play.example.org every day"));
		assert!(server_host("joined MC.Example.NET"));
		assert!(!server_host(
			"see https://modrinth.com/mod/polyplus and docs.polyfrost.org"
		));
		assert!(!server_host(
			"at net.minecraft.client.Minecraft.run(Minecraft.java:42)"
		));
		assert!(!server_host(
			"PolyPlus 1.2.3 on Fabric 0.17.2, latest.log attached"
		));
		assert!(!server_host("org.polyfrost.oneconfig.internal"));
		assert!(server_host("come join mc.example.space"));
		assert!(server_host("we play on example.mc"));
		assert!(!server_host("net.minecraft.network"));
		assert!(!server_host("fabric.mod.json and polyplus.mixins.json"));
	}

	#[test]
	fn short_names_only_match_whole_words() {
		let blocked = ["jo".to_owned()];
		assert!(personal("asked jo about it", &blocked));
		assert!(personal("JO: it crashed", &blocked));
		assert!(!personal("joined a server", &blocked));
		assert!(!personal("major lag", &blocked));
	}
}
