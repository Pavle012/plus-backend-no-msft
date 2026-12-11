use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportTicketStatus},
	support_projects,
	support_test_builds,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	Set,
	Statement,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::{
	access::Viewer,
	routes::{IssuePath, visible_row},
	store::write_event
};
use crate::api::{
	ApiState,
	mcp::audit::stamp_event,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		contacts,
		copy,
		escalation,
		push::{Audience, PushKind},
		releases,
		staff::{
			access::{StaffGate, SupportStaff, owner_of},
			replies::{Reply, after_reply, send_reply, staff_header},
			test_builds::{BuildUpload, check_upload, presign_upload, project_on_ticket}
		},
		test_builds::{self, link_expiry}
	}
};

pub(super) type SendGate = StaffGate<{ perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;

const MAX_QUESTION_CHARS: usize = 500;
const SEND_EVENT: &str = "sent_to_tickets";
pub(super) const INCIDENT: &str = "incident";
pub(super) const BLOCKED: &str = "blocked";
pub(super) const CLOSED: &str = "closed";
pub(super) const GONE: &str = "gone";
const OVER_LIMIT: &str = "over_limit";
const WRONG_PROJECT: &str = "wrong_project";
const HAS_BUILD: &str = "has_build";
const NOT_SENT: &str = "not_sent";
const ERROR: &str = "error";

const LINKED_OPEN_SQL: &str = concat!(
	"SELECT k.id, (COALESCE(c.blocked_until > now(), false) OR COALESCE(u.blacklisted, \
	 false)) AS blocked ",
	"FROM support_tickets k ",
	"LEFT JOIN support_contacts c ON c.id = k.contact_id ",
	"LEFT JOIN \"user\" u ON u.id = c.user_id ",
	"WHERE k.status <> 'closed' AND (k.id IN (SELECT l.ticket_id FROM github_issues g ",
	"JOIN support_ticket_issues l ON l.issue_id = g.support_issue_id WHERE g.id = $1) ",
	"OR k.incident_id IN (SELECT i.id FROM github_issues g JOIN github_repos r ON r.id = \
	 g.repo_id JOIN support_incidents i ON ",
	incident_url_matches!(),
	" WHERE g.id = $1)) ORDER BY k.created_at DESC, k.id"
);

const LINKED_TICKETS_SQL: &str = concat!(
	"SELECT k.id FROM support_tickets k WHERE k.id IN (SELECT l.ticket_id FROM github_issues g ",
	"JOIN support_ticket_issues l ON l.issue_id = g.support_issue_id WHERE g.id = $1) ",
	"OR k.incident_id IN (SELECT i.id FROM github_issues g JOIN github_repos r ON r.id = \
	 g.repo_id JOIN support_incidents i ON ",
	incident_url_matches!(),
	" WHERE g.id = $1)"
);

const SOURCE_PAGE: i64 = 50;
const SOURCE_BUILDS_SQL: &str = concat!(
	"SELECT x.id FROM (SELECT DISTINCT ON (b.sha256) b.id FROM support_test_builds b ",
	"JOIN support_tickets k ON k.id = b.ticket_id WHERE b.ticket_id = ANY($1) AND ",
	"b.project_id = $2 AND b.sent_at IS NOT NULL AND NOT b.bad AND b.released_at IS NULL ",
	"AND b.expires_at > now() AND ($3 OR k.category IS DISTINCT FROM 'appeal') ",
	"ORDER BY b.sha256, b.id DESC) x WHERE $4::uuid IS NULL OR x.id < $4 ",
	"ORDER BY x.id DESC LIMIT $5"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum SendKind {
	TestBuild,
	Question
}

impl SendKind {
	fn as_str(self) -> &'static str {
		match self {
			Self::TestBuild => "test_build",
			Self::Question => "question"
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum TicketStatus {
	Sent,
	Skipped,
	Failed
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct TicketResult {
	pub(super) ticket_id: Uuid,
	pub(super) number: i64,
	pub(super) status: TicketStatus,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) reason: Option<&'static str>
}

impl TicketResult {
	pub(super) fn of(
		ticket: &support_tickets::Model,
		status: TicketStatus,
		reason: Option<&'static str>
	) -> Self {
		Self {
			ticket_id: ticket.id,
			number: ticket.number,
			status,
			reason
		}
	}
}

#[derive(Debug, FromQueryResult)]
struct LinkedRow {
	id: Uuid,
	blocked: bool
}

pub(super) struct Linked {
	pub(super) ticket: support_tickets::Model,
	pub(super) blocked: bool
}

pub(super) async fn linked_open(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	issue_id: Uuid
) -> Result<Vec<Linked>, DbErr> {
	let rows = LinkedRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		LINKED_OPEN_SQL,
		[issue_id.into()]
	))
	.all(db)
	.await?;
	if rows.is_empty() {
		return Ok(Vec::new());
	}
	let tickets = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(rows.iter().map(|row| row.id)))
		.all(db)
		.await?;
	let mut linked = Vec::with_capacity(rows.len());
	for row in rows {
		let Some(ticket) = tickets.iter().find(|ticket| ticket.id == row.id) else {
			continue;
		};
		if staff.ticket_access(db, ticket).await?.is_none() {
			continue;
		}
		linked.push(Linked {
			ticket: ticket.clone(),
			blocked: row.blocked
		});
	}
	Ok(linked)
}

pub(super) fn record_results(results: &[TicketResult]) -> serde_json::Value {
	json!(
		results
			.iter()
			.map(|result| json!({
				"ticket_id": result.ticket_id,
				"status": result.status,
				"reason": result.reason
			}))
			.collect::<Vec<_>>()
	)
}

pub(super) fn counts(results: &[TicketResult]) -> (usize, usize, usize) {
	results
		.iter()
		.fold((0, 0, 0), |(sent, skipped, failed), result| {
			match result.status {
				TicketStatus::Sent => (sent + 1, skipped, failed),
				TicketStatus::Skipped => (sent, skipped + 1, failed),
				TicketStatus::Failed => (sent, skipped, failed + 1)
			}
		})
}

struct Plan {
	targets: Vec<support_tickets::Model>,
	skipped: Vec<TicketResult>,
	over_limit: usize
}

async fn plan(
	state: &ApiState,
	staff: &SupportStaff,
	issue_id: Uuid,
	kind: SendKind,
	project: Option<&support_projects::Model>,
	source: Option<&support_test_builds::Model>
) -> SupportResult<Plan> {
	let db = &state.database;
	let max = usize::try_from(
		state
			.settings
			.get()
			.issue_tracker
			.send_to_tickets
			.max_tickets
	)
	.unwrap_or(usize::MAX);
	let mut plan = Plan {
		targets: Vec::new(),
		skipped: Vec::new(),
		over_limit: 0
	};
	for linked in linked_open(db, staff, issue_id).await? {
		let ticket = linked.ticket;
		let reason = if ticket.incident_id.is_some() {
			Some(INCIDENT)
		} else if linked.blocked {
			Some(BLOCKED)
		} else if kind == SendKind::TestBuild
			&& !match project {
				Some(project) => project_on_ticket(db, &ticket, project.id).await?,
				None => false
			} {
			Some(WRONG_PROJECT)
		} else if let Some(source) = source
			&& SupportTestBuilds::find()
				.filter(support_test_builds::Column::TicketId.eq(ticket.id))
				.filter(support_test_builds::Column::S3Key.eq(source.s3_key.clone()))
				.count(db)
				.await? > 0
		{
			Some(HAS_BUILD)
		} else if plan.targets.len() >= max {
			plan.over_limit += 1;
			Some(OVER_LIMIT)
		} else {
			None
		};
		match reason {
			Some(reason) => plan.skipped.push(TicketResult::of(
				&ticket,
				TicketStatus::Skipped,
				Some(reason)
			)),
			None => plan.targets.push(ticket)
		}
	}
	Ok(plan)
}

async fn project_of(
	db: &impl ConnectionTrait,
	project_id: Option<Uuid>
) -> Result<Option<support_projects::Model>, DbErr> {
	match project_id {
		Some(id) => SupportProjects::find_by_id(id).one(db).await,
		None => Ok(None)
	}
}

fn may_send(
	staff: &SupportStaff,
	viewer: &Viewer,
	project: Option<&support_projects::Model>,
	kind: SendKind
) -> SupportResult<()> {
	match kind {
		SendKind::Question => {
			let maintains =
				project.is_some_and(|project| viewer.maintained.contains(&project.id));
			if maintains || staff.holds(perm::MANAGE_SUPPORT) {
				Ok(())
			} else {
				Err(SupportError::Forbidden(
					"Only maintainers of this issue's project or MANAGE_SUPPORT holders \
					 can send questions to its tickets"
				))
			}
		}
		SendKind::TestBuild => {
			let Some(project) = project.filter(|project| !project.archived) else {
				return Err(SupportError::unprocessable(
					"no_project",
					"This issue has no active project, so test builds can't go out from \
					 it"
				));
			};
			if staff.holds(perm::SUPPORT_DEV)
				&& project.maintainer_ids.contains(&staff.user.id)
			{
				Ok(())
			} else {
				Err(SupportError::Forbidden(
					"Only the project's maintainers can send test builds"
				))
			}
		}
	}
}

async fn source_build(
	state: &ApiState,
	issue_id: Uuid,
	project: Option<&support_projects::Model>,
	build_id: Uuid
) -> SupportResult<support_test_builds::Model> {
	let db = &state.database;
	let build = SupportTestBuilds::find_by_id(build_id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if !linked_ticket_ids(db, issue_id).await?.contains(&build.ticket_id)
		|| project.is_none_or(|project| project.id != build.project_id)
	{
		return Err(SupportError::unprocessable(
			"not_linked",
			"Pick a test build that was sent on one of this issue's tickets"
		));
	}
	if build.sent_at.is_none() {
		return Err(SupportError::conflict(
			"not_sent",
			"That test build hasn't gone out yet"
		));
	}
	if build.bad {
		return Err(SupportError::conflict(
			"bad",
			"That test build was marked bad"
		));
	}
	if build.released_at.is_some() {
		return Err(SupportError::conflict(
			"released",
			"That test build's fix has already shipped"
		));
	}
	if build.expires_at <= Utc::now().fixed_offset() {
		return Err(SupportError::gone(
			"expired",
			"That test build's link has expired"
		));
	}
	Ok(build)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PreviewBody {
	kind: SendKind,
	test_build_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PreviewTicket {
	ticket_id: Uuid,
	number: i64,
	send: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	reason: Option<&'static str>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct SendPreview {
	kind: SendKind,
	will_reach: usize,
	max_tickets: u32,
	over_limit: usize,
	tickets: Vec<PreviewTicket>
}

pub(super) fn preview_doc(op: TransformOperation) -> TransformOperation {
	op.id("previewSendToLinkedTickets")
		.summary("Which linked tickets a send would reach")
		.description(
			"Reads only. Lists the issue's linked tickets that aren't closed and that \
			 the caller can open, plus the tickets of incidents filed against the \
			 issue, newest first, with `send: true` for the ones a send \
			 would reach. Skipped tickets carry a `reason`: `incident` (they get the \
			 incident's messages), `blocked`, `over_limit` (past \
			 `issue_tracker.send_to_tickets.max_tickets`, newest kept), and for test \
			 builds `wrong_project` or `has_build` (the ticket already has the build \
			 named by `test_build_id`). `kind: test_build` needs `SUPPORT_DEV` as a \
			 maintainer of the issue's project; `kind: question` also takes \
			 `MANAGE_SUPPORT`."
		)
		.tag("issues")
}

pub(super) async fn preview(
	State(state): State<ApiState>,
	StaffGate(staff): SendGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<PreviewBody>
) -> SupportResult<Json<SendPreview>> {
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	let row = visible_row(&state, &viewer, path.id).await?;
	let project = project_of(db, row.project_id).await?;
	may_send(&staff, &viewer, project.as_ref(), body.kind)?;
	let source = match (body.kind, body.test_build_id) {
		(SendKind::TestBuild, Some(id)) =>
			Some(source_build(&state, path.id, project.as_ref(), id).await?),
		_ => None
	};
	let plan = plan(
		&state,
		&staff,
		path.id,
		body.kind,
		project.as_ref(),
		source.as_ref()
	)
	.await?;
	let mut tickets: Vec<PreviewTicket> = plan
		.targets
		.iter()
		.map(|ticket| PreviewTicket {
			ticket_id: ticket.id,
			number: ticket.number,
			send: true,
			reason: None
		})
		.collect();
	tickets.extend(plan.skipped.iter().map(|result| PreviewTicket {
		ticket_id: result.ticket_id,
		number: result.number,
		send: false,
		reason: result.reason
	}));
	Ok(Json(SendPreview {
		kind: body.kind,
		will_reach: plan.targets.len(),
		max_tickets: state
			.settings
			.get()
			.issue_tracker
			.send_to_tickets
			.max_tickets,
		over_limit: plan.over_limit,
		tickets
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct UploadBody {
	label: String,
	file_name: String,
	size_bytes: i64,
	sha256: String,
	target_version: Option<String>,
	mod_id: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SendBody {
	kind: SendKind,
	test_build_id: Option<Uuid>,
	upload: Option<UploadBody>,
	text: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct SendOutcome {
	id: Uuid,
	kind: SendKind,
	sent: usize,
	skipped: usize,
	failed: usize,
	results: Vec<TicketResult>,
	test_build_batch_id: Option<Uuid>,
	upload: Option<BuildUpload>
}

pub(super) fn send_doc(op: TransformOperation) -> TransformOperation {
	op.id("sendToLinkedTickets")
		.summary("Send a test build or a question to every open linked ticket")
		.description(
			"Reaches the tickets `previewSendToLinkedTickets` marks `send: true` and \
			 answers with a result per ticket: `sent`, `skipped` (with the preview's \
			 `reason`, or `closed` and `gone` when a ticket changed meanwhile) or \
			 `failed`. `kind: question` takes `text` (at most 500 characters), sent as \
			 a helper reply from the caller that doesn't claim tickets; it needs a \
			 maintainer of the issue's project or `MANAGE_SUPPORT`. `kind: test_build` \
			 needs `SUPPORT_DEV` as a maintainer of the issue's project and takes \
			 either `test_build_id`, a build already sent on one of the issue's \
			 tickets, or `upload` (`label`, `file_name`, `size_bytes`, `sha256`, \
			 optional `target_version` and `mod_id`). Every ticket gets its own build \
			 sharing the file and `test_build_batch_id`. With `upload` the answer \
			 carries a pre-signed `upload` like `createSupportTestBuild`, and the \
			 tickets get the build once the file lands. Test builds go out from the \
			 panel only, not over MCP. `409 no_tickets` when no ticket can get it."
		)
		.tag("issues")
}

fn over_mcp() -> bool { stamp_event(json!({})).get("via").is_some() }

fn clean(value: Option<String>) -> Option<String> {
	value
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty())
}

async fn ask(
	state: &ApiState,
	staff: &SupportStaff,
	ticket_id: Uuid,
	text: &str
) -> SupportResult<Option<&'static str>> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let Some(ticket) = releases::lock_ticket(&txn, ticket_id).await? else {
		return Ok(Some(GONE));
	};
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(Some(CLOSED));
	}
	let name = contacts::display_name(&staff.user);
	let sent = send_reply(&txn, cipher, ticket, Reply {
		author_kind: SupportAuthorKind::Staff,
		author_user_id: Some(staff.user.id),
		header: Some(staff_header(&name)),
		content: text,
		macro_id: None,
		article_id: None,
		agent_run_id: None,
		keep_status: false
	})
	.await?;
	txn.commit().await?;
	after_reply(state, &sent).await;
	escalation::after_team_message(state, staff.user.id, &sent.message).await;
	if let Some(owner) = owner_of(&sent.ticket)
		&& owner != staff.user.id
	{
		state.support_runtime.push().ticket(
			Audience::User(owner),
			PushKind::OwnerReply,
			&sent.ticket,
			Some(copy::helper_replied(&name, sent.ticket.number))
		);
	}
	Ok(None)
}

fn build_row(
	id: Uuid,
	ticket: &support_tickets::Model,
	project_id: Uuid,
	uploader: i32,
	batch_id: Uuid,
	file: &FileFacts
) -> support_test_builds::ActiveModel {
	let now = Utc::now().fixed_offset();
	support_test_builds::ActiveModel {
		id: Set(id),
		ticket_id: Set(ticket.id),
		project_id: Set(project_id),
		label: Set(file.label.clone()),
		s3_key: Set(file.s3_key.clone()),
		file_name: Set(file.file_name.clone()),
		sha256: Set(file.sha256.clone()),
		size_bytes: Set(file.size_bytes),
		uploaded_by: Set(Some(uploader)),
		target_version: Set(file.target_version.clone()),
		mod_id: Set(file.mod_id.clone()),
		bad: Set(false),
		bad_reason: Set(None),
		released_at: Set(None),
		created_at: Set(now),
		expires_at: Set(link_expiry(now)),
		sent_at: Set(None),
		target_set_at: Set(file.target_version.is_some().then_some(now)),
		batch_id: Set(Some(batch_id))
	}
}

struct FileFacts {
	label: String,
	s3_key: String,
	file_name: String,
	sha256: String,
	size_bytes: i64,
	target_version: Option<String>,
	mod_id: Option<String>
}

async fn insert_builds(
	db: &impl ConnectionTrait,
	targets: &[support_tickets::Model],
	project_id: Uuid,
	uploader: i32,
	batch_id: Uuid,
	file: &FileFacts
) -> Result<Vec<Uuid>, DbErr> {
	let ids: Vec<Uuid> = targets.iter().map(|_| Uuid::now_v7()).collect();
	let rows = targets
		.iter()
		.zip(&ids)
		.map(|(ticket, id)| build_row(*id, ticket, project_id, uploader, batch_id, file));
	SupportTestBuilds::insert_many(rows)
		.exec_without_returning(db)
		.await?;
	Ok(ids)
}

pub(super) async fn send(
	State(state): State<ApiState>,
	StaffGate(staff): SendGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<SendBody>
) -> SupportResult<Json<SendOutcome>> {
	state.support_runtime.cipher()?;
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	let row = visible_row(&state, &viewer, path.id).await?;
	let project = project_of(db, row.project_id).await?;
	may_send(&staff, &viewer, project.as_ref(), body.kind)?;
	let text = match body.kind {
		SendKind::Question => {
			let text = clean(body.text)
				.ok_or_else(|| SupportError::invalid("Write the question first"))?;
			if text.chars().count() > MAX_QUESTION_CHARS {
				return Err(SupportError::unprocessable(
					"too_long",
					"Keep the question to 500 characters"
				));
			}
			Some(text)
		}
		SendKind::TestBuild => {
			if over_mcp() {
				return Err(SupportError::Forbidden(
					"Test builds go out from the panel, not over MCP"
				));
			}
			if body.test_build_id.is_some() == body.upload.is_some() {
				return Err(SupportError::invalid("Send either test_build_id or upload"));
			}
			None
		}
	};
	let source = match (body.kind, body.test_build_id) {
		(SendKind::TestBuild, Some(id)) =>
			Some(source_build(&state, path.id, project.as_ref(), id).await?),
		_ => None
	};
	let checked = match (&body.kind, &body.upload) {
		(SendKind::TestBuild, Some(upload)) => Some(check_upload(
			&upload.label,
			&upload.file_name,
			upload.size_bytes,
			&upload.sha256
		)?),
		_ => None
	};
	let plan = plan(
		&state,
		&staff,
		path.id,
		body.kind,
		project.as_ref(),
		source.as_ref()
	)
	.await?;
	if plan.targets.is_empty() {
		return Err(SupportError::conflict(
			"no_tickets",
			"None of the linked tickets can get this"
		));
	}
	let mut results: Vec<TicketResult> = Vec::new();
	let mut batch = None;
	let mut presigned = None;
	match (text.as_deref(), source, checked, project.as_ref()) {
		(Some(text), ..) =>
			for ticket in &plan.targets {
				let result = match ask(&state, &staff, ticket.id, text).await {
					Ok(None) => TicketResult::of(ticket, TicketStatus::Sent, None),
					Ok(Some(reason)) =>
						TicketResult::of(ticket, TicketStatus::Skipped, Some(reason)),
					Err(error) => {
						tracing::warn!(%error, ticket_id = %ticket.id, "couldn't send a question to a linked ticket");
						TicketResult::of(ticket, TicketStatus::Failed, Some(ERROR))
					}
				};
				results.push(result);
			},
		(None, Some(source), _, Some(project)) => {
			let batch_id = source.batch_id.unwrap_or_else(Uuid::now_v7);
			let file = FileFacts {
				label: source.label.clone(),
				s3_key: source.s3_key.clone(),
				file_name: source.file_name.clone(),
				sha256: source.sha256.clone(),
				size_bytes: source.size_bytes,
				target_version: source.target_version.clone(),
				mod_id: source.mod_id.clone()
			};
			let txn = db.begin().await?;
			if source.batch_id.is_none() {
				SupportTestBuilds::update_many()
					.col_expr(support_test_builds::Column::BatchId, Expr::value(batch_id))
					.filter(support_test_builds::Column::Id.eq(source.id))
					.exec(&txn)
					.await?;
			}
			let ids = insert_builds(
				&txn,
				&plan.targets,
				project.id,
				staff.user.id,
				batch_id,
				&file
			)
			.await?;
			txn.commit().await?;
			for (ticket, id) in plan.targets.iter().zip(ids) {
				let result = match test_builds::send(&state, id).await {
					Ok(true) => TicketResult::of(ticket, TicketStatus::Sent, None),
					Ok(false) => {
						let sent = SupportTestBuilds::find_by_id(id)
							.filter(support_test_builds::Column::SentAt.is_not_null())
							.count(db)
							.await? > 0;
						if sent {
							TicketResult::of(ticket, TicketStatus::Sent, None)
						} else {
							TicketResult::of(ticket, TicketStatus::Failed, Some(NOT_SENT))
						}
					}
					Err(error) => {
						tracing::warn!(%error, ticket_id = %ticket.id, "couldn't send a test build to a linked ticket");
						TicketResult::of(ticket, TicketStatus::Failed, Some(ERROR))
					}
				};
				results.push(result);
			}
			batch = Some(batch_id);
		}
		(None, None, Some(upload), Some(project)) => {
			let body_upload = body.upload.as_ref();
			let (target_version, mod_id) =
				match clean(body_upload.and_then(|upload| upload.target_version.clone()))
				{
					Some(version) => {
						let target = releases::target(
							db,
							project.id,
							clean(body_upload.and_then(|upload| upload.mod_id.clone())),
							&version
						)
						.await?;
						(Some(target.version), target.mod_id)
					}
					None => (None, None)
				};
			let batch_id = Uuid::now_v7();
			let key = format!("support/builds/batch/{}", batch_id.simple());
			let file = FileFacts {
				label: upload.label.clone(),
				s3_key: key.clone(),
				file_name: upload.file_name.clone(),
				sha256: upload.sha256.clone(),
				size_bytes: upload.size_bytes,
				target_version,
				mod_id
			};
			let ids = insert_builds(
				db,
				&plan.targets,
				project.id,
				staff.user.id,
				batch_id,
				&file
			)
			.await?;
			let first = ids.first().copied().unwrap_or(batch_id);
			presigned = Some(presign_upload(&state, first, &key, &upload).await?);
			results.extend(
				plan.targets
					.iter()
					.map(|ticket| TicketResult::of(ticket, TicketStatus::Sent, None))
			);
			batch = Some(batch_id);
		}
		_ => return Err(SupportError::invalid("Send either test_build_id or upload"))
	}
	results.extend(plan.skipped);
	let (sent, skipped, failed) = counts(&results);
	let id = Uuid::now_v7();
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"INSERT INTO issue_ticket_sends (id, issue_id, sent_by, kind, \
		 test_build_batch_id, text, results) VALUES ($1, $2, $3, $4, $5, $6, $7)",
		[
			id.into(),
			path.id.into(),
			staff.user.id.into(),
			body.kind.as_str().into(),
			batch.into(),
			text.clone().into(),
			record_results(&results).into()
		]
	))
	.await?;
	write_event(
		db,
		path.id,
		Some(staff.user.id),
		SEND_EVENT,
		json!({
			"send_id": id,
			"kind": body.kind,
			"test_build_batch_id": batch,
			"sent": sent,
			"skipped": skipped,
			"failed": failed
		})
	)
	.await?;
	tracing::info!(by = staff.user.id, issue_id = %path.id, kind = body.kind.as_str(), sent, "Sent to an issue's linked tickets");
	Ok(Json(SendOutcome {
		id,
		kind: body.kind,
		sent,
		skipped,
		failed,
		results,
		test_build_batch_id: batch,
		upload: presigned
	}))
}
