use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportIncidentStatus,
		SupportIssueState,
		SupportTicketStatus
	},
	support_incidents,
	support_issues,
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
	prelude::DateTimeWithTimeZone
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, to_value};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		support::{
			SupportError,
			SupportResult,
			copy,
			incidents::{self, DiscordNote, normalize_issue_url},
			releases::{self, SOURCE_SELF, lock_ticket},
			rules::{self, RuleMatch},
			staff::{
				access::{APPEAL, ManageGate, Need, StaffGate, SupportStaff},
				macros::IdPath,
				views::{staff_unread, user_names}
			},
			tickets::Release,
			tracker::guess_incident_issue
		}
	}
};

pub(super) type IncidentReadGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;

const MAX_TITLE: usize = 200;
const MAX_MESSAGE: usize = 2000;
const MAX_URL: usize = 500;
const MAX_TICKETS: usize = 200;
const HOURS: usize = 24;

const HOURLY_SQL: &str = "SELECT floor(extract(epoch FROM (now() - created_at)) / \
                          3600)::bigint AS bucket, count(*) AS n FROM support_events \
                          WHERE kind = 'incident' AND data->>'action' = 'join' AND \
                          data->>'incident_id' = $1 AND created_at >= now() - interval \
                          '24 hours' GROUP BY bucket";

#[derive(Debug, FromQueryResult)]
struct HourCount {
	bucket: i64,
	n: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IncidentView {
	id: Uuid,
	title: String,
	project_id: Option<Uuid>,
	status: SupportIncidentStatus,
	show_banner: bool,
	outage: bool,
	status_url: Option<String>,
	public_message: String,
	fix_message: Option<String>,
	#[serde(rename = "match")]
	rule: Value,
	github_issue_url: Option<String>,
	fixed_in_version: Option<String>,
	fixed_mod_id: Option<String>,
	created_by: Option<i32>,
	created_by_name: Option<String>,
	created_at: DateTimeWithTimeZone,
	fixed_at: Option<DateTimeWithTimeZone>,
	overflow_until: Option<DateTimeWithTimeZone>,
	github_issue_state: Option<SupportIssueState>,
	github_issue_closed_at: Option<DateTimeWithTimeZone>,
	ticket_count: u64,
	unresolved_count: u64,
	unread_count: usize,
	hourly: Vec<i64>
}

async fn hourly(db: &impl ConnectionTrait, incident_id: Uuid) -> Result<Vec<i64>, DbErr> {
	let mut hourly = vec![0; HOURS];
	for row in HourCount::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		HOURLY_SQL,
		[incident_id.to_string().into()]
	))
	.all(db)
	.await?
	{
		if let Some(slot) = usize::try_from(row.bucket)
			.ok()
			.filter(|bucket| *bucket < HOURS)
			.and_then(|bucket| hourly.get_mut(HOURS - 1 - bucket))
		{
			*slot += row.n;
		}
	}
	Ok(hourly)
}

async fn view(
	db: &impl ConnectionTrait,
	viewer: i32,
	incident: support_incidents::Model
) -> Result<IncidentView, DbErr> {
	let ticket_ids: Vec<Uuid> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(support_tickets::Column::IncidentId.eq(incident.id))
		.into_tuple()
		.all(db)
		.await?;
	let ticket_count = ticket_ids.len() as u64;
	let unresolved_count = unresolved(db, incident.id).await?;
	let unread_count = staff_unread(db, viewer, &ticket_ids).await?.len();
	let created_by_name = match incident.created_by {
		Some(id) => user_names(db, [id]).await?.remove(&id),
		None => None
	};
	let issue = match incident.github_issue_url.as_deref() {
		Some(url) =>
			SupportIssues::find()
				.filter(support_issues::Column::Url.eq(url))
				.one(db)
				.await?,
		None => None
	};
	let hourly = hourly(db, incident.id).await?;
	Ok(IncidentView {
		created_by_name,
		overflow_until: incident.overflow_until,
		github_issue_state: issue.as_ref().map(|issue| issue.state),
		github_issue_closed_at: issue.and_then(|issue| issue.closed_at),
		unread_count,
		hourly,
		id: incident.id,
		title: incident.title,
		project_id: incident.project_id,
		status: incident.status,
		show_banner: incident.show_banner,
		outage: incident.outage,
		status_url: incident.status_url,
		public_message: incident.public_message,
		fix_message: incident.fix_message,
		rule: incident.r#match,
		github_issue_url: incident.github_issue_url,
		fixed_in_version: incident.fixed_in_version,
		fixed_mod_id: incident.fixed_mod_id,
		created_by: incident.created_by,
		created_at: incident.created_at,
		fixed_at: incident.fixed_at,
		ticket_count,
		unresolved_count
	})
}

async fn unresolved(db: &impl ConnectionTrait, incident_id: Uuid) -> Result<u64, DbErr> {
	SupportTickets::find()
		.filter(support_tickets::Column::IncidentId.eq(incident_id))
		.filter(
			support_tickets::Column::Status
				.is_not_in([SupportTicketStatus::Resolved, SupportTicketStatus::Closed])
		)
		.count(db)
		.await
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ListQuery {
	status: Option<SupportIncidentStatus>
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportIncidents")
		.summary("Incidents")
		.description(
			"Active and fixed incidents by default, newest first, with ticket counts. \
			 `status` filters to one state. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): IncidentReadGate,
	Query(query): Query<ListQuery>
) -> SupportResult<Json<Vec<IncidentView>>> {
	let mut select =
		SupportIncidents::find().order_by_desc(support_incidents::Column::CreatedAt);
	select = match query.status {
		Some(status) => select.filter(support_incidents::Column::Status.eq(status)),
		None => select
			.filter(support_incidents::Column::Status.ne(SupportIncidentStatus::Closed))
	};
	let mut views = Vec::new();
	for incident in select.all(&state.database).await? {
		views.push(view(&state.database, staff.user.id, incident).await?);
	}
	Ok(Json(views))
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct IncidentTicket {
	id: Uuid,
	number: i64,
	status: String,
	assignment: Option<String>,
	subject: String,
	joined_at: Option<DateTimeWithTimeZone>,
	replied_at: Option<DateTimeWithTimeZone>,
	player_replied: bool,
	fix_sent: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IncidentDetail {
	#[serde(flatten)]
	incident: IncidentView,
	tickets: Vec<IncidentTicket>
}

const TICKETS_SQL: &str =
	"SELECT t.id, t.number, t.status::text AS status, t.assignment::text AS assignment, \
	 t.subject, j.joined_at, r.replied_at, COALESCE(r.replied_at > j.joined_at, false) \
	 AS player_replied, EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = t.id \
	 AND e.kind = 'incident' AND e.data->>'action' = 'fix_sent' AND \
	 e.data->>'incident_id' = $1) AS fix_sent FROM support_tickets t LEFT JOIN LATERAL \
	 (SELECT max(e.created_at) AS joined_at FROM support_events e WHERE e.ticket_id = \
	 t.id AND e.kind = 'incident' AND e.data->>'action' = 'join' AND \
	 e.data->>'incident_id' = $1) j ON true LEFT JOIN LATERAL (SELECT max(m.created_at) \
	 AS replied_at FROM support_messages m WHERE m.ticket_id = t.id AND m.author_kind = \
	 'contact' AND m.deleted_at IS NULL AND NOT m.awaiting_choice) r ON true WHERE \
	 t.incident_id = $2 AND ($3 OR t.category IS DISTINCT FROM $4) ORDER BY \
	 player_replied DESC, r.replied_at DESC NULLS LAST, t.number DESC";

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportIncident")
		.summary("An incident with its tickets")
		.description(
			"`tickets` lists the attached tickets, those with a player reply since they \
			 joined first (`player_replied`). `fix_sent` is set once the fix message \
			 reached the ticket. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	StaffGate(staff): IncidentReadGate,
	Path(path): Path<IdPath>
) -> SupportResult<Json<IncidentDetail>> {
	let incident = SupportIncidents::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let tickets = IncidentTicket::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		TICKETS_SQL,
		[
			incident.id.to_string().into(),
			incident.id.into(),
			staff.sees_appeals().into(),
			APPEAL.into()
		]
	))
	.all(&state.database)
	.await?;
	Ok(Json(IncidentDetail {
		incident: view(&state.database, staff.user.id, incident).await?,
		tickets
	}))
}

fn text(field: &str, value: &str, max: usize) -> SupportResult<String> {
	let value = value.trim();
	if value.is_empty() || value.chars().count() > max {
		return Err(SupportError::invalid(format!(
			"{field} is required and can be at most {max} characters"
		)));
	}
	Ok(value.to_owned())
}

fn optional_url(field: &str, value: Option<String>) -> SupportResult<Option<String>> {
	let value = value
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty());
	if let Some(url) = &value
		&& (!url.starts_with("https://") || url.chars().count() > MAX_URL)
	{
		return Err(SupportError::invalid(format!(
			"{field} must be an https link of at most {MAX_URL} characters"
		)));
	}
	Ok(value)
}

fn issue_url(value: Option<String>) -> SupportResult<Option<String>> {
	optional_url("github_issue_url", value)?
		.map(|url| {
			normalize_issue_url(&url).ok_or_else(|| {
				SupportError::invalid(
					"github_issue_url must look like https://github.com/owner/repo/issues/1"
				)
			})
		})
		.transpose()
}

async fn check_rule(rule: RuleMatch) -> SupportResult<Value> {
	if rule != RuleMatch::default()
		&& let Err(problem) = rules::compile_matcher(rule.clone(), None).await?
	{
		return Err(SupportError::invalid(problem));
	}
	to_value(&rule).map_err(|error| SupportError::internal(error.to_string()))
}

async fn check_project(
	db: &impl ConnectionTrait,
	project_id: Option<Uuid>
) -> SupportResult<()> {
	if let Some(id) = project_id {
		SupportProjects::find_by_id(id)
			.one(db)
			.await?
			.ok_or_else(|| SupportError::invalid("That project doesn't exist"))?;
	}
	Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CreateIncident {
	title: String,
	project_id: Option<Uuid>,
	public_message: Option<String>,
	#[serde(default, rename = "match")]
	rule: RuleMatch,
	github_issue_url: Option<String>,
	status_url: Option<String>,
	show_banner: Option<bool>,
	#[serde(default)]
	outage: bool,
	#[serde(default)]
	ticket_ids: Vec<Uuid>
}

pub(super) fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createSupportIncident")
		.summary("Create an incident")
		.description(
			"`match` has the rule shape (`categories`, `keywords`, `log_signatures`, \
			 `log_mods`); new tickets that match it join on their own. An empty `match` \
			 means tickets only join by hand. `public_message` defaults to the standard \
			 known-issue reply and goes to every ticket that joins. `show_banner` \
			 defaults to true; `outage` forces it on. `ticket_ids` joins those tickets \
			 at once (\"This is a known issue\" from a ticket). If you can't manage one \
			 of them, nothing is saved. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn create(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Json(body): Json<CreateIncident>
) -> SupportResult<(StatusCode, Json<IncidentView>)> {
	let cipher = state.support_runtime.cipher()?;
	let title = text("title", &body.title, MAX_TITLE)?;
	let public_message = match body.public_message.as_deref() {
		Some(message) => text("public_message", message, MAX_MESSAGE)?,
		None => copy::INCIDENT_PUBLIC.to_owned()
	};
	if body.ticket_ids.len() > MAX_TICKETS {
		return Err(SupportError::invalid(
			"ticket_ids takes at most 200 tickets"
		));
	}
	let rule = check_rule(body.rule).await?;
	check_project(&state.database, body.project_id).await?;
	if body.show_banner == Some(false) && body.outage {
		return Err(banner_locked());
	}
	let txn = state.database.begin().await?;
	let incident = support_incidents::ActiveModel {
		id: Set(Uuid::now_v7()),
		title: Set(title),
		project_id: Set(body.project_id),
		status: Set(SupportIncidentStatus::Active),
		show_banner: Set(body.outage || body.show_banner.unwrap_or(true)),
		outage: Set(body.outage),
		status_url: Set(optional_url("status_url", body.status_url)?),
		public_message: Set(public_message),
		fix_message: Set(None),
		r#match: Set(rule),
		github_issue_url: Set(issue_url(body.github_issue_url)?),
		fixed_in_version: Set(None),
		fixed_mod_id: Set(None),
		created_by: Set(Some(staff.user.id)),
		created_at: Set(Utc::now().fixed_offset()),
		fixed_at: Set(None),
		overflow_until: Set(None)
	}
	.insert(&txn)
	.await?;
	let settings = state.settings.get();
	let release = Release::new(cipher, &settings.support);
	let joined = join_tickets(&txn, release, &staff, &incident, &body.ticket_ids).await?;
	txn.commit().await?;
	after_joins(&state, &joined).await;
	incidents::touch_incident(&state, incident.id).await;
	Ok((
		StatusCode::CREATED,
		Json(view(&state.database, staff.user.id, incident).await?)
	))
}

fn banner_locked() -> SupportError {
	SupportError::unprocessable(
		"banner_locked",
		"Outages always show the banner, so show_banner can't be turned off"
	)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct UpdateIncident {
	title: Option<String>,
	public_message: Option<String>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	project_id: Option<Option<Uuid>>,
	#[serde(rename = "match")]
	rule: Option<RuleMatch>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	github_issue_url: Option<Option<String>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	status_url: Option<Option<String>>,
	show_banner: Option<bool>,
	outage: Option<bool>,
	status: Option<SupportIncidentStatus>
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportIncident")
		.summary("Change an incident")
		.description(
			"Changes the given fields. `show_banner` can't be turned off while `outage` \
			 is set (`422 banner_locked`), and setting `outage` turns it on. `status` \
			 only takes `closed` here, which answers `409 open_tickets` while attached \
			 tickets aren't resolved; **Mark fixed** has its own route. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>,
	Json(body): Json<UpdateIncident>
) -> SupportResult<Json<IncidentView>> {
	let rule = match body.rule {
		Some(rule) => Some(check_rule(rule).await?),
		None => None
	};
	if let Some(Some(project_id)) = body.project_id {
		check_project(&state.database, Some(project_id)).await?;
	}
	let txn = state.database.begin().await?;
	let incident = SupportIncidents::find_by_id(path.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	let outage = body.outage.unwrap_or(incident.outage);
	let show_banner = match body.show_banner {
		Some(false) if outage => return Err(banner_locked()),
		Some(show) => show || outage,
		None => incident.show_banner || outage
	};
	match body.status {
		None => {}
		Some(status) if status == incident.status => {}
		Some(SupportIncidentStatus::Closed) =>
			if unresolved(&txn, incident.id).await? > 0 {
				return Err(SupportError::conflict(
					"open_tickets",
					"Resolve every attached ticket before closing the incident"
				));
			},
		Some(_) =>
			return Err(SupportError::invalid(
				"status only takes closed here; use the fix route to mark it fixed"
			)),
	}
	let mut active: support_incidents::ActiveModel = incident.clone().into();
	if let Some(title) = &body.title {
		active.title = Set(text("title", title, MAX_TITLE)?);
	}
	if let Some(message) = &body.public_message {
		active.public_message = Set(text("public_message", message, MAX_MESSAGE)?);
	}
	if let Some(project_id) = body.project_id {
		active.project_id = Set(project_id);
	}
	if let Some(rule) = rule {
		active.r#match = Set(rule);
	}
	if let Some(url) = body.github_issue_url {
		active.github_issue_url = Set(issue_url(url)?);
	}
	if let Some(url) = body.status_url {
		active.status_url = Set(optional_url("status_url", url)?);
	}
	active.outage = Set(outage);
	active.show_banner = Set(show_banner);
	if let Some(status) = body.status {
		active.status = Set(status);
	}
	let updated = active.update(&txn).await?;
	if updated.status == SupportIncidentStatus::Closed {
		incidents::settle_fix_ask(&txn, updated.id).await?;
	}
	txn.commit().await?;
	incidents::touch_incident(&state, updated.id).await;
	if updated.github_issue_url != incident.github_issue_url {
		incidents::touch_tracker(incident.github_issue_url.as_deref());
		guess_incident_issue(&state, updated.id).await;
	}
	notify_agent(&state, updated.id, "update").await;
	Ok(Json(view(&state.database, staff.user.id, updated).await?))
}

async fn notify_agent(state: &ApiState, incident_id: Uuid, action: &str) {
	let attached = SupportTickets::find()
		.filter(support_tickets::Column::IncidentId.eq(incident_id))
		.filter(support_tickets::Column::Assignment.eq(SupportAssignment::Agent))
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.all(&state.database)
		.await;
	match attached {
		Ok(tickets) =>
			for ticket in tickets {
				state.support_runtime.agent_events().incident_updated(
					&ticket,
					incident_id,
					action
				);
			},
		Err(error) =>
			tracing::warn!(error = %error, "couldn't load an incident's agent tickets"),
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AddTickets {
	ticket_ids: Vec<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Joined {
	joined: u32
}

async fn join_tickets(
	db: &impl ConnectionTrait,
	release: Release<'_>,
	staff: &SupportStaff,
	incident: &support_incidents::Model,
	ticket_ids: &[Uuid]
) -> SupportResult<Vec<incidents::Joined>> {
	if ticket_ids.is_empty() {
		return Ok(Vec::new());
	}
	let mut peeks = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(ticket_ids.to_vec()))
		.all(db)
		.await?;
	peeks.sort_by_key(|ticket| (ticket.contact_id, ticket.id));
	let mut joined = Vec::new();
	for peek in peeks {
		let Some(ticket) = lock_ticket(db, peek.id).await? else {
			continue;
		};
		staff.require(db, &ticket, Need::Manage).await?;
		if let Some(done) = incidents::join_releasing(
			db,
			release,
			ticket,
			incident,
			Some(staff.user.id),
			"staff",
			DiscordNote::Message
		)
		.await?
		{
			joined.push(done);
		}
	}
	Ok(joined)
}

async fn after_joins(state: &ApiState, joined: &[incidents::Joined]) {
	for done in joined {
		incidents::after_join(state, done).await;
	}
}

pub(super) fn add_tickets_doc(op: TransformOperation) -> TransformOperation {
	op.id("addSupportIncidentTickets")
		.summary("Add tickets to an incident")
		.description(
			"Each ticket that joins gets the public message as an automatic reply, \
			 moves to `on_hold` (a resolved ticket too) and leaves Up for \
			 grabs; agent-owned tickets stay with the agent. Closed tickets and tickets \
			 already in it are skipped. At most 200 per call. If you can't manage one \
			 of them, none join. `409 not_active` unless the incident is active. \
			 Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn add_tickets(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>,
	Json(body): Json<AddTickets>
) -> SupportResult<Json<Joined>> {
	if body.ticket_ids.len() > MAX_TICKETS {
		return Err(SupportError::invalid(
			"ticket_ids takes at most 200 tickets"
		));
	}
	let incident = SupportIncidents::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	if incident.status != SupportIncidentStatus::Active {
		return Err(not_active());
	}
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let settings = state.settings.get();
	let release = Release::new(cipher, &settings.support);
	let joined = join_tickets(&txn, release, &staff, &incident, &body.ticket_ids).await?;
	txn.commit().await?;
	after_joins(&state, &joined).await;
	Ok(Json(Joined {
		joined: joined.len() as u32
	}))
}

fn not_active() -> SupportError {
	SupportError::conflict("not_active", "This incident isn't active")
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IncidentTicketPath {
	id: Uuid,
	ticket_id: Uuid
}

pub(super) fn detach_doc(op: TransformOperation) -> TransformOperation {
	op.id("detachSupportIncidentTicket")
		.summary("Detach a ticket from an incident")
		.description(
			"For a ticket that turns out to be something else: it leaves the incident, \
			 goes back to `open` when it was on hold only for the incident (not snoozed \
			 or waiting on a tracked issue's release), and shows in Up for grabs when \
			 nobody owns it. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn detach(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IncidentTicketPath>
) -> SupportResult<StatusCode> {
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, path.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	if ticket.incident_id != Some(path.id) {
		return Err(SupportError::NotFound);
	}
	let detached = incidents::detach(&txn, ticket, Some(staff.user.id), "staff").await?;
	txn.commit().await?;
	incidents::after_detach(&state, &detached, path.id).await;
	Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct FixIncident {
	version: Option<String>,
	mod_id: Option<String>,
	fix_message: Option<String>
}

pub(super) fn fix_doc(op: TransformOperation) -> TransformOperation {
	op.id("fixSupportIncident")
		.summary("Mark an incident fixed")
		.description(
			"With a `version`, each attached ticket gets the fix message when that \
			 version reaches its player (the release check, or Shipped now for a \
			 project with no release source) and then resolves as `known_issue`. \
			 Without one (outages, `self` and `none` projects) every attached ticket \
			 gets it at once. `fix_message` defaults to \"Fixed in {project} {version}. \
			 Update and it should be gone. Reply here if it isn't.\" A version needs a \
			 project; `mod_id` is required for the OneClient bundles project. `409 \
			 not_active` unless the incident is active. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn fix(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>,
	Json(body): Json<FixIncident>
) -> SupportResult<Json<IncidentView>> {
	state.support_runtime.cipher()?;
	let fix_message = match body.fix_message.as_deref().map(str::trim) {
		Some(message) if !message.is_empty() =>
			Some(text("fix_message", message, MAX_MESSAGE)?),
		_ => None
	};
	let incident = SupportIncidents::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let version = body
		.version
		.as_deref()
		.map(str::trim)
		.filter(|version| !version.is_empty());
	let target = match (version, incident.project_id) {
		(Some(_), None) =>
			return Err(SupportError::invalid(
				"A fix version needs a project on the incident"
			)),
		(Some(version), Some(project_id)) => Some(
			releases::target(&state.database, project_id, body.mod_id, version).await?
		),
		(None, _) => None
	};
	let txn = state.database.begin().await?;
	let incident = SupportIncidents::find_by_id(path.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if incident.status != SupportIncidentStatus::Active {
		return Err(not_active());
	}
	let mut active: support_incidents::ActiveModel = incident.into();
	active.status = Set(SupportIncidentStatus::Fixed);
	active.fixed_at = Set(Some(Utc::now().fixed_offset()));
	active.fix_message = Set(fix_message);
	active.fixed_in_version = Set(target.as_ref().map(|target| target.version.clone()));
	active.fixed_mod_id = Set(target.as_ref().and_then(|target| target.mod_id.clone()));
	let fixed = active.update(&txn).await?;
	incidents::settle_fix_ask(&txn, fixed.id).await?;
	txn.commit().await?;
	incidents::touch_incident(&state, fixed.id).await;
	notify_agent(&state, fixed.id, "fixed").await;
	match &target {
		None => incidents::spawn_fix_all(&state, fixed.clone()),
		Some(target) if target.project.release_source == SOURCE_SELF =>
			releases::kick(&state, target.project.id),
		Some(_) => {}
	}
	Ok(Json(view(&state.database, staff.user.id, fixed).await?))
}
