use std::collections::{HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportIssueState, SupportTicketStatus},
	support_contacts,
	support_crash_fingerprints,
	support_issues,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	Statement,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		issue_sync::issue_gone,
		staff::{
			access::{NoteGate, ReadGate, StaffGate, SupportStaff, maintained_projects},
			views::user_names
		},
		tracker::fingerprints
	}
};

const PAGE: i64 = 50;
const RETURN_AFTER: i64 = 5;
const NEWEST_TICKETS: u64 = 3;
const CRASHES_SQL: &str = concat!(
	"SELECT f.fingerprint, f.project_id, f.exception, f.frames, f.first_seen_at, ",
	"f.last_seen_at, f.versions, f.issue_id, f.ignored_at, f.ignored_by, ",
	"count(t.id) FILTER (WHERE t.created_at >= $1) AS tickets_7d, ",
	"count(t.id) FILTER (WHERE t.created_at >= $2) AS tickets_30d, ",
	"count(DISTINCT t.contact_id) FILTER (WHERE t.created_at >= $2) AS players, ",
	"count(t.id) FILTER (WHERE t.created_at > f.ignored_at AND t.created_at >= $1) ",
	"AS since_ignored, ",
	"(array_agg(t.id ORDER BY t.created_at DESC) FILTER (WHERE t.id IS NOT NULL))[1] ",
	"AS newest_ticket_id ",
	"FROM support_crash_fingerprints f ",
	"LEFT JOIN support_tickets t ON t.log_summary ->> 'fingerprint' = f.fingerprint ",
	"WHERE ($3 OR f.project_id = ANY($4::uuid[])) ",
	"AND ($9::text IS NULL OR f.fingerprint = $9) ",
	"AND ($5::text IS NULL OR $5 = 'ignored' OR ($5 = 'none' AND f.issue_id IS NULL) ",
	"OR ($5 = 'linked' AND f.issue_id IS NOT NULL)) ",
	"GROUP BY f.fingerprint ",
	"HAVING $9::text IS NOT NULL OR CASE WHEN $5 = 'ignored' ",
	"THEN f.ignored_at IS NOT NULL AND count(t.id) FILTER ",
	"(WHERE t.created_at > f.ignored_at AND t.created_at >= $1) < $6 ",
	"ELSE f.ignored_at IS NULL OR count(t.id) FILTER ",
	"(WHERE t.created_at > f.ignored_at AND t.created_at >= $1) >= $6 END ",
	"ORDER BY tickets_7d DESC, f.last_seen_at DESC, f.fingerprint ",
	"LIMIT $7 OFFSET $8"
);
const COUNTS_SQL: &str = concat!(
	"WITH scoped AS (SELECT f.issue_id, f.ignored_at IS NOT NULL AND count(t.id) ",
	"FILTER (WHERE t.created_at > f.ignored_at AND t.created_at >= $1) < $4 AS hidden ",
	"FROM support_crash_fingerprints f ",
	"LEFT JOIN support_tickets t ON t.log_summary ->> 'fingerprint' = f.fingerprint ",
	"WHERE ($2 OR f.project_id = ANY($3::uuid[])) ",
	"GROUP BY f.fingerprint) ",
	"SELECT count(*) FILTER (WHERE NOT hidden) AS total, ",
	"count(*) FILTER (WHERE NOT hidden AND issue_id IS NULL) AS no_issue, ",
	"count(*) FILTER (WHERE NOT hidden AND issue_id IS NOT NULL) AS linked, ",
	"count(*) FILTER (WHERE hidden) AS ignored ",
	"FROM scoped"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum IssueFilter {
	None,
	Linked,
	Ignored
}

impl IssueFilter {
	fn as_str(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Linked => "linked",
			Self::Ignored => "ignored"
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CrashQuery {
	project: Option<Uuid>,
	issue: Option<IssueFilter>,
	cursor: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CrashPath {
	fingerprint: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LinkBody {
	issue_id: Uuid
}

#[derive(Debug, FromQueryResult)]
struct CrashRow {
	fingerprint: String,
	project_id: Option<Uuid>,
	exception: String,
	frames: Vec<String>,
	first_seen_at: DateTime<FixedOffset>,
	last_seen_at: DateTime<FixedOffset>,
	versions: Value,
	issue_id: Option<Uuid>,
	ignored_at: Option<DateTime<FixedOffset>>,
	ignored_by: Option<i32>,
	tickets_7d: i64,
	tickets_30d: i64,
	players: i64,
	since_ignored: i64,
	newest_ticket_id: Option<Uuid>
}

#[derive(Debug, FromQueryResult)]
struct CountsRow {
	total: i64,
	no_issue: i64,
	linked: i64,
	ignored: i64
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct IgnoredBy {
	id: i32,
	username: Option<String>
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct CrashCounts {
	all: i64,
	no_issue: i64,
	linked: i64,
	ignored: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CrashTicket {
	id: Uuid,
	number: i64,
	subject: String,
	status: SupportTicketStatus,
	contact_id: Uuid,
	contact_name: Option<String>,
	contact_uuid: Option<Uuid>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CrashDetail {
	item: CrashItem,
	newest_tickets: Vec<CrashTicket>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct CrashIssue {
	id: Uuid,
	repo: String,
	number: Option<i32>,
	title: String,
	state: SupportIssueState,
	url: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CrashItem {
	fingerprint: String,
	project_id: Option<Uuid>,
	exception: String,
	top_frame: Option<String>,
	frames: Vec<String>,
	tickets_7d: i64,
	tickets_30d: i64,
	players: i64,
	versions: Value,
	first_seen_at: DateTime<FixedOffset>,
	last_seen_at: DateTime<FixedOffset>,
	issue: Option<CrashIssue>,
	ignored_at: Option<DateTime<FixedOffset>>,
	ignored_by: Option<IgnoredBy>,
	tickets_since_ignored: i64,
	came_back: bool,
	newest_ticket_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct CrashPage {
	items: Vec<CrashItem>,
	next_cursor: Option<String>,
	counts: CrashCounts
}

impl CrashPage {
	pub(in crate::api) fn issue_ids(&self) -> Vec<Uuid> {
		self.items
			.iter()
			.filter_map(|item| item.issue.as_ref().map(|issue| issue.id))
			.collect()
	}

	pub(in crate::api) fn hide_issues(&mut self, hidden: &HashSet<Uuid>) {
		for item in &mut self.items {
			if item.issue.as_ref().is_some_and(|issue| hidden.contains(&issue.id)) {
				item.issue = None;
			}
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Linked {
	fingerprint: String,
	issue_id: Uuid
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportCrashes")
		.summary("Crash fingerprints ranked by tickets")
		.description(
			"Each fingerprint with its exception, normalised frames (`top_frame` is the \
			 first), tickets over the last 7 and 30 days, players over 30 days, the \
			 project and Minecraft versions seen with counts, the linked issue, and the \
			 newest ticket for **File issue**. Sorted by tickets in 7 days. \
			 `issue=none` lists fingerprints with no issue, `issue=linked` the rest. An \
			 ignored fingerprint is left out until it gets 5 new tickets in 7 days; \
			 then it is back with `came_back`. `issue=ignored` lists the ones still \
			 hidden, with `ignored_by` and `tickets_since_ignored` (new tickets in the \
			 last 7 days). `counts` holds the totals of the All, No issue yet, Linked \
			 and Ignored tabs for the caller's scope and `project`. `cursor` is the \
			 `next_cursor` of the previous page. `VIEW_SUPPORT` sees every project, a \
			 `SUPPORT_DEV` maintainer only their projects."
		)
		.tag("support")
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportCrash")
		.summary("One crash fingerprint with its newest tickets")
		.description(
			"The fingerprint's list item, ignored or not, plus its 3 newest tickets the \
			 caller can open. `404` when the fingerprint is unknown or outside the \
			 caller's projects. Same access as the list."
		)
		.tag("support")
}

pub(super) fn link_doc(op: TransformOperation) -> TransformOperation {
	op.id("linkSupportCrash")
		.summary("Link to issue: tie a fingerprint to an existing issue")
		.description(
			"Sets the fingerprint's issue, replacing any earlier one, so one diagnosis \
			 per issue catches the next ticket with it. A \"not this bug\" removal of \
			 the fingerprint from that issue is undone. `409 issue_gone` when the issue \
			 was deleted on GitHub or moved out. `MANAGE_SUPPORT`, or a `SUPPORT_DEV` \
			 maintainer of the fingerprint's project."
		)
		.tag("support")
}

pub(super) fn ignore_doc(op: TransformOperation) -> TransformOperation {
	op.id("ignoreSupportCrash")
		.summary("Ignore a fingerprint that isn't ours")
		.description(
			"Hides the fingerprint from the list until it gets 5 new tickets in 7 days. \
			 `MANAGE_SUPPORT`, or a `SUPPORT_DEV` maintainer of the fingerprint's \
			 project."
		)
		.tag("support")
}

pub(super) fn unignore_doc(op: TransformOperation) -> TransformOperation {
	op.id("unignoreSupportCrash")
		.summary("Show an ignored fingerprint again")
		.description(
			"`MANAGE_SUPPORT`, or a `SUPPORT_DEV` maintainer of the fingerprint's \
			 project."
		)
		.tag("support")
}

fn offset_of(cursor: Option<&str>) -> SupportResult<i64> {
	match cursor {
		Some(cursor) => cursor
			.parse::<i64>()
			.ok()
			.filter(|offset| *offset >= 0)
			.ok_or_else(|| SupportError::invalid("cursor is not valid")),
		None => Ok(0)
	}
}

async fn issues_by_id(
	db: &impl ConnectionTrait,
	ids: Vec<Uuid>
) -> SupportResult<HashMap<Uuid, CrashIssue>> {
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(SupportIssues::find()
		.filter(support_issues::Column::Id.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.map(|issue| {
			(issue.id, CrashIssue {
				id: issue.id,
				repo: issue.repo,
				number: issue.number,
				title: issue.title,
				state: issue.state,
				url: issue.url
			})
		})
		.collect())
}

struct Scope {
	all: bool,
	projects: Vec<Uuid>
}

impl Scope {
	async fn of(
		db: &impl ConnectionTrait,
		staff: &SupportStaff,
		project: Option<Uuid>
	) -> SupportResult<Option<Self>> {
		let (all, projects) = if staff.full_view() {
			(project.is_none(), project.into_iter().collect())
		} else {
			let mut mine = maintained_projects(db, staff.user.id).await?;
			if let Some(project) = project {
				mine.retain(|id| *id == project);
			}
			(false, mine)
		};
		Ok((all || !projects.is_empty()).then_some(Self { all, projects }))
	}
}

async fn crash_rows(
	db: &impl ConnectionTrait,
	scope: &Scope,
	issue: Option<IssueFilter>,
	fingerprint: Option<&str>,
	limit: i64,
	offset: i64
) -> SupportResult<Vec<CrashRow>> {
	let now = Utc::now();
	Ok(CrashRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		CRASHES_SQL,
		[
			(now - TimeDelta::days(7)).fixed_offset().into(),
			(now - TimeDelta::days(30)).fixed_offset().into(),
			scope.all.into(),
			scope.projects.clone().into(),
			issue.map(|issue| issue.as_str().to_owned()).into(),
			RETURN_AFTER.into(),
			limit.into(),
			offset.into(),
			fingerprint.map(str::to_owned).into()
		]
	))
	.all(db)
	.await?)
}

async fn crash_counts(db: &impl ConnectionTrait, scope: &Scope) -> SupportResult<CrashCounts> {
	let since = (Utc::now() - TimeDelta::days(7)).fixed_offset();
	let row = CountsRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		COUNTS_SQL,
		[
			since.into(),
			scope.all.into(),
			scope.projects.clone().into(),
			RETURN_AFTER.into()
		]
	))
	.one(db)
	.await?;
	Ok(row.map_or(CrashCounts::default(), |row| CrashCounts {
		all: row.total,
		no_issue: row.no_issue,
		linked: row.linked,
		ignored: row.ignored
	}))
}

async fn crash_items(
	db: &impl ConnectionTrait,
	rows: Vec<CrashRow>
) -> SupportResult<Vec<CrashItem>> {
	let issue_ids = rows.iter().filter_map(|row| row.issue_id).collect();
	let issues = issues_by_id(db, issue_ids).await?;
	let names = user_names(db, rows.iter().filter_map(|row| row.ignored_by)).await?;
	Ok(rows
		.into_iter()
		.map(|row| CrashItem {
			top_frame: row.frames.first().cloned(),
			issue: row.issue_id.and_then(|id| issues.get(&id).cloned()),
			ignored_by: row.ignored_by.map(|id| IgnoredBy {
				id,
				username: names.get(&id).cloned()
			}),
			came_back: row.ignored_at.is_some() && row.since_ignored >= RETURN_AFTER,
			fingerprint: row.fingerprint,
			project_id: row.project_id,
			exception: row.exception,
			frames: row.frames,
			tickets_7d: row.tickets_7d,
			tickets_30d: row.tickets_30d,
			players: row.players,
			versions: row.versions,
			first_seen_at: row.first_seen_at,
			last_seen_at: row.last_seen_at,
			ignored_at: row.ignored_at,
			tickets_since_ignored: row.since_ignored,
			newest_ticket_id: row.newest_ticket_id
		})
		.collect())
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Query(query): Query<CrashQuery>
) -> SupportResult<Json<CrashPage>> {
	let db = &state.database;
	let offset = offset_of(query.cursor.as_deref())?;
	let Some(scope) = Scope::of(db, &staff, query.project).await? else {
		return Ok(Json(CrashPage {
			items: Vec::new(),
			next_cursor: None,
			counts: CrashCounts::default()
		}));
	};
	let rows = crash_rows(db, &scope, query.issue, None, PAGE, offset).await?;
	let next_cursor = (rows.len() as i64 == PAGE).then(|| (offset + PAGE).to_string());
	let items = crash_items(db, rows).await?;
	let counts = crash_counts(db, &scope).await?;
	Ok(Json(CrashPage {
		items,
		next_cursor,
		counts
	}))
}

pub(in crate::api) async fn crash_picks(
	db: &impl ConnectionTrait,
	project: Option<Uuid>,
	cursor: Option<&str>
) -> SupportResult<CrashPage> {
	let offset = offset_of(cursor)?;
	let scope = Scope {
		all: project.is_none(),
		projects: project.into_iter().collect()
	};
	let rows = crash_rows(db, &scope, None, None, PAGE, offset).await?;
	let next_cursor = (rows.len() as i64 == PAGE).then(|| (offset + PAGE).to_string());
	let mut items = crash_items(db, rows).await?;
	for item in &mut items {
		item.newest_ticket_id = None;
	}
	let counts = crash_counts(db, &scope).await?;
	Ok(CrashPage {
		items,
		next_cursor,
		counts
	})
}

async fn newest_tickets(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	fingerprint: &str
) -> SupportResult<Vec<CrashTicket>> {
	let Some(scope) = staff.list_scope(db).await? else {
		return Ok(Vec::new());
	};
	let tickets = SupportTickets::find()
		.filter(scope)
		.filter(Expr::cust_with_values(
			"support_tickets.log_summary ->> 'fingerprint' = $1",
			[fingerprint.to_owned()]
		))
		.order_by_desc(support_tickets::Column::CreatedAt)
		.limit(NEWEST_TICKETS)
		.all(db)
		.await?;
	let contacts: HashMap<Uuid, support_contacts::Model> = SupportContacts::find()
		.filter(
			support_contacts::Column::Id
				.is_in(tickets.iter().map(|ticket| ticket.contact_id).collect::<Vec<_>>())
		)
		.all(db)
		.await?
		.into_iter()
		.map(|contact| (contact.id, contact))
		.collect();
	let linked: Vec<i32> = if staff.full_view() {
		contacts
			.values()
			.filter_map(|contact| contact.user_id)
			.collect()
	} else {
		Vec::new()
	};
	let uuids: HashMap<i32, Uuid> = if linked.is_empty() {
		HashMap::new()
	} else {
		User::find()
			.select_only()
			.columns([user::Column::Id, user::Column::MinecraftUuid])
			.filter(user::Column::Id.is_in(linked))
			.into_tuple::<(i32, Uuid)>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	Ok(tickets
		.into_iter()
		.map(|ticket| {
			let contact = contacts.get(&ticket.contact_id);
			CrashTicket {
				id: ticket.id,
				number: ticket.number,
				subject: ticket.subject,
				status: ticket.status,
				contact_id: ticket.contact_id,
				contact_name: contact.map(|contact| contact.display_name.clone()),
				contact_uuid: contact
					.and_then(|contact| contact.user_id)
					.and_then(|id| uuids.get(&id))
					.copied(),
				created_at: ticket.created_at
			}
		})
		.collect())
}

pub(super) async fn get(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Path(path): Path<CrashPath>
) -> SupportResult<Json<CrashDetail>> {
	let db = &state.database;
	let scope = Scope::of(db, &staff, None)
		.await?
		.ok_or(SupportError::NotFound)?;
	let rows = crash_rows(db, &scope, None, Some(&path.fingerprint), 1, 0).await?;
	let item = crash_items(db, rows)
		.await?
		.pop()
		.ok_or(SupportError::NotFound)?;
	let newest_tickets = newest_tickets(db, &staff, &item.fingerprint).await?;
	Ok(Json(CrashDetail {
		item,
		newest_tickets
	}))
}

async fn writable(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	fingerprint: &str
) -> SupportResult<support_crash_fingerprints::Model> {
	let row = SupportCrashFingerprints::find_by_id(fingerprint.to_owned())
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if staff.holds(perm::MANAGE_SUPPORT) {
		return Ok(row);
	}
	let maintainer = match row.project_id {
		Some(project_id) if staff.holds(perm::SUPPORT_DEV) =>
			maintained_projects(db, staff.user.id)
				.await?
				.contains(&project_id),
		_ => false
	};
	if maintainer {
		Ok(row)
	} else {
		Err(SupportError::Forbidden(
			"Only support staff or the project's maintainers can change this crash"
		))
	}
}

pub(super) async fn link(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<CrashPath>,
	Json(body): Json<LinkBody>
) -> SupportResult<Json<Linked>> {
	let db = &state.database;
	let row = writable(db, &staff, &path.fingerprint).await?;
	let issue = SupportIssues::find_by_id(body.issue_id)
		.one(db)
		.await?
		.ok_or_else(|| SupportError::invalid("Unknown issue"))?;
	if issue.gone_at.is_some() {
		return Err(issue_gone());
	}
	let fingerprint = row.fingerprint.clone();
	let mut active: support_crash_fingerprints::ActiveModel = row.into();
	active.issue_id = Set(Some(issue.id));
	active.update(db).await?;
	fingerprints::restore_linked(&state, issue.id, &fingerprint, staff.user.id).await?;
	Ok(Json(Linked {
		fingerprint,
		issue_id: issue.id
	}))
}

pub(super) async fn ignore(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<CrashPath>
) -> SupportResult<StatusCode> {
	let db = &state.database;
	let row = writable(db, &staff, &path.fingerprint).await?;
	let mut active: support_crash_fingerprints::ActiveModel = row.into();
	active.ignored_at = Set(Some(Utc::now().fixed_offset()));
	active.ignored_by = Set(Some(staff.user.id));
	active.update(db).await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn unignore(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<CrashPath>
) -> SupportResult<StatusCode> {
	let db = &state.database;
	let row = writable(db, &staff, &path.fingerprint).await?;
	let mut active: support_crash_fingerprints::ActiveModel = row.into();
	active.ignored_at = Set(None);
	active.ignored_by = Set(None);
	active.update(db).await?;
	Ok(StatusCode::NO_CONTENT)
}
