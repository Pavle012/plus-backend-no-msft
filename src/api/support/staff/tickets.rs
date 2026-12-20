use std::{
	collections::{BTreeSet, HashMap},
	slice
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportChannel,
		SupportChoiceOutcome,
		SupportIssueState,
		SupportLinkApprovalStatus,
		SupportResolution,
		SupportTicketStatus
	},
	support_agent_turns,
	support_attachments,
	support_contacts,
	support_events,
	support_issues,
	support_link_approvals,
	support_messages,
	support_projects,
	support_screenings,
	support_ticket_issues,
	support_tickets,
	support_watchers,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	EntityTrait,
	Order,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	TransactionTrait,
	Value as SqlValue,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::{
				assign,
				fanout,
				findings::{self, Finding},
				tracked::{self, TrackedIssue}
			},
			bridge::announce_settled,
			choices,
			contacts,
			copy,
			discord,
			escalation,
			events,
			intake::Context,
			language::{self, SET_BY_STAFF},
			messages,
			ownership::{releases_at, releases_at_many, stale_condition},
			player::{announce_messages, announce_ticket},
			push::{self, PushKind},
			read_log::{self, Reach},
			releases::{self, WatchView},
			requests,
			rules,
			screening::REFUSED,
			snooze::{self, SnoozeRelease},
			staff::{
				TicketPath,
				access::{APPEAL, ManageGate, Need, Ownership, ReadGate, StaffGate},
				ownership::apply_assignee,
				public_name,
				test_builds::{self, TestBuildView},
				views::{
					StaffAttachment,
					StaffMessage,
					StaffTicketEvent,
					StaffTicketSummary,
					open_json,
					staff_events,
					staff_messages,
					staff_unread,
					summaries
				}
			},
			tickets::{self, Release}
		}
	},
	utils::encryption::MessageCipher
};

const PAGE: u64 = 50;
const WAIT_SQL: &str =
	"COALESCE(support_tickets.up_for_grabs_since, support_tickets.created_at)";
const ESCALATED_SQL: &str = "support_tickets.escalated_at";
const UNREAD_RANK_SQL: &str = concat!(
	"(CASE WHEN EXISTS (SELECT 1 FROM support_messages m ",
	"WHERE m.ticket_id = support_tickets.id AND m.author_kind = 'contact' ",
	"AND NOT m.internal AND m.deleted_at IS NULL AND m.id > COALESCE((",
	"SELECT r.last_read_message_id FROM support_read_state r ",
	"WHERE r.ticket_id = support_tickets.id AND r.user_id = $1), 0)) ",
	"THEN 1 ELSE 0 END)"
);
const MAX_TAGS: usize = 32;
const INCIDENT_SHOWN_SQL: &str = concat!(
	"NOT EXISTS (SELECT 1 FROM support_incidents i ",
	"WHERE i.id = support_tickets.incident_id AND (i.status = 'active' OR EXISTS (",
	"SELECT 1 FROM support_events e WHERE e.ticket_id = support_tickets.id ",
	"AND e.kind = 'incident' AND e.data->>'action' = 'fix_sent' ",
	"AND e.data->>'incident_id' = i.id::text AND NOT EXISTS (",
	"SELECT 1 FROM support_messages m WHERE m.ticket_id = support_tickets.id ",
	"AND m.author_kind = 'contact' AND m.created_at > e.created_at))))"
);
const MAX_TAG_CHARS: usize = 64;
const BUILD_PROJECT_SQL: &str =
	"($1 = ANY(support_tickets.project_ids) OR EXISTS (SELECT 1 FROM \
	 support_ticket_issues sti JOIN support_issues si ON si.id = sti.issue_id WHERE \
	 sti.ticket_id = support_tickets.id AND si.project_id = $1))";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TicketQuery {
	status: Option<String>,
	ownership: Option<Ownership>,
	assignee: Option<i32>,
	category: Option<String>,
	project: Option<Uuid>,
	build_project: Option<Uuid>,
	incident: Option<Uuid>,
	tag: Option<String>,
	source: Option<SupportChannel>,
	language: Option<String>,
	q: Option<String>,
	sort: Option<TicketSort>,
	cursor: Option<String>
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum TicketSort {
	Escalated,
	Unread
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TicketReadQuery {
	mark_read: Option<bool>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct StaffTicketPage {
	items: Vec<StaffTicketSummary>,
	next: Option<String>,
	incident_hidden: u64
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportStaffTickets")
		.summary("The support queue")
		.description(
			"Newest ticket first, 50 per page; pass `next` back as `cursor`. \
			 `ownership=up_for_grabs` lists the longest wait first instead, by \
			 `up_for_grabs_since`, and leaves out tickets in an active incident or \
			 waiting on an incident fix; `incident_hidden` counts the ones it left out \
			 under the same filters (0 for other views). `sort=escalated`, only with `ownership=escalated`, \
			 lists the oldest escalation first, by `escalated_at`. `sort=unread`, \
			 only with `incident`, lists the tickets unread for you first, then \
			 newest first. `status` takes one \
			 status or several separated by commas. `q` matches the subject, the contact's name or Discord name, a \
			 Discord ID, a Minecraft UUID or a ticket number (`1234` or `#1234`). It \
			 doesn't search message text. `build_project` lists the tickets a test \
			 build for that project can go to: the project is on the ticket or on an \
			 issue linked to it. `ownership=stale` lists assigned `open` tickets whose \
			 owner hasn't replied since the assignment, or since their own last \
			 reply, for the claim timeout (`support.claim_timeout_secs`, 36 hours by \
			 default), and assigned tickets whose owner is away. `SUPPORT_DEV` without \
			 `VIEW_SUPPORT` sees only tickets escalated to their projects or linked to \
			 their projects' issues; `appeal` tickets need `VIEW_REPORTS`. `unread` is \
			 set when the player wrote after you last opened the ticket. \
			 `handoff_reason` is the agent's reason on a ticket it handed off and \
			 nobody has taken yet, and `handoff_detail` the plain text behind it \
			 when there is one. `last_activity_at` is the newest message the player \
			 can see. `last_agent_action` is the outcome of the agent's latest turn, \
			 and `agent_typing` is true while a turn runs."
		)
		.tag("support")
}

fn parse_statuses(raw: &str) -> SupportResult<Vec<SupportTicketStatus>> {
	raw.split(',')
		.map(str::trim)
		.filter(|part| !part.is_empty())
		.map(|part| {
			serde_json::from_value(Value::String(part.to_owned()))
				.map_err(|_| SupportError::invalid(format!("Unknown status {part}")))
		})
		.collect()
}

fn like_pattern(text: &str) -> String {
	let escaped = text
		.replace('\\', "\\\\")
		.replace('%', "\\%")
		.replace('_', "\\_");
	format!("%{escaped}%")
}

fn ownership_condition(ownership: Ownership, me: i32, timeout_secs: u64) -> Condition {
	match ownership {
		Ownership::Agent => Condition::all()
			.add(support_tickets::Column::Assignment.eq(SupportAssignment::Agent)),
		Ownership::UpForGrabs => Condition::all()
			.add(support_tickets::Column::Assignment.is_null())
			.add(Expr::cust(INCIDENT_SHOWN_SQL)),
		Ownership::Claimed => Condition::all()
			.add(support_tickets::Column::Assignment.eq(SupportAssignment::Claimed)),
		Ownership::Assigned => Condition::all()
			.add(support_tickets::Column::Assignment.eq(SupportAssignment::Assigned)),
		Ownership::Mine => Condition::all()
			.add(support_tickets::Column::AssigneeId.eq(me))
			.add(
				support_tickets::Column::Assignment
					.is_in([SupportAssignment::Claimed, SupportAssignment::Assigned])
			),
		Ownership::Escalated =>
			Condition::all().add(support_tickets::Column::EscalatedAt.is_not_null()),
		Ownership::Stale => stale_condition(Utc::now(), timeout_secs)
	}
}

fn bad_cursor() -> SupportError { SupportError::invalid("cursor is not valid") }

fn wait_cursor(ticket: &support_tickets::Model, by_escalation: bool) -> String {
	let at = if by_escalation {
		ticket.escalated_at
	} else {
		ticket.up_for_grabs_since
	}
	.unwrap_or(ticket.created_at);
	format!("{}_{}", at.timestamp_micros(), ticket.number)
}

fn parse_wait_cursor(raw: &str) -> SupportResult<(DateTime<FixedOffset>, i64)> {
	let (at, number) = raw.split_once('_').ok_or_else(bad_cursor)?;
	let at = at
		.parse::<i64>()
		.ok()
		.and_then(DateTime::from_timestamp_micros)
		.ok_or_else(bad_cursor)?;
	let number = number.parse().map_err(|_| bad_cursor())?;
	Ok((at.fixed_offset(), number))
}

fn parse_unread_cursor(raw: &str) -> SupportResult<(i32, i64)> {
	let (rank, number) = raw.split_once('_').ok_or_else(bad_cursor)?;
	let rank = match rank {
		"0" => 0,
		"1" => 1,
		_ => return Err(bad_cursor())
	};
	let number = number.parse().map_err(|_| bad_cursor())?;
	Ok((rank, number))
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Query(query): Query<TicketQuery>
) -> SupportResult<Json<StaffTicketPage>> {
	let Some(scope) = staff.list_scope(&state.database).await? else {
		return Ok(Json(StaffTicketPage {
			items: Vec::new(),
			next: None,
			incident_hidden: 0
		}));
	};
	let by_escalation = query.sort == Some(TicketSort::Escalated);
	if by_escalation && query.ownership != Some(Ownership::Escalated) {
		return Err(SupportError::invalid(
			"sort=escalated needs ownership=escalated"
		));
	}
	let by_unread = query.sort == Some(TicketSort::Unread);
	if by_unread && query.incident.is_none() {
		return Err(SupportError::invalid("sort=unread needs incident"));
	}
	let key_sql = if by_escalation {
		Some(ESCALATED_SQL)
	} else if query.ownership == Some(Ownership::UpForGrabs) && !by_unread {
		Some(WAIT_SQL)
	} else {
		None
	};
	let mut select = SupportTickets::find().filter(scope);
	if let Some(raw) = query.status.as_deref() {
		let statuses = parse_statuses(raw)?;
		if !statuses.is_empty() {
			select = select.filter(support_tickets::Column::Status.is_in(statuses));
		}
	}
	if let Some(assignee) = query.assignee {
		select = select.filter(support_tickets::Column::AssigneeId.eq(assignee));
	}
	if let Some(category) = query.category.as_deref().filter(|value| !value.is_empty()) {
		select = select.filter(support_tickets::Column::Category.eq(category));
	}
	if let Some(project) = query.project {
		select = select.filter(Expr::cust_with_values(
			"$1 = ANY(support_tickets.project_ids)",
			[project]
		));
	}
	if let Some(project) = query.build_project {
		select = select.filter(Expr::cust_with_values(BUILD_PROJECT_SQL, [project]));
	}
	if let Some(incident) = query.incident {
		select = select.filter(support_tickets::Column::IncidentId.eq(incident));
	}
	if let Some(tag) = query.tag.as_deref().filter(|value| !value.is_empty()) {
		select = select
			.filter(Expr::cust_with_values("$1 = ANY(support_tickets.tags)", [
				tag.to_owned()
			]));
	}
	if let Some(source) = query.source {
		select = select.filter(support_tickets::Column::Source.eq(source));
	}
	if let Some(raw) = query
		.language
		.as_deref()
		.map(str::trim)
		.filter(|value| !value.is_empty())
	{
		let language = language::from_locale(raw).ok_or_else(invalid_language)?;
		select = select.filter(support_tickets::Column::Language.eq(language));
	}
	if let Some(q) = query
		.q
		.as_deref()
		.map(str::trim)
		.filter(|value| !value.is_empty())
	{
		let pattern = like_pattern(q);
		let mut contact_matches = Condition::any()
			.add(Expr::cust_with_values(
				"support_contacts.display_name ILIKE $1",
				[pattern.clone()]
			))
			.add(Expr::cust_with_values(
				"support_contacts.discord_username ILIKE $1",
				[pattern.clone()]
			))
			.add(support_contacts::Column::DiscordUserId.eq(q));
		if let Ok(uuid) = Uuid::parse_str(q) {
			let players = User::find()
				.select_only()
				.column(user::Column::Id)
				.filter(user::Column::MinecraftUuid.eq(uuid))
				.into_query();
			contact_matches = contact_matches
				.add(support_contacts::Column::UserId.in_subquery(players));
		}
		let named = SupportContacts::find()
			.select_only()
			.column(support_contacts::Column::Id)
			.filter(contact_matches)
			.into_query();
		let mut matches = Condition::any()
			.add(Expr::cust_with_values(
				"support_tickets.subject ILIKE $1",
				[pattern]
			))
			.add(support_tickets::Column::ContactId.in_subquery(named));
		if let Ok(number) = q.trim_start_matches('#').parse::<i64>() {
			matches = matches.add(support_tickets::Column::Number.eq(number));
		}
		select = select.filter(matches);
	}
	let incident_hidden = if query.ownership == Some(Ownership::UpForGrabs) {
		select
			.clone()
			.filter(support_tickets::Column::Assignment.is_null())
			.filter(Expr::cust(format!("NOT ({INCIDENT_SHOWN_SQL})")))
			.count(&state.database)
			.await?
	} else {
		0
	};
	if let Some(ownership) = query.ownership {
		let timeout = state.settings.get().support.claim_timeout_secs;
		select = select.filter(ownership_condition(ownership, staff.user.id, timeout));
	}
	select = match key_sql {
		Some(key) => select
			.order_by(Expr::cust(key), Order::Asc)
			.order_by_asc(support_tickets::Column::Number),
		None if by_unread => select
			.order_by(
				Expr::cust_with_values(UNREAD_RANK_SQL, [staff.user.id]),
				Order::Desc
			)
			.order_by_desc(support_tickets::Column::Number),
		None => select.order_by_desc(support_tickets::Column::Number)
	};
	if let Some(cursor) = query.cursor.as_deref() {
		if let Some(key) = key_sql {
			let (at, number) = parse_wait_cursor(cursor)?;
			select = select.filter(Expr::cust_with_values(
				format!("({key}, support_tickets.number) > ($1, $2)"),
				[SqlValue::from(at), SqlValue::from(number)]
			));
		} else if by_unread {
			let (rank, number) = parse_unread_cursor(cursor)?;
			select = select.filter(Expr::cust_with_values(
				format!("({UNREAD_RANK_SQL}, support_tickets.number) < ($2, $3)"),
				[
					SqlValue::from(staff.user.id),
					SqlValue::from(rank),
					SqlValue::from(number)
				]
			));
		} else {
			let number: i64 = cursor.parse().map_err(|_| bad_cursor())?;
			select = select.filter(support_tickets::Column::Number.lt(number));
		}
	}
	let mut rows = select.limit(PAGE + 1).all(&state.database).await?;
	let more = rows.len() as u64 > PAGE;
	rows.truncate(PAGE as usize);
	let ids: Vec<Uuid> = rows.iter().map(|ticket| ticket.id).collect();
	let unread = staff_unread(&state.database, staff.user.id, &ids).await?;
	let next = rows.last().filter(|_| more).map(|ticket| {
		if key_sql.is_some() {
			wait_cursor(ticket, by_escalation)
		} else if by_unread {
			format!("{}_{}", i32::from(unread.contains(&ticket.id)), ticket.number)
		} else {
			ticket.number.to_string()
		}
	});
	let releases =
		releases_at_many(&state.database, &rows, &state.settings.get().support).await?;
	let mut items =
		summaries(&state.database, &rows, &state.settings.get().support_agent).await?;
	let redacted = !staff.full_view();
	for item in &mut items {
		item.unread = Some(unread.contains(&item.id));
		item.releases_at = releases.get(&item.id).copied();
		if redacted {
			item.redact();
		}
	}
	read_log::panel_read(
		&state.database,
		&staff,
		"GET /admin/support/tickets",
		Reach::Many,
		ids
	)
	.await;
	Ok(Json(StaffTicketPage {
		items,
		next,
		incident_hidden
	}))
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum TicketViewKind {
	Full,
	Maintainer
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct StaffContact {
	id: Uuid,
	display_name: String,
	discord_user_id: Option<String>,
	discord_username: Option<String>,
	guild_joined_at: Option<DateTime<FixedOffset>>,
	linked: bool,
	blocked_until: Option<DateTime<FixedOffset>>,
	block_reason: Option<String>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LinkedUser {
	id: i32,
	uuid: Uuid,
	username: Option<String>,
	created_at: DateTime<FixedOffset>,
	first_login_at: Option<DateTime<FixedOffset>>,
	blacklisted: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LinkedIssue {
	id: Uuid,
	project_id: Option<Uuid>,
	repo: String,
	number: Option<i32>,
	url: Option<String>,
	title: String,
	state: SupportIssueState,
	fixed_in_version: Option<String>,
	pr_url: Option<String>,
	pr_state: Option<String>,
	gone_at: Option<DateTime<FixedOffset>>,
	gone_reason: Option<String>,
	ticket_count: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LinkApprovalView {
	id: Uuid,
	ticket_id: Uuid,
	message_id: i64,
	url: String,
	host: String,
	status: SupportLinkApprovalStatus,
	decided_by: Option<i32>,
	always_allow: bool,
	created_at: DateTime<FixedOffset>,
	expires_at: DateTime<FixedOffset>,
	decided_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct StaffTicketDetail {
	#[serde(flatten)]
	summary: StaffTicketSummary,
	view: TicketViewKind,
	can_manage: bool,
	can_note: bool,
	client_info: Option<Value>,
	log_summary: Option<Value>,
	agent_notes: Option<String>,
	agent_notes_updated_at: Option<DateTime<FixedOffset>>,
	findings: Vec<Finding>,
	tracked_issues: Vec<TrackedIssue>,
	persona: Option<String>,
	ai_disclosed: bool,
	solve_check: Option<Value>,
	info_gathering_since: Option<DateTime<FixedOffset>>,
	agent_cutoff_until: Option<DateTime<FixedOffset>>,
	screen_flagged_at: Vec<DateTime<FixedOffset>>,
	agent_turns: u64,
	agent_turn_started_at: Option<DateTime<FixedOffset>>,
	watching: bool,
	requests: Vec<requests::StaffRequest>,
	release_watches: Vec<WatchView>,
	issues: Vec<LinkedIssue>,
	test_builds: Vec<TestBuildView>,
	link_approvals: Vec<LinkApprovalView>,
	escalation_note: Option<String>,
	contact: Option<StaffContact>,
	user: Option<LinkedUser>,
	messages: Vec<StaffMessage>,
	attachments: Vec<StaffAttachment>,
	events: Vec<StaffTicketEvent>
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportStaffTicket")
		.summary("A ticket with its whole timeline")
		.description(
			"Every message, notes and whispers included, with deleted and edited ones \
			 marked; edit events carry the original text as `previous`. `releases_at` \
			 is when a claimed ticket waiting on its owner goes back up for grabs. \
			 `handover_requests` lists the open requests to the current owner to hand \
			 the ticket over, without the ones the owner kept. `escalated_to` is the \
			 maintainer the last escalation notified. `screen_flagged_at` lists when \
			 screening flagged the player inside the cutoff window, oldest first, \
			 leaving out refusals and cleared flags. Opening a ticket marks its \
			 messages read for you, so `unread` is false here and in the queue until \
			 the player writes again. `mark_read=false` reads it without marking \
			 anything read, for previews; `unread` then says whether the player \
			 wrote after you last opened it. `watching` says whether you watch it. \
			 `findings` lists what the agent added to the shared findings store from \
			 this ticket, oldest first. `tracked_issues` lists the separate problems \
			 tracked in the ticket; edit them with `putSupportTrackedIssue`. A \
			 `SUPPORT_DEV` maintainer without `VIEW_SUPPORT` gets `view: maintainer`, \
			 which leaves out `contact` and `user` (both null). A staff message's \
			 `author_name` is the name players see (the author's public name when \
			 set) and `author_account_name` is the account name. A `rule` event's \
			 `reply_id` is the automatic reply it sent; `resolved` says whether the \
			 rule resolved the ticket, with the resolution in `resolved_as` and \
			 `resolved_detail`."
		)
		.tag("support")
}

fn open_text(
	cipher: &MessageCipher,
	value: Option<String>
) -> SupportResult<Option<String>> {
	Ok(match value {
		Some(text) if MessageCipher::key_id_of(&text).is_some() =>
			Some(cipher.decrypt(&text)?),
		other => other
	})
}

pub(super) async fn get(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Path(path): Path<TicketPath>,
	Query(read): Query<TicketReadQuery>
) -> SupportResult<Json<StaffTicketDetail>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let ticket = tickets::by_id(db, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let access = staff.require(db, &ticket, Need::Read).await?;
	read_log::panel_read(db, &staff, "GET /admin/support/tickets/{id}", Reach::One, [
		ticket.id
	])
	.await;
	let redacted = access.redacted();
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let rows = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.order_by_asc(support_messages::Column::Id)
		.all(db)
		.await?;
	let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
	let newest_id = ids.last().copied();
	let attachments = if ids.is_empty() {
		Vec::new()
	} else {
		SupportAttachments::find()
			.filter(support_attachments::Column::MessageId.is_in(ids))
			.order_by_asc(support_attachments::Column::CreatedAt)
			.all(db)
			.await?
	};
	let messages = staff_messages(db, cipher, &ticket, rows, &attachments).await?;
	let event_rows = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.order_by_asc(support_events::Column::Id)
		.all(db)
		.await?;
	let events = staff_events(db, cipher, event_rows, redacted).await?;
	let user = match (contact.user_id, redacted) {
		(Some(id), false) => User::find_by_id(id).one(db).await?.map(|user| LinkedUser {
			id: user.id,
			uuid: user.minecraft_uuid,
			username: user.username,
			created_at: user.created_at,
			first_login_at: user.first_login_at,
			blacklisted: user.blacklisted
		}),
		_ => None
	};
	let mut summary = summaries(
		db,
		slice::from_ref(&ticket),
		&state.settings.get().support_agent
	)
	.await?
	.pop()
	.ok_or_else(|| SupportError::internal("ticket summary missing"))?;
	summary.releases_at = releases_at(db, &ticket, &state.settings.get().support).await?;
	if redacted {
		summary.redact();
	}
	if read.mark_read.unwrap_or(true) {
		if let Some(&newest) = newest_id.as_ref()
			&& contact.user_id != Some(staff.user.id)
		{
			messages::mark_read(db, ticket.id, staff.user.id, newest).await?;
		}
		summary.unread = Some(false);
	} else {
		let unread = staff_unread(db, staff.user.id, slice::from_ref(&ticket.id)).await?;
		summary.unread = Some(unread.contains(&ticket.id));
	}
	let screen_flagged_at: Vec<DateTime<FixedOffset>> = if redacted {
		Vec::new()
	} else {
		let window = state
			.settings
			.get()
			.support_agent
			.screening
			.cutoff_window_days;
		let since = (Utc::now() - TimeDelta::days(i64::from(window))).fixed_offset();
		SupportScreenings::find()
			.select_only()
			.column(support_screenings::Column::FlaggedAt)
			.filter(support_screenings::Column::ContactId.eq(contact.id))
			.filter(support_screenings::Column::FlaggedAt.gt(since))
			.filter(support_screenings::Column::ClearedAt.is_null())
			.filter(
				Condition::any()
					.add(support_screenings::Column::Reason.is_null())
					.add(support_screenings::Column::Reason.ne(REFUSED))
			)
			.order_by_asc(support_screenings::Column::FlaggedAt)
			.into_tuple::<Option<DateTime<FixedOffset>>>()
			.all(db)
			.await?
			.into_iter()
			.flatten()
			.collect()
	};
	let watching = SupportWatchers::find()
		.filter(support_watchers::Column::TicketId.eq(ticket.id))
		.filter(support_watchers::Column::UserId.eq(staff.user.id))
		.count(db)
		.await?
		> 0;
	let issue_ids: Vec<Uuid> = SupportTicketIssues::find()
		.select_only()
		.column(support_ticket_issues::Column::IssueId)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket.id))
		.into_tuple()
		.all(db)
		.await?;
	let issues = if issue_ids.is_empty() {
		Vec::new()
	} else {
		let mut linked = SupportTicketIssues::find()
			.select_only()
			.column(support_ticket_issues::Column::IssueId)
			.column_as(support_ticket_issues::Column::TicketId.count(), "count")
			.filter(support_ticket_issues::Column::IssueId.is_in(issue_ids.clone()))
			.group_by(support_ticket_issues::Column::IssueId);
		if !staff.sees_appeals() {
			linked = linked.inner_join(SupportTickets).filter(
				Condition::any()
					.add(support_tickets::Column::Category.is_null())
					.add(support_tickets::Column::Category.ne(APPEAL))
			);
		}
		let counts: HashMap<Uuid, i64> = linked
			.into_tuple::<(Uuid, i64)>()
			.all(db)
			.await?
			.into_iter()
			.collect();
		SupportIssues::find()
			.filter(support_issues::Column::Id.is_in(issue_ids))
			.order_by_asc(support_issues::Column::CreatedAt)
			.all(db)
			.await?
			.into_iter()
			.map(|issue| LinkedIssue {
				id: issue.id,
				project_id: issue.project_id,
				repo: issue.repo,
				number: issue.number,
				url: issue.url,
				title: issue.title,
				state: issue.state,
				fixed_in_version: issue.fixed_in_version,
				pr_url: issue.pr_url,
				pr_state: issue.pr_state,
				gone_at: issue.gone_at,
				gone_reason: issue.gone_reason,
				ticket_count: counts.get(&issue.id).copied().unwrap_or(0)
			})
			.collect()
	};
	let agent_turns = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.count(db)
		.await?;
	let agent_turn_started_at = SupportAgentTurns::find()
		.select_only()
		.column(support_agent_turns::Column::StartedAt)
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.filter(support_agent_turns::Column::EndedAt.is_null())
		.order_by_desc(support_agent_turns::Column::StartedAt)
		.into_tuple::<DateTime<FixedOffset>>()
		.one(db)
		.await?;
	let link_approvals = SupportLinkApprovals::find()
		.filter(support_link_approvals::Column::TicketId.eq(ticket.id))
		.order_by_asc(support_link_approvals::Column::CreatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|approval| LinkApprovalView {
			id: approval.id,
			ticket_id: approval.ticket_id,
			message_id: approval.message_id,
			url: approval.url,
			host: approval.host,
			status: approval.status,
			decided_by: approval.decided_by,
			always_allow: approval.always_allow,
			created_at: approval.created_at,
			expires_at: approval.expires_at,
			decided_at: approval.decided_at
		})
		.collect();
	Ok(Json(StaffTicketDetail {
		summary,
		view: if redacted {
			TicketViewKind::Maintainer
		} else {
			TicketViewKind::Full
		},
		can_manage: access.manage,
		can_note: access.can_note(),
		client_info: open_json(cipher, ticket.client_info.clone())?,
		log_summary: open_json(cipher, ticket.log_summary.clone())?,
		agent_notes: open_text(cipher, ticket.agent_notes.clone())?,
		agent_notes_updated_at: ticket.agent_notes_updated_at,
		findings: findings::of_ticket(db, cipher, ticket.id).await?,
		tracked_issues: tracked::of_ticket(db, cipher, ticket.id).await?,
		persona: ticket.persona.clone(),
		ai_disclosed: ticket.ai_disclosed,
		solve_check: open_json(cipher, ticket.solve_check.clone())?,
		info_gathering_since: ticket.info_gathering_since,
		agent_cutoff_until: contact.agent_cutoff_until,
		screen_flagged_at,
		agent_turns,
		agent_turn_started_at,
		watching,
		requests: requests::of_ticket(db, ticket.id).await?,
		release_watches: releases::watches_of(db, ticket.id).await?,
		issues,
		test_builds: test_builds::of_ticket(db, cipher, ticket.id, redacted).await?,
		link_approvals,
		escalation_note: escalation::note_of(db, cipher, &ticket).await?,
		contact: (!redacted).then(|| StaffContact {
			id: contact.id,
			display_name: contact.display_name,
			discord_user_id: contact.discord_user_id,
			discord_username: contact.discord_username,
			guild_joined_at: contact.guild_joined_at,
			linked: contact.user_id.is_some(),
			blocked_until: contact.blocked_until,
			block_reason: contact.block_reason,
			created_at: contact.created_at
		}),
		user,
		messages,
		attachments: attachments.iter().map(StaffAttachment::from).collect(),
		events
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TicketUpdate {
	status: Option<SupportTicketStatus>,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	suggested_resolution: Option<Option<SupportResolution>>,
	category: Option<String>,
	project_ids: Option<Vec<Uuid>>,
	priority: Option<i16>,
	tags: Option<Vec<String>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	language: Option<Option<String>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	assignee_id: Option<Option<i32>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	snoozed_until: Option<Option<DateTime<FixedOffset>>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	snooze_release: Option<Option<SnoozeRelease>>
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportStaffTicket")
		.summary("Change a ticket's status, resolution or fields")
		.description(
			"`resolution` is required when `status` becomes `resolved` or `closed` (a \
			 resolved ticket being closed keeps its resolution), and \
			 `resolution_detail` with `third_party_mod` (it's dropped for other \
			 resolutions). `duplicate` and `known_issue` come only from a merge or an \
			 incident fix. `bug_filed`, also as `suggested_resolution`, needs a filed \
			 issue linked to the ticket (`422 no_issue`). `suggested_resolution` is \
			 what the player's \"It's fixed\" resolves with; it can't be `duplicate`, \
			 `known_issue`, `no_reply` or `spam`, and `third_party_mod` needs \
			 `resolution_detail` in the same request. Resolving tells the player on \
			 Discord and in game. Moving a resolved ticket to anything but `closed` \
			 reopens it. A status change on a closed ticket answers `409 closed`. \
			 `suggested_resolution` and `language` take null to clear. `language` is \
			 stored as its lowercase primary subtag (`pt-BR` becomes `pt`); anything \
			 else answers `422 invalid_language`. `assignee_id` set to yourself claims \
			 the ticket (with the claim limit, `429 claim_limit`), set to someone else \
			 assigns it to them, and null releases it. Assigning to someone else, and \
			 taking or releasing someone else's ticket, need `ASSIGN_SUPPORT`; an \
			 agent-owned ticket answers `409 agent_owner` until it's taken over. \
			 `snoozed_until` (a future time) or `snooze_release` (`{project_id, \
			 mod_id?, version}`, `mod_id` only for the OneClient bundles project) \
			 snoozes the ticket and puts it on hold; one replaces the other, and null \
			 clears it. A contact reply ends a time snooze; a release snooze ends when \
			 that version reaches the player. Moving the ticket off `on_hold` clears \
			 the snooze. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(in crate::api) fn validate_resolution(
	resolution: SupportResolution,
	detail: Option<&str>
) -> SupportResult<()> {
	if resolution == SupportResolution::ThirdPartyMod
		&& detail.is_none_or(|detail| detail.trim().is_empty())
	{
		return Err(SupportError::invalid(
			"resolution_detail names the mod for third_party_mod"
		));
	}
	Ok(())
}

pub(in crate::api) fn detail_for(
	resolution: SupportResolution,
	detail: Option<String>
) -> Option<String> {
	detail.filter(|_| resolution == SupportResolution::ThirdPartyMod)
}

pub(in crate::api) fn check_staff_resolution(
	resolution: SupportResolution,
	current: Option<SupportResolution>
) -> SupportResult<()> {
	if matches!(
		resolution,
		SupportResolution::Duplicate | SupportResolution::KnownIssue
	) && current != Some(resolution)
	{
		return Err(SupportError::invalid(
			"duplicate comes from a merge and known_issue from an incident fix"
		));
	}
	Ok(())
}

fn check_suggestion(
	suggested: SupportResolution,
	detail: Option<&str>
) -> SupportResult<()> {
	if matches!(
		suggested,
		SupportResolution::Duplicate
			| SupportResolution::KnownIssue
			| SupportResolution::NoReply
			| SupportResolution::Spam
	) {
		return Err(SupportError::invalid(
			"suggested_resolution can't be duplicate, known_issue, no_reply or spam"
		));
	}
	validate_resolution(suggested, detail)
}

fn is_solved(status: SupportTicketStatus) -> bool {
	matches!(
		status,
		SupportTicketStatus::Resolved | SupportTicketStatus::Closed
	)
}

fn invalid_language() -> SupportError {
	SupportError::unprocessable(
		"invalid_language",
		"language must be a language code such as en, es or pt-BR"
	)
}

pub(in crate::api) fn clean_language(
	raw: Option<String>
) -> SupportResult<Option<String>> {
	match raw.as_deref().map(str::trim) {
		None | Some("") => Ok(None),
		Some(value) => language::from_locale(value)
			.map(Some)
			.ok_or_else(invalid_language)
	}
}

pub(in crate::api) fn clean_tags(tags: Vec<String>) -> SupportResult<Vec<String>> {
	let tags: BTreeSet<String> = tags
		.into_iter()
		.map(|tag| tag.trim().to_owned())
		.filter(|tag| !tag.is_empty())
		.collect();
	if tags.len() > MAX_TAGS || tags.iter().any(|tag| tag.chars().count() > MAX_TAG_CHARS)
	{
		return Err(SupportError::invalid(format!(
			"At most {MAX_TAGS} tags of {MAX_TAG_CHARS} characters each"
		)));
	}
	Ok(tags.into_iter().collect())
}

pub(in crate::api) async fn has_filed_issue(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> SupportResult<bool> {
	let linked = SupportTicketIssues::find()
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket_id))
		.filter(support_issues::Column::State.ne(SupportIssueState::Draft))
		.filter(support_issues::Column::GoneAt.is_null())
		.count(db)
		.await?;
	Ok(linked > 0)
}

async fn move_status(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	to: SupportTicketStatus,
	actor: i32
) -> SupportResult<support_tickets::Model> {
	let from = ticket.status;
	if from == to {
		return Ok(ticket);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(to);
	active.updated_at = Set(Utc::now().fixed_offset());
	active.pending_since = Set(None);
	active.reminded_at = Set(None);
	active.greeting_hold_at = Set(None);
	let moved = active.update(db).await?;
	events::write(
		db,
		moved.id,
		Some(actor),
		"status",
		json!({ "from": from, "to": to, "reason": "staff" })
	)
	.await?;
	Ok(moved)
}

pub(super) fn solved_lines(
	resolution: SupportResolution,
	name: &str
) -> (String, &'static str, bool) {
	match resolution {
		SupportResolution::BugFiled => (
			copy::staff_solved_bug_filed(name),
			copy::BUG_FILED_SOLVED,
			true
		),
		SupportResolution::NoReply => (
			copy::NO_REPLY_IN_GAME.to_owned(),
			copy::MARKED_NO_REPLY,
			false
		),
		_ => (copy::MARKED_SOLVED.to_owned(), copy::MARKED_SOLVED, true)
	}
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<TicketUpdate>
) -> SupportResult<Json<StaffTicketSummary>> {
	let cipher = state.support_runtime.cipher()?;
	let all = state.settings.get();
	let settings = &all.support;
	let me = staff.user.id;

	if let Some(category) = &body.category
		&& !settings.categories.contains(category)
	{
		return Err(SupportError::invalid(format!(
			"Unknown category {category}"
		)));
	}
	if let Some(priority) = body.priority
		&& !(0..=1).contains(&priority)
	{
		return Err(SupportError::invalid("priority is 0 (normal) or 1 (high)"));
	}
	let tags = body.tags.map(clean_tags).transpose()?;
	let language = body.language.map(clean_language).transpose()?;
	let resolution_detail = body
		.resolution_detail
		.map(|detail| detail.trim().to_owned())
		.filter(|detail| !detail.is_empty());
	if let Some(resolution) = body.resolution {
		validate_resolution(resolution, resolution_detail.as_deref())?;
	}
	if let Some(Some(suggested)) = body.suggested_resolution {
		check_suggestion(suggested, resolution_detail.as_deref())?;
	}
	let project_ids = match body.project_ids {
		Some(ids) => {
			let mut unique = Vec::with_capacity(ids.len());
			for id in ids {
				if !unique.contains(&id) {
					unique.push(id);
				}
			}
			let found = SupportProjects::find()
				.filter(support_projects::Column::Id.is_in(unique.clone()))
				.count(&state.database)
				.await?;
			if found != unique.len() as u64 {
				return Err(SupportError::invalid("Unknown project in project_ids"));
			}
			Some(unique)
		}
		None => None
	};
	if let Some(Some(until)) = body.snoozed_until
		&& until <= Utc::now()
	{
		return Err(SupportError::invalid("snoozed_until must be in the future"));
	}
	if matches!(body.snoozed_until, Some(Some(_)))
		&& matches!(body.snooze_release, Some(Some(_)))
	{
		return Err(SupportError::invalid(
			"Snooze until a time or until a release, not both"
		));
	}
	let snooze_release = match body.snooze_release {
		Some(Some(release)) => {
			let target = releases::target(
				&state.database,
				release.project_id,
				release.mod_id,
				&release.version
			)
			.await?;
			Some(Some(SnoozeRelease {
				project_id: target.project.id,
				mod_id: target.mod_id,
				version: target.version
			}))
		}
		other => other.map(|_| None)
	};
	let snoozing = matches!(body.snoozed_until, Some(Some(_)))
		|| matches!(snooze_release, Some(Some(_)));
	if snoozing
		&& body
			.status
			.is_some_and(|status| status != SupportTicketStatus::OnHold)
	{
		return Err(SupportError::invalid("A snoozed ticket stays on hold"));
	}

	let txn = state.database.begin().await?;
	let peek = tickets::by_id(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	contacts::lock(&txn, peek.contact_id).await?;
	let mut ticket = SupportTickets::find_by_id(path.id)
		.filter(support_tickets::Column::ContactId.eq(peek.contact_id))
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::Unavailable)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	let target = body.status.filter(|status| *status != ticket.status);
	let snooze_change = body.snoozed_until.is_some() || snooze_release.is_some();
	if ticket.status == SupportTicketStatus::Closed && (target.is_some() || snooze_change)
	{
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	if snoozing && ticket.status == SupportTicketStatus::Resolved {
		return Err(SupportError::invalid(
			"Reopen the ticket before snoozing it"
		));
	}
	let target = if snoozing && ticket.status != SupportTicketStatus::OnHold {
		Some(SupportTicketStatus::OnHold)
	} else {
		target
	};
	if let Some(resolution) = body.resolution {
		check_staff_resolution(resolution, ticket.resolution)?;
	}
	let wants_bug_filed = body.resolution == Some(SupportResolution::BugFiled)
		|| body.suggested_resolution == Some(Some(SupportResolution::BugFiled));
	if wants_bug_filed && !has_filed_issue(&txn, ticket.id).await? {
		return Err(SupportError::unprocessable(
			"no_issue",
			"Link a filed issue before resolving as bug filed"
		));
	}
	let contact = contacts::by_id(&txn, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(&txn).await?,
		None => None
	};
	let assignee_before = ticket.assignee_id;
	if let Some(target) = body.assignee_id {
		ticket = apply_assignee(&txn, settings, &staff, ticket, target).await?;
	}

	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.clone().into();
	let mut changed = false;
	let mut category_changed = false;
	let mut routing_changed = false;
	if let Some(category) = body
		.category
		.filter(|category| ticket.category.as_ref() != Some(category))
	{
		events::write(
			&txn,
			ticket.id,
			Some(me),
			"category",
			json!({ "from": ticket.category, "to": category })
		)
		.await?;
		active.category = Set(Some(category));
		changed = true;
		category_changed = true;
		routing_changed = true;
	}
	if let Some(ids) = project_ids.filter(|ids| *ids != ticket.project_ids) {
		events::write(
			&txn,
			ticket.id,
			Some(me),
			"project",
			json!({ "from": ticket.project_ids, "to": ids })
		)
		.await?;
		active.project_ids = Set(ids);
		changed = true;
		routing_changed = true;
	}
	if let Some(tags) = tags.filter(|tags| *tags != ticket.tags) {
		events::write(
			&txn,
			ticket.id,
			Some(me),
			"tag",
			json!({ "from": ticket.tags, "to": tags })
		)
		.await?;
		active.tags = Set(tags);
		changed = true;
	}
	if let Some(priority) = body
		.priority
		.filter(|priority| *priority != ticket.priority)
	{
		active.priority = Set(priority);
		changed = true;
	}
	if let Some(language) = language.filter(|language| *language != ticket.language) {
		events::write(
			&txn,
			ticket.id,
			Some(me),
			"language",
			json!({ "from": ticket.language, "to": language, "by": SET_BY_STAFF })
		)
		.await?;
		active.language = Set(language);
		changed = true;
	}
	if let Some(suggested) = body.suggested_resolution {
		let unsolved = !is_solved(ticket.status);
		let detail = match suggested {
			Some(SupportResolution::ThirdPartyMod) if unsolved =>
				resolution_detail.clone(),
			_ if unsolved
				&& ticket.suggested_resolution
					== Some(SupportResolution::ThirdPartyMod) =>
				None,
			_ => ticket.resolution_detail.clone()
		};
		if suggested != ticket.suggested_resolution || detail != ticket.resolution_detail
		{
			active.suggested_resolution = Set(suggested);
			active.resolution_detail = Set(detail);
			changed = true;
		}
	}
	let leaving_hold = target.is_some_and(|to| to != SupportTicketStatus::OnHold);
	if snooze_change || leaving_hold {
		let current = SnoozeRelease::of(&ticket);
		let (until, release) = match (body.snoozed_until, &snooze_release) {
			(Some(Some(until)), _) => (Some(until), None),
			(_, Some(Some(release))) => (None, Some(release.clone())),
			_ if leaving_hold => (None, None),
			(until, release) => (
				until.map_or(ticket.snoozed_until, |_| None),
				match release {
					Some(_) => None,
					None => current.clone()
				}
			)
		};
		if until != ticket.snoozed_until || release != current {
			let data = if until.is_some() || release.is_some() {
				snooze::set_event(until, release.as_ref())
			} else {
				json!({ "action": "cleared" })
			};
			events::write(&txn, ticket.id, Some(me), snooze::EVENT_KIND, data).await?;
			active.snoozed_until = Set(until);
			active.snooze_release = Set(release.as_ref().map(SnoozeRelease::stored));
			changed = true;
		}
	}
	if changed {
		active.updated_at = Set(now);
		ticket = active.update(&txn).await?;
	}

	let name = public_name::shown_name(&txn, &staff.user).await?;
	let mut lines = Vec::new();
	let mut released = Vec::new();
	let mut orphans = Vec::new();
	match target {
		None =>
			if let Some(resolution) = body.resolution {
				if !matches!(
					ticket.status,
					SupportTicketStatus::Resolved | SupportTicketStatus::Closed
				) {
					return Err(SupportError::invalid(
						"A resolution needs status resolved or closed"
					));
				}
				let detail = detail_for(resolution, resolution_detail.clone());
				if ticket.resolution != Some(resolution)
					|| ticket.resolution_detail != detail
				{
					events::write(
						&txn,
						ticket.id,
						Some(me),
						"resolution",
						json!({ "from": ticket.resolution, "to": resolution })
					)
					.await?;
					let mut active: support_tickets::ActiveModel = ticket.into();
					active.resolution = Set(Some(resolution));
					active.resolution_detail = Set(detail);
					active.updated_at = Set(now);
					ticket = active.update(&txn).await?;
				}
			},
		Some(SupportTicketStatus::Resolved) => {
			let resolution = body.resolution.ok_or_else(|| {
				SupportError::invalid("resolution is required to resolve a ticket")
			})?;
			ticket = tickets::resolve(
				&txn,
				ticket,
				resolution,
				detail_for(resolution, resolution_detail.clone()),
				Some(me),
				"staff"
			)
			.await?;
			let (in_game, on_discord, rating) = solved_lines(resolution, &name);
			lines.push(messages::system_line(&txn, cipher, ticket.id, &in_game).await?);
			discord::solved_line(&txn, cipher, &contact, &ticket, on_discord, rating)
				.await?;
		}
		Some(SupportTicketStatus::Closed) => {
			let resolution = body.resolution.or(ticket.resolution).ok_or_else(|| {
				SupportError::invalid("resolution is required to close a ticket")
			})?;
			let detail = if body.resolution.is_some() {
				detail_for(resolution, resolution_detail.clone())
			} else {
				ticket.resolution_detail.clone()
			};
			validate_resolution(resolution, detail.as_deref())?;
			let (closed, choices) =
				tickets::close(&txn, ticket, Some((resolution, detail)), Some(me), "staff")
					.await?;
			orphans = choices;
			ticket = closed;
			lines.push(
				messages::system_line(&txn, cipher, ticket.id, copy::CLOSED_LINE).await?
			);
		}
		Some(to) => {
			if ticket.status == SupportTicketStatus::Resolved {
				let reopened = tickets::reopen(
					&txn,
					ticket,
					Some(me),
					"staff",
					Some((
						SupportChoiceOutcome::ReopenedElsewhere,
						Release::new(cipher, settings)
					))
				)
				.await?;
				for choice in &reopened.released_choices {
					released.extend(tickets::released_messages(&txn, choice.id).await?);
				}
				ticket = reopened.ticket;
			}
			ticket = move_status(&txn, ticket, to, me).await?;
		}
	}

	let context = Context {
		cipher,
		settings,
		agent: &all.support_agent,
		contact: &contact,
		user: user.as_ref(),
		alt: None
	};
	let settled = choices::settle(&txn, &context, orphans).await?;
	let unowned = ticket.assignment.is_none();
	if category_changed && !is_solved(ticket.status) {
		ticket = assign::on_category_pick(&txn, &all.support_agent, ticket).await?;
	}
	let picked = unowned && ticket.assignment == Some(SupportAssignment::Agent);
	txn.commit().await?;

	let runtime = &state.support_runtime;
	runtime.stream().wake();
	choices::delete_dropped(&state, &settled.dropped_keys).await;
	runtime.staff_events().ticket_updated(&ticket);
	if picked {
		runtime.agent_events().wake(&ticket, "category_pick");
	} else if routing_changed {
		fanout::release_if_off(&state, ticket.id).await;
		if let Some(fresh) = tickets::by_id(&state.database, ticket.id).await? {
			ticket = fresh;
		}
	}
	if ticket.assignment == Some(SupportAssignment::Assigned)
		&& ticket.assignee_id != assignee_before
		&& let Some(assignee) = ticket.assignee_id
		&& assignee != me
	{
		push::notify(&state, assignee, PushKind::Assigned, &ticket);
	}
	runtime
		.staff_events()
		.messages(&ticket, released.iter().chain(&lines));
	runtime.staff_events().settled(&settled);
	rules::spawn_for_settled(&state, &settled);
	rules::spawn_for_rows(&state, ticket.id, &released);
	if let Some(user) = &user {
		let mut rows = released;
		rows.extend(lines);
		announce_messages(&state, user, &ticket, rows).await;
		announce_ticket(&state, user, &ticket).await;
		announce_settled(&state, user, &settled).await;
	}
	let summary = summaries(
		&state.database,
		slice::from_ref(&ticket),
		&state.settings.get().support_agent
	)
	.await?
	.pop()
	.ok_or_else(|| SupportError::internal("ticket summary missing"))?;
	Ok(Json(summary))
}

#[cfg(test)]
mod tests {
	use entities::sea_orm_active_enums::SupportResolution;

	use super::{
		clean_language,
		like_pattern,
		parse_statuses,
		parse_wait_cursor,
		validate_resolution
	};

	#[test]
	fn third_party_mod_needs_the_mod_name() {
		assert!(validate_resolution(SupportResolution::ThirdPartyMod, None).is_err());
		assert!(
			validate_resolution(SupportResolution::ThirdPartyMod, Some("  ")).is_err()
		);
		assert!(
			validate_resolution(SupportResolution::ThirdPartyMod, Some("Sodium")).is_ok()
		);
		assert!(validate_resolution(SupportResolution::Fixed, None).is_ok());
	}

	#[test]
	fn status_lists_and_search_patterns_parse() {
		assert_eq!(
			parse_statuses("open, on_hold").map(|list| list.len()).ok(),
			Some(2)
		);
		assert!(parse_statuses("waiting").is_err());
		assert_eq!(like_pattern("50%_a\\b"), "%50\\%\\_a\\\\b%");
	}

	#[test]
	fn wait_cursors_round_trip() {
		let parsed = parse_wait_cursor("1765000000123456_42").ok();
		assert_eq!(
			parsed.map(|(at, number)| (at.timestamp_micros(), number)),
			Some((1_765_000_000_123_456, 42))
		);
		assert!(parse_wait_cursor("42").is_err());
		assert!(parse_wait_cursor("soon_42").is_err());
	}

	#[test]
	fn staff_languages_are_stored_as_primary_subtags() {
		assert_eq!(
			clean_language(Some(" es-ES ".to_owned())).ok(),
			Some(Some("es".to_owned()))
		);
		assert_eq!(clean_language(Some(String::new())).ok(), Some(None));
		assert_eq!(clean_language(None).ok(), Some(None));
		assert!(clean_language(Some("spanish".to_owned())).is_err());
	}
}
