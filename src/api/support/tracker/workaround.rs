use std::collections::HashMap;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::{DateTime, FixedOffset};
use entities::sea_orm_active_enums::SupportTicketStatus;
use schemars::JsonSchema;
use sea_orm::{
	ConnectionTrait,
	DbBackend,
	DbErr,
	FromQueryResult,
	Statement,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::{
	access::{Viewer, WRITE_ANY},
	routes::{IssueDetail, IssuePath, detail_of, visible_row},
	send::{CLOSED, GONE, INCIDENT, TicketResult, TicketStatus, counts, linked_open},
	store::write_event
};
use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		copy,
		events,
		guardrails::{self, Problem},
		releases::{self, after_deliver, deliver},
		staff::{access::StaffGate, views::user_names}
	}
};

type WriteGate = StaffGate<WRITE_ANY>;
type ApproveGate = StaffGate<{ perm::MANAGE_SUPPORT }>;
type ClearGate =
	StaffGate<{ perm::MANAGE_ISSUES | perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;

const MAX_CHARS: usize = 300;
const ALREADY_SENT: &str = "already_sent";
const NOT_DELIVERED: &str = "not_delivered";
const TICKET_EVENT: &str = "workaround";

const ROW_SQL: &str = "SELECT text, draft_text, draft_revision, written_by, written_at, \
                       approved_by, approved_at, sent_at, sent_by FROM \
                       issue_workarounds WHERE issue_id = $1";
const APPROVED_SQL: &str = "SELECT w.text FROM issue_workarounds w JOIN github_issues g \
                            ON g.id = w.issue_id WHERE g.support_issue_id = $1 AND \
                            w.text IS NOT NULL";
const APPROVED_ON_SQL: &str =
	"SELECT text FROM issue_workarounds WHERE issue_id = $1 AND text IS NOT NULL";
const APPROVED_BY_NUMBER_SQL: &str =
	"SELECT g.number, w.text FROM issue_workarounds w JOIN github_issues g ON g.id = \
	 w.issue_id JOIN github_repos r ON r.id = g.repo_id WHERE lower(r.full_name) = \
	 lower($1) AND g.number = ANY($2) AND r.removed_at IS NULL AND w.text IS NOT NULL";
const SAVE_SQL: &str = "INSERT INTO issue_workarounds (issue_id, draft_text, \
                        draft_revision, written_by, written_at, updated_at) VALUES ($1, \
                        $2, 1, $3, now(), now()) ON CONFLICT (issue_id) DO UPDATE SET \
                        draft_text = EXCLUDED.draft_text, draft_revision = \
                        issue_workarounds.draft_revision + 1, written_by = \
                        EXCLUDED.written_by, written_at = now(), updated_at = now()";
const APPROVE_SQL: &str = "UPDATE issue_workarounds SET text = draft_text, draft_text = \
                           NULL, approved_by = $2, approved_at = now(), updated_at = \
                           now() WHERE issue_id = $1 AND draft_text IS NOT NULL AND \
                           written_by IS DISTINCT FROM $2 AND draft_revision = $3";
const CLEAR_SQL: &str = "UPDATE issue_workarounds SET text = NULL, draft_text = NULL, \
                         approved_by = NULL, approved_at = NULL, sent_at = NULL, sent_by \
                         = NULL, updated_at = now() WHERE issue_id = $1 AND (text IS NOT \
                         NULL OR draft_text IS NOT NULL)";
const CLAIM_SQL: &str = "UPDATE issue_workarounds SET sent_at = now(), sent_by = $2, \
                         updated_at = now() WHERE issue_id = $1 AND text IS NOT NULL \
                         AND approved_at IS NOT NULL RETURNING text, approved_at";
const OWED_SQL: &str = "SELECT 1 AS owed FROM github_issues g JOIN support_ticket_issues \
                        l ON l.issue_id = g.support_issue_id JOIN support_tickets k ON \
                        k.id = l.ticket_id WHERE g.id = $1 AND k.status <> 'closed' AND \
                        k.incident_id IS NULL AND NOT EXISTS (SELECT 1 FROM \
                        issue_workaround_sends s WHERE s.issue_id = g.id AND s.ticket_id \
                        = k.id AND s.approved_at = $2) LIMIT 1";
const MARK_SENT_SQL: &str = "INSERT INTO issue_workaround_sends (issue_id, ticket_id, \
                             approved_at, sent_at) VALUES ($1, $2, $3, now()) ON \
                             CONFLICT DO NOTHING";
const UNMARK_SENT_SQL: &str = "DELETE FROM issue_workaround_sends WHERE issue_id = $1 AND \
                               ticket_id = $2 AND approved_at = $3";

#[derive(Debug, FromQueryResult)]
struct WorkaroundRow {
	text: Option<String>,
	draft_text: Option<String>,
	draft_revision: i32,
	written_by: Option<i32>,
	written_at: DateTime<FixedOffset>,
	approved_by: Option<i32>,
	approved_at: Option<DateTime<FixedOffset>>,
	sent_at: Option<DateTime<FixedOffset>>,
	sent_by: Option<i32>
}

#[derive(Debug, FromQueryResult)]
struct ApprovedRow {
	text: Option<String>
}

#[derive(Debug, FromQueryResult)]
struct NumberedRow {
	number: i32,
	text: String
}

#[derive(Debug, FromQueryResult)]
struct ClaimedRow {
	text: String,
	approved_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct KnownWorkaround {
	approved_text: Option<String>,
	draft_text: Option<String>,
	revision: i32,
	waiting_for_approval: bool,
	written_by: Option<i32>,
	written_by_name: Option<String>,
	written_at: DateTime<FixedOffset>,
	approved_by_name: Option<String>,
	approved_at: Option<DateTime<FixedOffset>>,
	sent_at: Option<DateTime<FixedOffset>>,
	sent_by_name: Option<String>,
	sent_this_version: bool
}

async fn row_of(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<Option<WorkaroundRow>, DbErr> {
	WorkaroundRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		ROW_SQL,
		[issue_id.into()]
	))
	.one(db)
	.await
}

async fn sent_this_version(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	row: &WorkaroundRow
) -> Result<bool, DbErr> {
	let Some(approved) = row.approved_at else {
		return Ok(false);
	};
	if row.sent_at.is_none_or(|sent| sent < approved) {
		return Ok(false);
	}
	let owed = db
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			OWED_SQL,
			[issue_id.into(), approved.into()]
		))
		.await?
		.is_some();
	Ok(!owed)
}

pub(super) async fn known_workaround(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<Option<KnownWorkaround>, DbErr> {
	let Some(row) = row_of(db, issue_id)
		.await?
		.filter(|row| row.text.is_some() || row.draft_text.is_some())
	else {
		return Ok(None);
	};
	let names = user_names(
		db,
		[row.written_by, row.approved_by, row.sent_by]
			.into_iter()
			.flatten()
	)
	.await?;
	let name = |id: Option<i32>| id.and_then(|id| names.get(&id).cloned());
	Ok(Some(KnownWorkaround {
		waiting_for_approval: row.draft_text.is_some(),
		sent_this_version: sent_this_version(db, issue_id, &row).await?,
		written_by_name: name(row.written_by),
		approved_by_name: name(row.approved_by),
		sent_by_name: name(row.sent_by),
		approved_text: row.text,
		draft_text: row.draft_text,
		revision: row.draft_revision,
		written_by: row.written_by,
		written_at: row.written_at,
		approved_at: row.approved_at,
		sent_at: row.sent_at
	}))
}

pub(in crate::api) async fn approved_for(
	db: &impl ConnectionTrait,
	support_issue_id: Uuid
) -> Result<Option<String>, DbErr> {
	Ok(
		ApprovedRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			APPROVED_SQL,
			[support_issue_id.into()]
		))
		.one(db)
		.await?
		.and_then(|row| row.text)
	)
}

pub(in crate::api) async fn approved_on(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<Option<String>, DbErr> {
	Ok(
		ApprovedRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			APPROVED_ON_SQL,
			[issue_id.into()]
		))
		.one(db)
		.await?
		.and_then(|row| row.text)
	)
}

pub(in crate::api) async fn approved_by_number(
	db: &impl ConnectionTrait,
	repo: &str,
	numbers: Vec<i32>
) -> Result<HashMap<i32, String>, DbErr> {
	if numbers.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(
		NumberedRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			APPROVED_BY_NUMBER_SQL,
			[repo.into(), numbers.into()]
		))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.number, row.text))
		.collect()
	)
}

fn failed(check: &str, message: &str) -> SupportError {
	SupportError::unprocessable(
		"guardrail",
		format!("Failed the {check} check. {message}")
	)
}

fn check_text(state: &ApiState, text: &str) -> SupportResult<()> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	if let Err(problem) = guardrails::check_agent_text(text, agent) {
		return Err(match problem {
			Problem::Mention => failed(
				"mentions",
				"A workaround can't ping anyone or link a Discord invite."
			),
			Problem::Secret => failed(
				"secrets",
				"A workaround can't ask players for passwords or other private details."
			),
			Problem::Money => failed("money", "A workaround can't talk about payments."),
			Problem::Unchecked => failed(
				"guardrail",
				"The checks couldn't run, so it wasn't saved. Try again."
			)
		});
	}
	let Some(links) = guardrails::links(text) else {
		return Err(failed(
			"guardrail",
			"The checks couldn't run, so it wasn't saved. Try again."
		));
	};
	let allowed = links.iter().all(|link| {
		guardrails::target(link)
			.is_some_and(|target| guardrails::allowed(&target, &agent.link_allowlist))
	});
	if allowed {
		Ok(())
	} else {
		Err(failed(
			"links",
			"Only links on the allowlist can go in a workaround."
		))
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct WorkaroundBody {
	text: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ApproveBody {
	revision: i32
}

pub(super) fn set_doc(op: TransformOperation) -> TransformOperation {
	op.id("setIssueWorkaround")
		.summary("Write a known workaround for an issue")
		.description(
			"Saves `text` (plain text, at most 300 characters) as a draft. Players only \
			 get it once someone with `MANAGE_SUPPORT` other than the writer approves \
			 it; an approved workaround keeps going out until the new draft is \
			 approved. Links must be on the agent's link allowlist, and the text must \
			 pass the reply guardrails: `422 guardrail` names the failed check. Needs \
			 `MANAGE_ISSUES`, or `SUPPORT_DEV` as a maintainer of the issue's project. \
			 Answers with the issue; the drawer reads `known_workaround`."
		)
		.tag("issues")
}

pub(super) async fn set(
	State(state): State<ApiState>,
	StaffGate(staff): WriteGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<WorkaroundBody>
) -> SupportResult<Json<IssueDetail>> {
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	let row = visible_row(&state, &viewer, path.id).await?;
	if !viewer.can_manage(row.project_id) {
		return Err(SupportError::Forbidden(
			"Only maintainers of this issue's project or MANAGE_ISSUES holders can \
			 write its workaround"
		));
	}
	let text = body.text.trim();
	if text.is_empty() {
		return Err(SupportError::invalid(
			"Write the workaround first, or clear it instead"
		));
	}
	if text.chars().count() > MAX_CHARS {
		return Err(SupportError::unprocessable(
			"too_long",
			"Keep the workaround to 300 characters"
		));
	}
	check_text(&state, text)?;
	let current = row_of(db, path.id).await?;
	let unchanged = current.as_ref().is_some_and(|current| {
		current.draft_text.as_deref() == Some(text)
			|| (current.draft_text.is_none() && current.text.as_deref() == Some(text))
	});
	if !unchanged {
		db.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			SAVE_SQL,
			[path.id.into(), text.into(), staff.user.id.into()]
		))
		.await?;
		write_event(
			db,
			path.id,
			Some(staff.user.id),
			"workaround_drafted",
			json!({})
		)
		.await?;
		tracing::info!(by = staff.user.id, issue_id = %path.id, "Drafted an issue workaround");
	}
	Ok(Json(detail_of(&state, &viewer, path.id).await?))
}

fn draft_changed() -> SupportError {
	SupportError::conflict(
		"draft_changed",
		"The draft changed since you opened it. Check it and approve again."
	)
}

pub(super) fn approve_doc(op: TransformOperation) -> TransformOperation {
	op.id("approveIssueWorkaround")
		.summary("Approve an issue's draft workaround")
		.description(
			"The draft becomes the text players get: the agent adds it to the bug-filed \
			 reply for new matching tickets. `revision` is the `known_workaround.revision` \
			 of the draft the approver read: `409 draft_changed` when the draft was \
			 edited since. `409 own_workaround` for the person who wrote the draft, \
			 `409 no_draft` when nothing waits for approval. Needs `MANAGE_SUPPORT`."
		)
		.tag("issues")
}

pub(super) async fn approve(
	State(state): State<ApiState>,
	StaffGate(staff): ApproveGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<ApproveBody>
) -> SupportResult<Json<IssueDetail>> {
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	visible_row(&state, &viewer, path.id).await?;
	let current = row_of(db, path.id).await?;
	let Some(current) = current.filter(|current| current.draft_text.is_some()) else {
		return Err(SupportError::conflict(
			"no_draft",
			"There's no workaround waiting for approval"
		));
	};
	if current.draft_revision != body.revision {
		return Err(draft_changed());
	}
	if current.written_by == Some(staff.user.id) {
		return Err(SupportError::conflict(
			"own_workaround",
			"Someone else has to approve a workaround you wrote"
		));
	}
	let approved = db
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			APPROVE_SQL,
			[path.id.into(), staff.user.id.into(), body.revision.into()]
		))
		.await?
		.rows_affected()
		> 0;
	if !approved {
		return Err(draft_changed());
	}
	write_event(
		db,
		path.id,
		Some(staff.user.id),
		"workaround_approved",
		json!({})
	)
	.await?;
	tracing::info!(by = staff.user.id, issue_id = %path.id, "Approved an issue workaround");
	Ok(Json(detail_of(&state, &viewer, path.id).await?))
}

pub(super) fn clear_doc(op: TransformOperation) -> TransformOperation {
	op.id("clearIssueWorkaround")
		.summary("Remove an issue's workaround")
		.description(
			"Removes the approved text and any draft. Needs `MANAGE_ISSUES`, \
			 `MANAGE_SUPPORT`, or `SUPPORT_DEV` as a maintainer of the issue's project."
		)
		.tag("issues")
}

pub(super) async fn clear(
	State(state): State<ApiState>,
	StaffGate(staff): ClearGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<IssueDetail>> {
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	let row = visible_row(&state, &viewer, path.id).await?;
	if !viewer.can_manage(row.project_id) && !staff.holds(perm::MANAGE_SUPPORT) {
		return Err(SupportError::Forbidden(
			"Only maintainers of this issue's project, MANAGE_ISSUES or MANAGE_SUPPORT \
			 holders can remove its workaround"
		));
	}
	let removed = db
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			CLEAR_SQL,
			[path.id.into()]
		))
		.await?
		.rows_affected()
		> 0;
	if removed {
		write_event(
			db,
			path.id,
			Some(staff.user.id),
			"workaround_cleared",
			json!({})
		)
		.await?;
		tracing::info!(by = staff.user.id, issue_id = %path.id, "Removed an issue workaround");
	}
	Ok(Json(detail_of(&state, &viewer, path.id).await?))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct WorkaroundSent {
	sent: usize,
	skipped: usize,
	failed: usize,
	results: Vec<TicketResult>
}

pub(super) fn send_doc(op: TransformOperation) -> TransformOperation {
	op.id("sendIssueWorkaround")
		.summary("Send the approved workaround to the linked tickets")
		.description(
			"Once per approved version and ticket. Every linked ticket that isn't \
			 closed gets an automatic line from the team, through the release-message \
			 path, so resolved tickets get it without reopening. Sending again reaches \
			 only the tickets that didn't get this version, for example after a \
			 failure. Tickets in an incident are \
			 skipped (`incident`), and so is a ticket that already got this version \
			 (`already_sent`). A player who last wrote long ago and has no game \
			 account gets nothing (`not_delivered`), as with release messages. `409 \
			 already_sent` when every ticket already got this version, `409 \
			 no_workaround` \
			 without an approved one. Needs `MANAGE_SUPPORT`."
		)
		.tag("issues")
}

async fn deliver_one(
	state: &ApiState,
	issue_id: Uuid,
	ticket_id: Uuid,
	user_id: i32,
	approved_at: DateTime<FixedOffset>,
	text: &str
) -> SupportResult<Option<&'static str>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let Some(ticket) = releases::lock_ticket(&txn, ticket_id).await? else {
		return Ok(Some(GONE));
	};
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(Some(CLOSED));
	}
	if ticket.incident_id.is_some() {
		return Ok(Some(INCIDENT));
	}
	let fresh = txn
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			MARK_SENT_SQL,
			[issue_id.into(), ticket.id.into(), approved_at.into()]
		))
		.await?
		.rows_affected()
		> 0;
	if !fresh {
		return Ok(Some(ALREADY_SENT));
	}
	let delivered = deliver(
		&txn,
		cipher,
		&settings.support,
		ticket.clone(),
		&copy::known_workaround(text)
	)
	.await?;
	if delivered.message.is_none() {
		txn.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			UNMARK_SENT_SQL,
			[issue_id.into(), ticket.id.into(), approved_at.into()]
		))
		.await?;
	}
	events::write(
		&txn,
		ticket.id,
		Some(user_id),
		TICKET_EVENT,
		json!({
			"action": "sent",
			"tracked_issue_id": issue_id,
			"delivered": delivered.message.is_some()
		})
	)
	.await?;
	txn.commit().await?;
	after_deliver(state, &delivered).await;
	Ok(delivered.message.is_none().then_some(NOT_DELIVERED))
}

pub(super) async fn send(
	State(state): State<ApiState>,
	StaffGate(staff): ApproveGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<WorkaroundSent>> {
	state.support_runtime.cipher()?;
	let db = &state.database;
	let viewer = Viewer::of(db, &staff).await?;
	visible_row(&state, &viewer, path.id).await?;
	let current = row_of(db, path.id).await?;
	let Some(current) = current.filter(|current| current.text.is_some()) else {
		return Err(SupportError::conflict(
			"no_workaround",
			"There's no approved workaround to send"
		));
	};
	if sent_this_version(db, path.id, &current).await? {
		return Err(SupportError::conflict(
			ALREADY_SENT,
			"This version of the workaround already went to the linked tickets"
		));
	}
	let Some(claimed) = ClaimedRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		CLAIM_SQL,
		[path.id.into(), staff.user.id.into()]
	))
	.one(db)
	.await?
	else {
		return Err(SupportError::conflict(
			ALREADY_SENT,
			"This version of the workaround already went to the linked tickets"
		));
	};
	let mut results = Vec::new();
	for linked in linked_open(db, &staff, path.id).await? {
		let ticket = linked.ticket;
		let result = match deliver_one(
			&state,
			path.id,
			ticket.id,
			staff.user.id,
			claimed.approved_at,
			&claimed.text
		)
		.await
		{
			Ok(None) => TicketResult::of(&ticket, TicketStatus::Sent, None),
			Ok(Some(reason)) =>
				TicketResult::of(&ticket, TicketStatus::Skipped, Some(reason)),
			Err(error) => {
				tracing::warn!(%error, ticket_id = %ticket.id, "couldn't send a workaround to a linked ticket");
				TicketResult::of(&ticket, TicketStatus::Failed, Some("error"))
			}
		};
		results.push(result);
	}
	let (sent, skipped, failed) = counts(&results);
	write_event(
		db,
		path.id,
		Some(staff.user.id),
		"workaround_sent",
		json!({ "sent": sent, "skipped": skipped, "failed": failed })
	)
	.await?;
	tracing::info!(by = staff.user.id, issue_id = %path.id, sent, "Sent an issue workaround to its tickets");
	Ok(Json(WorkaroundSent {
		sent,
		skipped,
		failed,
		results
	}))
}
