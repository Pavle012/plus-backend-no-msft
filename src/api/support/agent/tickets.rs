use std::collections::{HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAttachmentKind,
		SupportAuthorKind,
		SupportChannel,
		SupportDraftState,
		SupportIncidentStatus,
		SupportIssueState,
		SupportMessageDelivery,
		SupportRequestKind,
		SupportRequestStatus,
		SupportResolution,
		SupportTicketStatus
	},
	support_attachments,
	support_issues,
	support_messages,
	support_projects,
	support_release_watches,
	support_requests,
	support_ticket_issues,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbBackend,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Statement,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::{perm, roles_of, union},
		support::{
			SupportError,
			SupportResult,
			agent::{
				AgentCaller,
				AgentTicketPath,
				HistoryPath,
				audit::{AuditFinding, open_finding},
				files,
				handoff::{self, Handoff, Outcome, hand_off},
				require_on,
				tracked::{self, TrackedIssue},
				triage::{self, Triage, triage},
				turns::{data_loss_pending, hold, may_act, not_actionable}
			},
			contacts,
			copy,
			crashes,
			messages::{self, NewMessage},
			persona,
			screening::{Item, Known, Seen, filter, summary_attachment},
			settings::AgentMode,
			staff::views::{open_json, user_names},
			tickets,
			tracker::{approved_workaround, approved_workaround_on, fingerprints}
		}
	},
	utils::encryption::MessageCipher
};

const WORK_LIMIT: usize = 200;
const WORK_PAGE: i64 = 200;
const HISTORY_LIMIT: u64 = 5;
const STAFF_BITS: u64 = perm::VIEW_SUPPORT
	| perm::MANAGE_SUPPORT
	| perm::MANAGE_SUPPORT_RULES
	| perm::ASSIGN_SUPPORT;
const MAX_REASON: usize = 32;
const OTHER_REASON: &str = "other";

const WORK_SQL: &str =
	"SELECT t.id, t.number, t.category, t.project_ids, w.waiting_since, k.woke_at, \
	 k.wake, u.audit_at, t.assignment = 'agent' AS agent_owned, t.solve_check IS NOT \
	 NULL AS checking, (t.solve_check IS NOT NULL AND t.solve_check->>'asked_at' IS \
	 NULL) AS solve_check_unasked FROM support_tickets t LEFT JOIN LATERAL ( SELECT \
	 MIN(m.created_at) AS waiting_since FROM support_messages m WHERE m.ticket_id = \
	 t.id AND m.deleted_at IS NULL AND NOT m.awaiting_choice AND ((m.author_kind = \
	 'contact' AND NOT m.internal) OR (m.to_agent AND t.assignment = 'agent')) AND \
	 m.created_at > COALESCE(( SELECT MAX(a.started_at) FROM support_agent_turns a \
	 WHERE a.ticket_id = t.id AND a.ended_at IS NOT NULL AND a.outcome IS DISTINCT FROM \
	 'error'), '-infinity'::timestamptz) ) w ON true LEFT JOIN LATERAL ( SELECT \
	 MIN(e.created_at) AS woke_at, (ARRAY_AGG(e.data->>'wake' ORDER BY e.id DESC))[1] \
	 AS wake FROM support_events e WHERE e.ticket_id = t.id AND e.data->>'wake' IS NOT \
	 NULL AND e.created_at > COALESCE(( SELECT MAX(a.started_at) FROM \
	 support_agent_turns a WHERE a.ticket_id = t.id AND a.ended_at IS NOT NULL AND \
	 a.outcome IS DISTINCT FROM 'error'), '-infinity'::timestamptz) ) k ON true LEFT \
	 JOIN LATERAL ( SELECT MIN(e.created_at) AS audit_at FROM support_events e WHERE \
	 e.ticket_id = t.id AND e.kind = 'audit' AND e.created_at > COALESCE(( SELECT \
	 MAX(a.started_at) FROM support_agent_turns a WHERE a.ticket_id = t.id AND \
	 a.ended_at IS NOT NULL AND a.outcome IS DISTINCT FROM 'error'), \
	 '-infinity'::timestamptz) ) u ON true WHERE t.status <> 'closed' AND \
	 t.greeting_hold_at IS NULL AND ((t.assignment = 'agent' AND (t.agent_paused_until \
	 IS NULL OR t.agent_paused_until <= now())) OR t.solve_check IS NOT NULL OR \
	 t.info_gathering_since IS NOT NULL) AND (w.waiting_since IS NOT NULL OR \
	 (t.solve_check IS NOT NULL AND t.solve_check->>'asked_at' IS NULL) OR \
	 (t.assignment = 'agent' AND k.woke_at IS NOT NULL) OR (t.assignment = 'agent' AND \
	 u.audit_at IS NOT NULL)) ORDER BY COALESCE(w.waiting_since, k.woke_at, u.audit_at, \
	 t.updated_at) ASC, t.id ASC LIMIT $1 OFFSET $2";

const MATCHING_ISSUE_SQL: &str =
	"SELECT i.id FROM support_tickets t JOIN support_ticket_issues l ON l.ticket_id = \
	 t.id JOIN support_issues i ON i.id = l.issue_id WHERE (t.log_summary -> \
	 'signatures') @> $1::jsonb AND $1::jsonb @> (t.log_summary -> 'signatures') AND \
	 t.id <> $2 AND i.state = 'open' AND i.number IS NOT NULL AND i.gone_at IS NULL AND \
	 ($3::text IS NULL OR t.log_summary ->> 'suspected_mod' IS NULL OR \
	 lower(t.log_summary ->> 'suspected_mod') = lower($3::text)) AND NOT EXISTS (SELECT \
	 1 FROM support_ticket_issues o WHERE o.ticket_id = $2 AND o.issue_id = i.id) AND NOT \
	 EXISTS (SELECT 1 FROM issue_fingerprints f JOIN github_issues g ON g.id = f.issue_id \
	 WHERE g.support_issue_id = i.id AND f.fingerprint = $4::text AND f.removed_at IS NOT \
	 NULL) GROUP BY i.id ORDER BY count(*) DESC, max(l.created_at) DESC LIMIT 1";

#[derive(Debug, FromQueryResult)]
struct WorkRow {
	id: Uuid,
	number: i64,
	category: Option<String>,
	project_ids: Vec<Uuid>,
	waiting_since: Option<DateTime<FixedOffset>>,
	woke_at: Option<DateTime<FixedOffset>>,
	wake: Option<String>,
	audit_at: Option<DateTime<FixedOffset>>,
	agent_owned: bool,
	checking: bool,
	solve_check_unasked: bool
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkReason {
	Message,
	SolveCheck,
	Wake,
	Audit
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct WorkItem {
	ticket_id: Uuid,
	number: i64,
	reason: WorkReason,
	#[serde(skip_serializing_if = "Option::is_none")]
	wake: Option<String>,
	waiting_since: Option<DateTime<FixedOffset>>,
	ready_at: Option<DateTime<FixedOffset>>
}

pub(super) fn work_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentWork")
		.summary("Tickets waiting on the agent")
		.description(
			"Agent-owned tickets with a contact message or whisper no finished turn has \
			 covered, tickets with `solve_check` or `info_gathering_since` set and an \
			 unanswered contact message, tickets whose Solved check hasn't asked its \
			 question yet, agent-owned tickets with a `wake` no finished turn has \
			 covered (`reason: wake`) and agent-owned tickets with an audit finding no \
			 finished turn has covered (`reason: audit`), oldest first. `wake` is the \
			 latest such wake's reason, with the same values as the event stream's \
			 `wake` event. It comes with any `reason`, since a message can wait at the \
			 same time. Plain acknowledgements don't count as waiting, except during a \
			 Solved check. `ready_at` is when the quiet window after the player's last \
			 message ends, or when that message was sent if it already looks complete; \
			 a turn started before it answers `429 quiet_window`. Read it after a \
			 reconnect; the event stream is the normal wake-up."
		)
		.tag("support-agent")
}

pub(super) async fn work(
	State(state): State<ApiState>,
	_caller: AgentCaller
) -> SupportResult<Json<Vec<WorkItem>>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let mut items = Vec::new();
	let mut offset: i64 = 0;
	while items.len() < WORK_LIMIT {
		let rows = WorkRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			WORK_SQL,
			[WORK_PAGE.into(), offset.into()]
		))
		.all(&state.database)
		.await?;
		let last_page = (rows.len() as i64) < WORK_PAGE;
		offset += WORK_PAGE;
		for row in rows {
			if items.len() >= WORK_LIMIT {
				break;
			}
			if agent.effective_mode(row.category.as_deref(), &row.project_ids)
				== AgentMode::Off
			{
				continue;
			}
			let mut waiting_since = row.waiting_since;
			let mut ready_at = None;
			if waiting_since.is_some() {
				let waiting =
					triage::waiting(&state.database, cipher, row.id, row.agent_owned)
						.await?;
				if !waiting.needs_turn && !row.checking {
					waiting_since = None;
				}
				ready_at = waiting.ready_at(agent);
			}
			let reason = match (
				waiting_since,
				row.solve_check_unasked,
				row.woke_at,
				row.audit_at
			) {
				(Some(_), ..) => WorkReason::Message,
				(None, true, ..) => WorkReason::SolveCheck,
				(None, false, Some(_), _) => WorkReason::Wake,
				(None, false, None, Some(_)) => WorkReason::Audit,
				(None, false, None, None) => continue
			};
			items.push(WorkItem {
				ticket_id: row.id,
				number: row.number,
				reason,
				wake: row.wake,
				waiting_since: waiting_since.or(row.woke_at).or(row.audit_at),
				ready_at
			});
		}
		if last_page {
			break;
		}
	}
	Ok(Json(items))
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum AgentOwner {
	Agent,
	Staff,
	None
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentMessage {
	id: i64,
	author_kind: SupportAuthorKind,
	author_name: Option<String>,
	content: String,
	macro_id: Option<Uuid>,
	attachment_ids: Vec<Uuid>,
	created_at: DateTime<FixedOffset>,
	edited: bool,
	maintainer_note: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	triage: Option<Triage>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentAttachment {
	id: Uuid,
	message_id: i64,
	kind: SupportAttachmentKind,
	file_name: String,
	content_type: String,
	gone: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentRequest {
	id: Uuid,
	kind: SupportRequestKind,
	status: SupportRequestStatus,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentIncident {
	id: Uuid,
	title: String,
	status: SupportIncidentStatus,
	public_message: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentIssue {
	repo: String,
	number: Option<i32>,
	state: SupportIssueState
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentMatchingIssue {
	pub(super) issue_id: Option<Uuid>,
	pub(super) repo: String,
	pub(super) number: Option<i32>,
	title: String,
	state: SupportIssueState,
	signatures: Vec<String>,
	fingerprint: Option<String>,
	workaround: Option<String>
}

#[derive(Debug, FromQueryResult)]
struct MatchRow {
	id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentTicketProject {
	id: Uuid,
	slug: String,
	name: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentReleaseWatch {
	id: Uuid,
	project_id: Uuid,
	mod_id: Option<String>,
	version: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentTicketView {
	id: Uuid,
	number: i64,
	source: SupportChannel,
	status: SupportTicketStatus,
	owner: AgentOwner,
	mode: AgentMode,
	persona: Option<String>,
	category: Option<String>,
	project_ids: Vec<Uuid>,
	projects: Vec<AgentTicketProject>,
	linked: bool,
	language: Option<String>,
	priority: i16,
	tags: Vec<String>,
	client_info: Option<Value>,
	log_summary: Option<Value>,
	agent_notes: Option<String>,
	solve_check: Option<Value>,
	info_gathering_since: Option<DateTime<FixedOffset>>,
	escalated_at: Option<DateTime<FixedOffset>>,
	paused_until: Option<DateTime<FixedOffset>>,
	incident: Option<AgentIncident>,
	requests: Vec<AgentRequest>,
	release_watches: Vec<AgentReleaseWatch>,
	issues: Vec<AgentIssue>,
	tracked_issues: Vec<TrackedIssue>,
	matching_issue: Option<AgentMatchingIssue>,
	attachments: Vec<AgentAttachment>,
	messages: Vec<AgentMessage>,
	whispers: Vec<AgentMessage>,
	audit_finding: Option<AuditFinding>,
	handoff_after_reply: Option<String>
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAgentTicket")
		.summary("A ticket as the agent sees it")
		.description(
			"The public conversation, whispers, notes for the agent and the ticket's \
			 state. The player shows by display name only. No Discord IDs, Minecraft \
			 UUID, IPs, orders or other tickets' content. `requests` holds open and \
			 declined requests, with `status` telling them apart. Whisper text isn't \
			 marked as untrusted; GitHub text inside a whisper is. `matching_issue` is \
			 an open issue linked to another ticket whose log summary has exactly the \
			 same matched `signatures` (and the same suspected mod when both name one), \
			 set when the ticket has signatures and no open linked issue yet. A crash \
			 fingerprint in an open issue's fingerprint set, or linked to an open filed \
			 issue and not marked \"not this bug\" there, matches too, with \
			 `fingerprint` set. `issue_id` is null for a GitHub issue support hasn't \
			 filed or linked yet; link it by `repo` and `number`. Its `workaround` is \
			 the issue's staff-approved workaround for the bug-filed reply, or null. \
			 `tracked_issues` lists the separate problems tracked with \
			 `support_agent_issues`, oldest first. `projects` names the ticket's \
			 projects, `linked` says whether the player linked a Minecraft account, and \
			 `release_watches` lists the watches that haven't fired yet, with the ids \
			 `remove_release_watch` takes. `409 \
			 not_agent_owned` when the agent can't act on the ticket, `403` when its \
			 mode is `off`."
		)
		.tag("support-agent")
}

pub(super) async fn matching_issue(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	summary: Option<&Value>,
	repos: &[String]
) -> SupportResult<Option<AgentMatchingIssue>> {
	let Some(summary) = summary else {
		return Ok(None);
	};
	let fingerprint = crashes::of_summary(Some(summary));
	if let Some(fingerprint) = fingerprint
		&& let Some(found) = fingerprints::matching_issue(db, fingerprint, repos).await?
	{
		return Ok(Some(AgentMatchingIssue {
			workaround: approved_workaround_on(db, found.id).await?,
			issue_id: found.support_issue_id,
			repo: found.repo,
			number: Some(found.number),
			title: found.title,
			state: SupportIssueState::Open,
			signatures: Vec::new(),
			fingerprint: Some(fingerprint.to_owned())
		}));
	}
	if let Some(fingerprint) = fingerprint
		&& let Some(issue) = crashes::open_issue(db, fingerprint).await?
		&& issue.number.is_some()
		&& !fingerprints::removed_from(db, issue.id, fingerprint).await?
	{
		return Ok(Some(AgentMatchingIssue {
			workaround: approved_workaround(db, issue.id).await?,
			issue_id: Some(issue.id),
			repo: issue.repo,
			number: issue.number,
			title: issue.title,
			state: issue.state,
			signatures: Vec::new(),
			fingerprint: Some(fingerprint.to_owned())
		}));
	}
	let signatures: Vec<String> = summary
		.get("signatures")
		.and_then(Value::as_array)
		.map(|list| {
			list.iter()
				.filter_map(Value::as_str)
				.map(str::to_owned)
				.collect()
		})
		.unwrap_or_default();
	if signatures.is_empty() {
		return Ok(None);
	}
	let suspected = summary
		.get("suspected_mod")
		.and_then(Value::as_str)
		.map(str::to_owned);
	let Some(row) = MatchRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		MATCHING_ISSUE_SQL,
		[
			json!(signatures).into(),
			ticket_id.into(),
			suspected.into(),
			fingerprint.map(str::to_ascii_lowercase).into()
		]
	))
	.one(db)
	.await?
	else {
		return Ok(None);
	};
	let Some(issue) = SupportIssues::find_by_id(row.id).one(db).await? else {
		return Ok(None);
	};
	Ok(Some(AgentMatchingIssue {
		workaround: approved_workaround(db, issue.id).await?,
		issue_id: Some(issue.id),
		repo: issue.repo,
		number: issue.number,
		title: issue.title,
		state: issue.state,
		signatures,
		fingerprint: None
	}))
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

fn shown_fields(
	known: &Known,
	item: &Item,
	value: Option<Value>,
	list: &[String],
	log: bool
) -> Option<Value> {
	let value = value?;
	let withheld = match known.seen(item, &value.to_string()) {
		Seen::Clean => false,
		Seen::Withheld => true,
		Seen::Unscreened => filter::check_fields(&value, list, log).is_some()
	};
	Some(
		if withheld {
			Value::String(copy::SCREEN_WITHHELD.to_owned())
		} else {
			value
		}
	)
}

async fn maintainer_only(db: &impl ConnectionTrait, user_id: i32) -> SupportResult<bool> {
	let bits = union(&roles_of(db, user_id).await?);
	Ok(bits & perm::ADMINISTRATOR == 0
		&& bits & perm::SUPPORT_DEV != 0
		&& bits & STAFF_BITS == 0)
}

pub(super) fn shown_to_agent(row: &support_messages::Model) -> bool {
	row.deleted_at.is_none()
		&& !row.awaiting_choice
		&& (row.to_agent
			|| (!row.internal
				&& row.delivery == SupportMessageDelivery::Sent
				&& matches!(row.draft_state, None | Some(SupportDraftState::Sent))))
}

pub(super) async fn get(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<AgentTicketPath>
) -> SupportResult<Json<AgentTicketView>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let db = &state.database;
	let ticket = tickets::by_id(db, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let mode = require_on(&settings, &ticket)?;
	let now = Utc::now().fixed_offset();
	if !may_act(&ticket, now) {
		return Err(not_actionable(&ticket, now));
	}
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let rows: Vec<support_messages::Model> = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.order_by_asc(support_messages::Column::Id)
		.all(db)
		.await?
		.into_iter()
		.filter(shown_to_agent)
		.collect();
	let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
	let attachments = if ids.is_empty() {
		Vec::new()
	} else {
		SupportAttachments::find()
			.filter(support_attachments::Column::MessageId.is_in(ids))
			.order_by_asc(support_attachments::Column::CreatedAt)
			.all(db)
			.await?
	};
	let mut files: HashMap<i64, Vec<Uuid>> = HashMap::new();
	for attachment in &attachments {
		files
			.entry(attachment.message_id)
			.or_default()
			.push(attachment.id);
	}
	let names = user_names(
		db,
		rows.iter()
			.filter(|row| row.author_kind == SupportAuthorKind::Staff)
			.filter_map(|row| row.author_user_id)
	)
	.await?;
	let list = &settings.support_agent.screening.jailbreak_list;
	let client_info =
		open_json(cipher, ticket.client_info.clone())?.filter(|info| !info.is_null());
	let log_summary = open_json(cipher, ticket.log_summary.clone())?
		.filter(|summary| !summary.is_null());
	let name_item = Item::display_name(contact.id);
	let info_item = Item::client_info(ticket.id);
	let summary_item = log_summary
		.as_ref()
		.and_then(summary_attachment)
		.map(Item::log_summary);
	let message_items: HashMap<i64, Item> = rows
		.iter()
		.filter(|row| row.author_kind == SupportAuthorKind::Contact)
		.map(|row| (row.id, Item::message(row.id)))
		.collect();
	let file_items: HashMap<Uuid, Item> = attachments
		.iter()
		.map(|attachment| (attachment.id, Item::file_name(attachment.id)))
		.collect();
	let mut items: Vec<&Item> = vec![&name_item, &info_item];
	items.extend(summary_item.as_ref());
	items.extend(message_items.values());
	items.extend(file_items.values());
	let known = Known::load(db, &items).await?;
	let player_name = match known.seen(&name_item, &contact.display_name) {
		Seen::Clean => Some(contact.display_name.clone()),
		Seen::Withheld => Some(copy::SCREEN_WITHHELD.to_owned()),
		Seen::Unscreened => None
	};
	let mut maintainers = HashSet::new();
	for id in rows
		.iter()
		.filter(|row| row.to_agent)
		.filter_map(|row| row.author_user_id)
	{
		if !maintainers.contains(&id) && maintainer_only(db, id).await? {
			maintainers.insert(id);
		}
	}
	let mut messages = Vec::new();
	let mut whispers = Vec::new();
	for row in rows {
		let text = cipher.decrypt(&row.content)?;
		let text = match message_items.get(&row.id) {
			Some(item) => match known.seen(item, &text) {
				Seen::Clean => text,
				Seen::Withheld => copy::SCREEN_WITHHELD_MESSAGE.to_owned(),
				Seen::Unscreened => continue
			},
			None => text
		};
		let author_name = match row.author_kind {
			SupportAuthorKind::Contact => player_name.clone(),
			SupportAuthorKind::Staff =>
				row.author_user_id.and_then(|id| names.get(&id)).cloned(),
			SupportAuthorKind::Agent => Some(persona::name(&ticket).to_owned()),
			_ => None
		};
		let placed = (row.author_kind == SupportAuthorKind::Contact)
			.then(|| triage(&text, files.get(&row.id).map_or(0, Vec::len)));
		let view = AgentMessage {
			id: row.id,
			author_kind: row.author_kind,
			author_name,
			content: if row.to_agent {
				format!(
					"{text}

{}",
					copy::ROOT_CAUSE_LINE
				)
			} else {
				text
			},
			macro_id: row.macro_id,
			attachment_ids: files.remove(&row.id).unwrap_or_default(),
			created_at: row.created_at,
			edited: row.edited_at.is_some(),
			maintainer_note: row.to_agent
				&& row
					.author_user_id
					.is_some_and(|id| maintainers.contains(&id)),
			triage: placed
		};
		if row.to_agent {
			whispers.push(view);
		} else {
			messages.push(view);
		}
	}
	let incident = match ticket.incident_id {
		Some(id) => SupportIncidents::find_by_id(id)
			.one(db)
			.await?
			.map(|incident| AgentIncident {
				id: incident.id,
				title: incident.title,
				status: incident.status,
				public_message: incident.public_message
			}),
		None => None
	};
	let requests = SupportRequests::find()
		.filter(support_requests::Column::TicketId.eq(ticket.id))
		.filter(
			support_requests::Column::Status
				.is_in([SupportRequestStatus::Open, SupportRequestStatus::Declined])
		)
		.order_by_asc(support_requests::Column::CreatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|request| AgentRequest {
			id: request.id,
			kind: request.kind,
			status: request.status,
			created_at: request.created_at
		})
		.collect();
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
		SupportIssues::find()
			.filter(support_issues::Column::Id.is_in(issue_ids))
			.filter(support_issues::Column::GoneAt.is_null())
			.order_by_asc(support_issues::Column::CreatedAt)
			.all(db)
			.await?
			.into_iter()
			.map(|issue| AgentIssue {
				repo: issue.repo,
				number: issue.number,
				state: issue.state
			})
			.collect()
	};
	let matching_issue = if issues
		.iter()
		.any(|issue| issue.state == SupportIssueState::Open)
	{
		None
	} else {
		let repos = state.settings.get().support.github_repos.clone();
		matching_issue(db, ticket.id, log_summary.as_ref(), &repos).await?
	};
	let projects = if ticket.project_ids.is_empty() {
		Vec::new()
	} else {
		SupportProjects::find()
			.filter(support_projects::Column::Id.is_in(ticket.project_ids.clone()))
			.all(db)
			.await?
			.into_iter()
			.map(|project| AgentTicketProject {
				id: project.id,
				slug: project.slug,
				name: project.name
			})
			.collect()
	};
	let release_watches = SupportReleaseWatches::find()
		.filter(support_release_watches::Column::TicketId.eq(ticket.id))
		.filter(support_release_watches::Column::FiredAt.is_null())
		.order_by_asc(support_release_watches::Column::CreatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|watch| AgentReleaseWatch {
			id: watch.id,
			project_id: watch.project_id,
			mod_id: watch.mod_id,
			version: watch.version
		})
		.collect();
	let owner = match ticket.assignment {
		Some(SupportAssignment::Agent) => AgentOwner::Agent,
		Some(_) if ticket.assignee_id.is_some() => AgentOwner::Staff,
		_ => AgentOwner::None
	};
	Ok(Json(AgentTicketView {
		id: ticket.id,
		number: ticket.number,
		source: ticket.source,
		status: ticket.status,
		owner,
		mode,
		persona: Some(persona::name(&ticket).to_owned()),
		category: ticket.category.clone(),
		project_ids: ticket.project_ids.clone(),
		projects,
		linked: contact.user_id.is_some(),
		language: ticket.language.clone(),
		priority: ticket.priority,
		tags: ticket.tags.clone(),
		client_info: shown_fields(&known, &info_item, client_info, list, false),
		log_summary: match summary_item.as_ref() {
			Some(item) => shown_fields(&known, item, log_summary, list, true),
			None => log_summary
				.filter(|summary| filter::check_fields(summary, list, true).is_none())
		},
		agent_notes: open_text(cipher, ticket.agent_notes.clone())?,
		solve_check: ticket.solve_check.clone(),
		info_gathering_since: ticket.info_gathering_since,
		escalated_at: ticket.escalated_at,
		paused_until: ticket.agent_paused_until,
		incident,
		requests,
		release_watches,
		issues,
		tracked_issues: tracked::of_ticket(db, cipher, ticket.id).await?,
		matching_issue,
		attachments: attachments
			.iter()
			.map(|attachment| AgentAttachment {
				id: attachment.id,
				message_id: attachment.message_id,
				kind: attachment.kind,
				file_name: match file_items
					.get(&attachment.id)
					.map(|item| known.seen(item, &attachment.file_name))
				{
					Some(Seen::Clean) => attachment.file_name.clone(),
					_ => copy::SCREEN_WITHHELD.to_owned()
				},
				content_type: files::safe_type(&attachment.content_type),
				gone: attachment.gone_at.is_some()
			})
			.collect(),
		messages,
		whispers,
		audit_finding: open_finding(db, cipher, ticket.id).await?,
		handoff_after_reply: data_loss_pending(db, ticket.id)
			.await?
			.then(|| "data_loss".to_owned())
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentNote {
	turn_id: Uuid,
	content: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct NoteAdded {
	message_id: i64
}

pub(super) fn note_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentNote")
		.summary("Add an internal note")
		.description(
			"An internal note from the agent, never sent to the player. `409 \
			 turn_stale` when the turn no longer holds the ticket, `422 too_long` over \
			 4,000 characters."
		)
		.tag("support-agent")
}

pub(super) fn checked_text(content: &str, max_chars: usize) -> SupportResult<&str> {
	let content = content.trim();
	if content.is_empty() {
		return Err(SupportError::invalid("content can't be empty"));
	}
	if content.chars().count() > max_chars {
		return Err(SupportError::unprocessable(
			"too_long",
			"That text is over 4,000 characters"
		));
	}
	Ok(content)
}

pub(super) async fn note(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentNote>
) -> SupportResult<(StatusCode, Json<NoteAdded>)> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let content = checked_text(&body.content, settings.support.limits.max_message_chars)?;
	let txn = state.database.begin().await?;
	let ticket = hold(&txn, &settings, path.id, body.turn_id).await?;
	let message = messages::insert(&txn, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::Agent),
		content,
		internal: true,
		agent_run_id: Some(caller.run_id),
		..Default::default()
	})
	.await?;
	txn.commit().await?;
	state
		.support_runtime
		.staff_events()
		.message(&ticket, &message);
	Ok((
		StatusCode::CREATED,
		Json(NoteAdded {
			message_id: message.id
		})
	))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentHandoff {
	turn_id: Uuid,
	reason: String,
	summary: String,
	#[serde(default)]
	detail: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct HandedOff {
	note_message_id: i64,
	line_message_id: i64
}

pub(super) fn handoff_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentHandoff")
		.summary("Hand a ticket to a person")
		.description(
			"Ends agent ownership: the ticket goes Up for grabs with the `needs_human` \
			 tag, `summary` is kept as an internal handoff note, and the player gets \
			 the handoff line (a system line when the agent hasn't replied yet). \
			 `reason` is a short snake_case code; any other text is kept as `detail` \
			 with reason `other`. `detail` is an optional plain reason staff see as \
			 the ticket's `handoff_detail`, cut at 500 characters. `409 turn_stale` \
			 when the turn no \
			 longer holds the ticket, `409 gathering_only` during info-gathering, `409 \
			 not_agent_owned` when the agent doesn't own it."
		)
		.tag("support-agent")
}

fn valid_reason(reason: &str) -> bool {
	!reason.is_empty()
		&& reason.len() <= MAX_REASON
		&& reason
			.bytes()
			.all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

pub(super) async fn handoff(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentHandoff>
) -> SupportResult<Json<HandedOff>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let (reason, detail) = if valid_reason(&body.reason) {
		(body.reason.as_str(), handoff::detail(body.detail.as_deref()))
	} else {
		(
			OTHER_REASON,
			handoff::detail(body.detail.as_deref().or(Some(body.reason.as_str())))
		)
	};
	let summary = checked_text(&body.summary, settings.support.limits.max_message_chars)?;
	let txn = state.database.begin().await?;
	let ticket = hold(&txn, &settings, path.id, body.turn_id).await?;
	if ticket.assignment != Some(SupportAssignment::Agent) {
		return Err(if ticket.info_gathering_since.is_some() {
			SupportError::conflict(
				"gathering_only",
				"Only replies, requests and notes are allowed while gathering info"
			)
		} else {
			SupportError::conflict("not_agent_owned", "The agent doesn't own this ticket")
		});
	}
	let outcome = hand_off(&txn, cipher, ticket, Handoff {
		reason,
		note: Some(summary),
		run_id: Some(caller.run_id),
		turn_id: Some(body.turn_id),
		extra: json!({ "by": "agent", "detail": detail })
	})
	.await?;
	txn.commit().await?;
	handoff::after(&state, &outcome).await;
	match outcome {
		Outcome::Handed {
			note: Some(note),
			line,
			..
		} => Ok(Json(HandedOff {
			note_message_id: note.id,
			line_message_id: line.id
		})),
		_ => Err(SupportError::conflict(
			"not_agent_owned",
			"The agent doesn't own this ticket"
		))
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PastTicket {
	number: i64,
	subject: String,
	status: SupportTicketStatus,
	category: Option<String>,
	project_ids: Vec<Uuid>,
	resolution: Option<SupportResolution>,
	created_at: DateTime<FixedOffset>,
	resolved_at: Option<DateTime<FixedOffset>>
}

pub(super) fn history_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentContactHistory")
		.summary("The player's earlier tickets")
		.description(
			"Subject, category, projects, resolution and dates of the contact's last 5 \
			 other tickets, newest first. No message content."
		)
		.tag("support-agent")
}

pub(super) async fn history(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<HistoryPath>
) -> SupportResult<Json<Vec<PastTicket>>> {
	let settings = state.settings.get();
	let db = &state.database;
	let ticket = tickets::by_id(db, path.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	require_on(&settings, &ticket)?;
	let now = Utc::now().fixed_offset();
	if !may_act(&ticket, now) {
		return Err(not_actionable(&ticket, now));
	}
	let list = &settings.support_agent.screening.jailbreak_list;
	let rows = SupportTickets::find()
		.filter(
			Condition::all()
				.add(support_tickets::Column::ContactId.eq(ticket.contact_id))
				.add(support_tickets::Column::Id.ne(ticket.id))
		)
		.order_by_desc(support_tickets::Column::CreatedAt)
		.limit(HISTORY_LIMIT)
		.all(db)
		.await?;
	Ok(Json(
		rows.into_iter()
			.map(|row| PastTicket {
				number: row.number,
				subject: if filter::check(&row.subject, list).is_some() {
					copy::SCREEN_WITHHELD.to_owned()
				} else {
					row.subject
				},
				status: row.status,
				category: row.category,
				project_ids: row.project_ids,
				resolution: row.resolution,
				created_at: row.created_at,
				resolved_at: row.resolved_at
			})
			.collect()
	))
}

#[cfg(test)]
mod tests {
	use super::valid_reason;

	#[test]
	fn handoff_reasons_are_short_codes() {
		assert!(valid_reason("agent_error"));
		assert!(!valid_reason(""));
		assert!(!valid_reason("Agent Error"));
		assert!(!valid_reason(&"x".repeat(33)));
	}
}
