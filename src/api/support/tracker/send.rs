use std::{collections::HashMap, slice};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{DateTime, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportTicketStatus},
	support_incidents,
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
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
	access::Viewer,
	list::Sql,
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
		cards::Card,
		contacts,
		copy,
		escalation,
		push::{Audience, PushKind},
		read_log::{self, Reach},
		releases,
		staff::{
			access::{StaffGate, SupportStaff, owner_of},
			public_name,
			replies::{Reply, after_reply, send_reply},
			test_builds::{
				BuildUpload,
				TestBuildView,
				check_upload,
				list_views,
				presign_upload,
				project_on_ticket
			}
		},
		test_builds::{self, Delivery, link_expiry}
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
const UPLOAD_FAILED: &str = "upload_failed";
const RETRY_STALE_MINUTES: i64 = 10;
const REASONS: [&str; 10] = [
	INCIDENT,
	BLOCKED,
	CLOSED,
	GONE,
	OVER_LIMIT,
	WRONG_PROJECT,
	HAS_BUILD,
	NOT_SENT,
	ERROR,
	UPLOAD_FAILED
];
const SEND_ROW_SQL: &str = "SELECT kind, test_build_batch_id, text, results FROM \
                            issue_ticket_sends WHERE id = $1 AND issue_id = $2";
const SET_RESULT_SQL: &str = concat!(
	"UPDATE issue_ticket_sends SET results = (SELECT jsonb_agg(CASE WHEN x.e->>'ticket_id' ",
	"= $2 THEN $3::jsonb ELSE x.e END ORDER BY x.i) FROM jsonb_array_elements(results) ",
	"WITH ORDINALITY AS x(e, i)) WHERE id = $1 AND EXISTS (SELECT 1 FROM ",
	"jsonb_array_elements(results) y WHERE y->>'ticket_id' = $2 AND y->>'status' = $4) ",
	"RETURNING id"
);
const SETTLE_SQL: &str = concat!(
	"UPDATE issue_ticket_sends SET results = (SELECT jsonb_agg(CASE WHEN x.e->>'ticket_id' ",
	"= $2 AND x.e->>'status' IN ('pending', $4) THEN $3::jsonb ELSE x.e END ORDER BY x.i) ",
	"FROM jsonb_array_elements(results) WITH ORDINALITY AS x(e, i)) WHERE ",
	"test_build_batch_id = $1 AND EXISTS (SELECT 1 FROM jsonb_array_elements(results) y ",
	"WHERE y->>'ticket_id' = $2 AND y->>'status' IN ('pending', $4))"
);
const CLAIM_SQL: &str = concat!(
	"UPDATE issue_ticket_sends SET results = (SELECT jsonb_agg(CASE WHEN x.e->>'ticket_id' ",
	"= $2 THEN $3::jsonb ELSE x.e END ORDER BY x.i) FROM jsonb_array_elements(results) ",
	"WITH ORDINALITY AS x(e, i)) WHERE id = $1 AND EXISTS (SELECT 1 FROM ",
	"jsonb_array_elements(results) y WHERE y->>'ticket_id' = $2 AND (y->>'status' = ",
	"'failed' OR (y->>'status' = 'pending' AND (y->>'retry_at')::timestamptz < $4))) ",
	"RETURNING id"
);
const BLOCKED_SQL: &str = "SELECT 1 AS blocked FROM support_contacts c LEFT JOIN \"user\" \
                           u ON u.id = c.user_id WHERE c.id = $1 AND \
                           (COALESCE(c.blocked_until > now(), false) OR \
                           COALESCE(u.blacklisted, false))";
const BATCH_ISSUES_SQL: &str = concat!(
	"SELECT DISTINCT ON (s.test_build_batch_id) s.test_build_batch_id AS batch_id, ",
	"g.id, r.full_name AS repo, g.number FROM issue_ticket_sends s ",
	"JOIN github_issues g ON g.id = s.issue_id JOIN github_repos r ON r.id = g.repo_id ",
	"WHERE s.test_build_batch_id = ANY("
);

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
	Failed,
	Pending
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
struct TicketIdRow {
	id: Uuid
}

async fn linked_ticket_ids(db: &impl ConnectionTrait, issue_id: Uuid) -> Result<Vec<Uuid>, DbErr> {
	Ok(TicketIdRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		LINKED_TICKETS_SQL,
		[issue_id.into()]
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| row.id)
	.collect())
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
				TicketStatus::Failed => (sent, skipped, failed + 1),
				TicketStatus::Pending => (sent, skipped, failed)
			}
		})
}

fn pending(results: &[TicketResult]) -> usize {
	results
		.iter()
		.filter(|result| result.status == TicketStatus::Pending)
		.count()
}

pub(in crate::api) async fn delivery_skip(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Option<&'static str>, DbErr> {
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(Some(CLOSED));
	}
	if ticket.incident_id.is_some() {
		return Ok(Some(INCIDENT));
	}
	let blocked = db
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			BLOCKED_SQL,
			[ticket.contact_id.into()]
		))
		.await?
		.is_some();
	Ok(blocked.then_some(BLOCKED))
}

async fn settle(
	db: &impl ConnectionTrait,
	batch_id: Uuid,
	ticket_id: Uuid,
	status: TicketStatus,
	reason: Option<&'static str>
) -> Result<(), DbErr> {
	let entry = json!({ "ticket_id": ticket_id, "status": status, "reason": reason });
	let also = if status == TicketStatus::Sent { "failed" } else { "pending" };
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		SETTLE_SQL,
		[
			batch_id.into(),
			ticket_id.to_string().into(),
			entry.into(),
			also.into()
		]
	))
	.await?;
	Ok(())
}

pub(in crate::api) async fn batch_delivered(
	db: &impl ConnectionTrait,
	batch_id: Uuid,
	ticket_id: Uuid
) -> Result<(), DbErr> {
	settle(db, batch_id, ticket_id, TicketStatus::Sent, None).await
}

pub(in crate::api) async fn batch_skipped(
	db: &impl ConnectionTrait,
	batch_id: Uuid,
	ticket_id: Uuid,
	reason: &'static str
) -> Result<(), DbErr> {
	settle(db, batch_id, ticket_id, TicketStatus::Skipped, Some(reason)).await
}

pub(in crate::api) async fn batch_failed(
	db: &impl ConnectionTrait,
	batch_id: Uuid,
	ticket_id: Uuid,
	uploaded: bool
) -> Result<(), DbErr> {
	let reason = if uploaded { NOT_SENT } else { UPLOAD_FAILED };
	settle(db, batch_id, ticket_id, TicketStatus::Failed, Some(reason)).await
}

async fn reconcile(
	db: &impl ConnectionTrait,
	batch_id: Uuid,
	results: &mut [TicketResult]
) -> Result<(), DbErr> {
	for result in results
		.iter_mut()
		.filter(|result| result.status == TicketStatus::Failed)
	{
		let delivered = SupportTestBuilds::find()
			.filter(support_test_builds::Column::BatchId.eq(batch_id))
			.filter(support_test_builds::Column::TicketId.eq(result.ticket_id))
			.filter(support_test_builds::Column::SentAt.is_not_null())
			.count(db)
			.await? > 0;
		if delivered {
			batch_delivered(db, batch_id, result.ticket_id).await?;
			result.status = TicketStatus::Sent;
			result.reason = None;
		}
	}
	Ok(())
}

struct Plan {
	targets: Vec<support_tickets::Model>,
	skipped: Vec<TicketResult>,
	over_limit: usize,
	incidents: HashMap<Uuid, Uuid>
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
		over_limit: 0,
		incidents: HashMap::new()
	};
	for linked in linked_open(db, staff, issue_id).await? {
		let ticket = linked.ticket;
		let reason = if let Some(incident_id) = ticket.incident_id {
			plan.incidents.insert(ticket.id, incident_id);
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
pub(super) struct SourceQuery {
	cursor: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct SourceBuilds {
	items: Vec<TestBuildView>,
	next_cursor: Option<Uuid>
}

#[derive(Debug, FromQueryResult)]
struct SourceRow {
	id: Uuid
}

pub(super) fn sources_doc(op: TransformOperation) -> TransformOperation {
	op.id("listIssueSourceBuilds")
		.summary("Test builds that can go out again from an issue")
		.description(
			"Builds already sent on the issue's linked tickets, or on tickets of \
			 incidents filed against it, that aren't bad, released or expired. One \
			 row per file (the newest), newest first, 50 at a time; pass \
			 `next_cursor` back as `cursor` for more. Items have the shape of \
			 `listSupportTestBuilds` rows. Builds on `appeal` tickets are left out \
			 unless the caller has `VIEW_REPORTS`. Needs `SUPPORT_DEV` as a \
			 maintainer of the issue's project, like sending a test build."
		)
		.tag("issues")
}

pub(super) async fn sources(
	State(state): State<ApiState>,
	StaffGate(staff): SendGate,
	Path(path): Path<IssuePath>,
	Query(query): Query<SourceQuery>
) -> SupportResult<Json<SourceBuilds>> {
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	let row = visible_row(&state, &viewer, path.id).await?;
	let project = project_of(db, row.project_id).await?;
	may_send(&staff, &viewer, project.as_ref(), SendKind::TestBuild)?;
	let project_id = project.map(|project| project.id).ok_or(SupportError::NotFound)?;
	let tickets = linked_ticket_ids(db, path.id).await?;
	if tickets.is_empty() {
		return Ok(Json(SourceBuilds {
			items: Vec::new(),
			next_cursor: None
		}));
	}
	let mut ids: Vec<Uuid> = SourceRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		SOURCE_BUILDS_SQL,
		[
			tickets.into(),
			project_id.into(),
			staff.sees_appeals().into(),
			query.cursor.into(),
			(SOURCE_PAGE + 1).into()
		]
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| row.id)
	.collect();
	let more = ids.len() > SOURCE_PAGE as usize;
	ids.truncate(SOURCE_PAGE as usize);
	let next_cursor = more.then(|| ids.last().copied()).flatten();
	let mut builds = SupportTestBuilds::find()
		.filter(support_test_builds::Column::Id.is_in(ids))
		.all(db)
		.await?;
	builds.sort_by(|a, b| b.id.cmp(&a.id));
	let ticket_ids: Vec<Uuid> = builds.iter().map(|build| build.ticket_id).collect();
	let items = list_views(&state, &staff, builds).await?;
	read_log::panel_read(
		db,
		&staff,
		"GET /admin/issues/{id}/source-builds",
		Reach::Many,
		ticket_ids
	)
	.await;
	Ok(Json(SourceBuilds { items, next_cursor }))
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
	reason: Option<&'static str>,
	#[serde(skip_serializing_if = "Option::is_none")]
	incident_title: Option<String>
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
			 incident's messages; `incident_title` names it), `blocked`, `over_limit` \
			 (past \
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
	let incident_ids: Vec<Uuid> = plan.incidents.values().copied().collect();
	let titles: HashMap<Uuid, String> = if incident_ids.is_empty() {
		HashMap::new()
	} else {
		SupportIncidents::find()
			.filter(support_incidents::Column::Id.is_in(incident_ids))
			.all(db)
			.await?
			.into_iter()
			.map(|incident| (incident.id, incident.title))
			.collect()
	};
	let mut tickets: Vec<PreviewTicket> = plan
		.targets
		.iter()
		.map(|ticket| PreviewTicket {
			ticket_id: ticket.id,
			number: ticket.number,
			send: true,
			reason: None,
			incident_title: None
		})
		.collect();
	tickets.extend(plan.skipped.iter().map(|result| PreviewTicket {
		ticket_id: result.ticket_id,
		number: result.number,
		send: false,
		reason: result.reason,
		incident_title: plan
			.incidents
			.get(&result.ticket_id)
			.and_then(|id| titles.get(id))
			.cloned()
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
	pending: usize,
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
			 `reason`, or `closed` and `gone` when a ticket changed meanwhile), \
			 `failed` or `pending`. `kind: question` takes `text` (at most 500 characters), sent as \
			 a helper reply from the caller that doesn't claim tickets; it needs a \
			 maintainer of the issue's project or `MANAGE_SUPPORT`. `kind: test_build` \
			 needs `SUPPORT_DEV` as a maintainer of the issue's project and takes \
			 either `test_build_id`, a build already sent on one of the issue's \
			 tickets, or `upload` (`label`, `file_name`, `size_bytes`, `sha256`, \
			 optional `target_version` and `mod_id`). Every ticket gets its own build \
			 sharing the file and `test_build_batch_id`. With `upload` the answer \
			 carries a pre-signed `upload` like `createSupportTestBuild`, and the \
			 tickets get the build once the file lands: their results stay `pending` \
			 until then, and `getSendToLinkedTickets` shows where they stand. Test \
			 builds go out from the panel only, not over MCP. `409 no_tickets` when no ticket can get it."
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
	if let Some(reason) = delivery_skip(&txn, &ticket).await? {
		return Ok(Some(reason));
	}
	let name = contacts::display_name(&staff.user);
	let shown = public_name::shown_name(&txn, &staff.user).await?;
	let sent = send_reply(&txn, cipher, ticket, Reply {
		author_kind: SupportAuthorKind::Staff,
		author_user_id: Some(staff.user.id),
		card: Some(Card::staff(&shown)),
		content: text,
		macro_id: None,
		article_id: None,
		agent_run_id: None,
		keep_status: false,
		offers_fix: false,
		files_ask: None,
		split_lines: false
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
				results.push(send_build(&state, ticket, id).await);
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
					.map(|ticket| TicketResult::of(ticket, TicketStatus::Pending, None))
			);
			batch = Some(batch_id);
		}
		_ => return Err(SupportError::invalid("Send either test_build_id or upload"))
	}
	results.extend(plan.skipped);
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
	if let Some(batch_id) = batch {
		reconcile(db, batch_id, &mut results).await?;
	}
	let (sent, skipped, failed) = counts(&results);
	let pending = pending(&results);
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
			"failed": failed,
			"pending": pending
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
		pending,
		results,
		test_build_batch_id: batch,
		upload: presigned
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SendTicketPath {
	id: Uuid,
	send_id: Uuid,
	ticket_id: Uuid
}

#[derive(Debug, FromQueryResult)]
struct SendRow {
	kind: String,
	test_build_batch_id: Option<Uuid>,
	text: Option<String>,
	results: Value
}

fn retry_cutoff() -> DateTime<Utc> { Utc::now() - TimeDelta::minutes(RETRY_STALE_MINUTES) }

fn stale_claim(entry: &Value, cutoff: DateTime<Utc>) -> bool {
	entry
		.get("retry_at")
		.and_then(Value::as_str)
		.and_then(|at| DateTime::parse_from_rfc3339(at).ok())
		.is_some_and(|at| at < cutoff)
}

fn stored_entries(results: &Value) -> Vec<(Uuid, TicketStatus, Option<&'static str>)> {
	let cutoff = retry_cutoff();
	results
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|entry| {
			let ticket_id = entry
				.get("ticket_id")
				.and_then(Value::as_str)
				.and_then(|id| Uuid::parse_str(id).ok())?;
			let status = status_of(entry.get("status").and_then(Value::as_str)?);
			if status == TicketStatus::Pending && stale_claim(entry, cutoff) {
				return Some((ticket_id, TicketStatus::Failed, Some(NOT_SENT)));
			}
			let reason = entry
				.get("reason")
				.and_then(Value::as_str)
				.and_then(|reason| REASONS.into_iter().find(|known| *known == reason));
			Some((ticket_id, status, reason))
		})
		.collect()
}

fn stored_status(results: &Value, ticket_id: Uuid) -> Option<(TicketStatus, Option<&'static str>)> {
	stored_entries(results)
		.into_iter()
		.find(|(id, ..)| *id == ticket_id)
		.map(|(_, status, reason)| (status, reason))
}

fn status_of(status: &str) -> TicketStatus {
	match status {
		"sent" => TicketStatus::Sent,
		"skipped" => TicketStatus::Skipped,
		"pending" => TicketStatus::Pending,
		_ => TicketStatus::Failed
	}
}

fn kind_of(kind: &str) -> SendKind {
	match kind {
		"question" => SendKind::Question,
		_ => SendKind::TestBuild
	}
}

async fn set_result(
	db: &impl ConnectionTrait,
	send_id: Uuid,
	result: &TicketResult,
	from: &str
) -> Result<bool, DbErr> {
	let entry = json!({
		"ticket_id": result.ticket_id,
		"status": result.status,
		"reason": result.reason
	});
	Ok(db
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			SET_RESULT_SQL,
			[
				send_id.into(),
				result.ticket_id.to_string().into(),
				entry.into(),
				from.into()
			]
		))
		.await?
		.is_some())
}

async fn claim(db: &impl ConnectionTrait, send_id: Uuid, ticket_id: Uuid) -> Result<bool, DbErr> {
	let entry = json!({
		"ticket_id": ticket_id,
		"status": TicketStatus::Pending,
		"reason": null,
		"retry_at": Utc::now().to_rfc3339()
	});
	Ok(db
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			CLAIM_SQL,
			[
				send_id.into(),
				ticket_id.to_string().into(),
				entry.into(),
				retry_cutoff().fixed_offset().into()
			]
		))
		.await?
		.is_some())
}

async fn send_build(
	state: &ApiState,
	ticket: &support_tickets::Model,
	build_id: Uuid
) -> TicketResult {
	match test_builds::send(state, build_id).await {
		Ok(Delivery::Sent) => TicketResult::of(ticket, TicketStatus::Sent, None),
		Ok(Delivery::Skipped(reason)) =>
			TicketResult::of(ticket, TicketStatus::Skipped, Some(reason)),
		Ok(Delivery::NotSent) => {
			let sent = SupportTestBuilds::find_by_id(build_id)
				.filter(support_test_builds::Column::SentAt.is_not_null())
				.count(&state.database)
				.await
				.is_ok_and(|count| count > 0);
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
	}
}

async fn rebuild(
	db: &impl ConnectionTrait,
	batch_id: Uuid,
	ticket: &support_tickets::Model,
	uploader: i32
) -> Result<Option<Uuid>, DbErr> {
	let Some(source) = SupportTestBuilds::find()
		.filter(support_test_builds::Column::BatchId.eq(batch_id))
		.filter(support_test_builds::Column::SentAt.is_not_null())
		.filter(support_test_builds::Column::Bad.eq(false))
		.filter(support_test_builds::Column::ReleasedAt.is_null())
		.filter(support_test_builds::Column::ExpiresAt.gt(Utc::now().fixed_offset()))
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let file = FileFacts {
		label: source.label.clone(),
		s3_key: source.s3_key.clone(),
		file_name: source.file_name.clone(),
		sha256: source.sha256.clone(),
		size_bytes: source.size_bytes,
		target_version: source.target_version.clone(),
		mod_id: source.mod_id.clone()
	};
	let uploader = source.uploaded_by.unwrap_or(uploader);
	Ok(insert_builds(
		db,
		slice::from_ref(ticket),
		source.project_id,
		uploader,
		batch_id,
		&file
	)
	.await?
	.pop())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SendPath {
	id: Uuid,
	send_id: Uuid
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSendToLinkedTickets")
		.summary("Where a send to linked tickets stands")
		.description(
			"The stored result of one `sendToLinkedTickets` send, shaped like its \
			 answer without `upload`. With `upload`, the tickets stay `pending` until \
			 the file lands and each ticket gets the build, then turn `sent`. A ticket \
			 that closed, joined an incident or got blocked meanwhile turns `skipped` \
			 with that `reason`. One that never got the build turns `failed`: \
			 `upload_failed` when the file never landed within the hour, `not_sent` \
			 when it landed but the ticket couldn't get it. `retrySendToLinkedTicket` \
			 tries a `failed` ticket again. Lists only tickets the caller can open. \
			 Same permissions as the send."
		)
		.tag("issues")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	StaffGate(staff): SendGate,
	Path(path): Path<SendPath>
) -> SupportResult<Json<SendOutcome>> {
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	let row = visible_row(&state, &viewer, path.id).await?;
	let project = project_of(db, row.project_id).await?;
	let send = SendRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		SEND_ROW_SQL,
		[path.send_id.into(), path.id.into()]
	))
	.one(db)
	.await?
	.ok_or(SupportError::NotFound)?;
	let kind = kind_of(&send.kind);
	may_send(&staff, &viewer, project.as_ref(), kind)?;
	let entries = stored_entries(&send.results);
	let tickets = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(entries.iter().map(|(id, ..)| *id)))
		.all(db)
		.await?;
	let mut results = Vec::with_capacity(entries.len());
	for (ticket_id, status, reason) in entries {
		let Some(ticket) = tickets.iter().find(|ticket| ticket.id == ticket_id) else {
			continue;
		};
		if staff.ticket_access(db, ticket).await?.is_none() {
			continue;
		}
		results.push(TicketResult::of(ticket, status, reason));
	}
	let (sent, skipped, failed) = counts(&results);
	Ok(Json(SendOutcome {
		id: path.send_id,
		kind,
		sent,
		skipped,
		failed,
		pending: pending(&results),
		results,
		test_build_batch_id: send.test_build_batch_id,
		upload: None
	}))
}

pub(super) fn retry_doc(op: TransformOperation) -> TransformOperation {
	op.id("retrySendToLinkedTicket")
		.summary("Try a failed send again on one ticket")
		.description(
			"Sends a `sendToLinkedTickets` send again to one ticket whose result was \
			 `failed`, and answers with that ticket's new result, which is also stored \
			 on the send. A ticket whose result isn't `failed` is left alone and its \
			 stored result comes back, so retrying twice sends once. Same permissions \
			 as the send; test builds only from the panel. 404 when the send or the \
			 ticket isn't part of it."
		)
		.tag("issues")
}

pub(super) async fn retry(
	State(state): State<ApiState>,
	StaffGate(staff): SendGate,
	Path(path): Path<SendTicketPath>
) -> SupportResult<Json<TicketResult>> {
	state.support_runtime.cipher()?;
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	let row = visible_row(&state, &viewer, path.id).await?;
	let project = project_of(db, row.project_id).await?;
	let send = SendRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		SEND_ROW_SQL,
		[path.send_id.into(), path.id.into()]
	))
	.one(db)
	.await?
	.ok_or(SupportError::NotFound)?;
	let kind = kind_of(&send.kind);
	may_send(&staff, &viewer, project.as_ref(), kind)?;
	if kind == SendKind::TestBuild && over_mcp() {
		return Err(SupportError::Forbidden(
			"Test builds go out from the panel, not over MCP"
		));
	}
	let ticket = SupportTickets::find_by_id(path.ticket_id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if staff.ticket_access(db, &ticket).await?.is_none() {
		return Err(SupportError::NotFound);
	}
	let (status, reason) =
		stored_status(&send.results, ticket.id).ok_or(SupportError::NotFound)?;
	let stored = TicketResult::of(&ticket, status, reason);
	if stored.status != TicketStatus::Failed {
		return Ok(Json(stored));
	}
	if !claim(db, path.send_id, ticket.id).await? {
		let send = SendRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			SEND_ROW_SQL,
			[path.send_id.into(), path.id.into()]
		))
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
		let (status, reason) =
			stored_status(&send.results, ticket.id).ok_or(SupportError::NotFound)?;
		return Ok(Json(TicketResult::of(&ticket, status, reason)));
	}
	let result = match (kind, send.text.as_deref(), send.test_build_batch_id) {
		(SendKind::Question, Some(text), _) => match ask(&state, &staff, ticket.id, text).await {
			Ok(None) => TicketResult::of(&ticket, TicketStatus::Sent, None),
			Ok(Some(reason)) => TicketResult::of(&ticket, TicketStatus::Skipped, Some(reason)),
			Err(error) => {
				tracing::warn!(%error, ticket_id = %ticket.id, "couldn't send a question to a linked ticket");
				TicketResult::of(&ticket, TicketStatus::Failed, Some(ERROR))
			}
		},
		(SendKind::TestBuild, _, Some(batch_id)) => {
			let build = SupportTestBuilds::find()
				.filter(support_test_builds::Column::BatchId.eq(batch_id))
				.filter(support_test_builds::Column::TicketId.eq(ticket.id))
				.one(db)
				.await?;
			let build_id = match build {
				Some(build) => Some(build.id),
				None => rebuild(db, batch_id, &ticket, staff.user.id).await?
			};
			match build_id {
				Some(id) => send_build(&state, &ticket, id).await,
				None => TicketResult::of(&ticket, TicketStatus::Failed, Some(UPLOAD_FAILED))
			}
		}
		_ => TicketResult::of(&ticket, TicketStatus::Failed, Some(NOT_SENT))
	};
	set_result(db, path.send_id, &result, "pending").await?;
	let (sent, skipped, failed) = counts(slice::from_ref(&result));
	write_event(
		db,
		path.id,
		Some(staff.user.id),
		SEND_EVENT,
		json!({
			"send_id": path.send_id,
			"kind": kind,
			"test_build_batch_id": send.test_build_batch_id,
			"retry_ticket_id": ticket.id,
			"sent": sent,
			"skipped": skipped,
			"failed": failed
		})
	)
	.await?;
	tracing::info!(by = staff.user.id, issue_id = %path.id, send_id = %path.send_id, ticket_id = %ticket.id, "Retried a send to a linked ticket");
	Ok(Json(result))
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct BatchIssue {
	id: Uuid,
	repo: String,
	number: i32
}

#[derive(Debug, FromQueryResult)]
struct BatchIssueRow {
	batch_id: Uuid,
	id: Uuid,
	repo: String,
	number: i32
}

pub(in crate::api) async fn batch_issues(
	state: &ApiState,
	staff: &SupportStaff,
	batch_ids: Vec<Uuid>
) -> SupportResult<HashMap<Uuid, BatchIssue>> {
	if batch_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let db = &state.database;
	let viewer = Viewer::of(db, staff).await?;
	let mut sql = Sql::default();
	let batches = sql.bind(batch_ids);
	let visible = sql.visible(&viewer);
	let text = format!(
		"{BATCH_ISSUES_SQL}{batches}) AND {visible} ORDER BY s.test_build_batch_id, \
		 s.created_at"
	);
	Ok(BatchIssueRow::find_by_statement(sql.statement(&text))
		.all(db)
		.await?
		.into_iter()
		.map(|row| {
			(row.batch_id, BatchIssue {
				id: row.id,
				repo: row.repo,
				number: row.number
			})
		})
		.collect())
}
