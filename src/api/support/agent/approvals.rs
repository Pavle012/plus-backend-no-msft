use std::collections::{BTreeSet, HashMap};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportDraftState,
		SupportLinkApprovalStatus,
		SupportMessageDelivery,
		SupportTicketStatus
	},
	support_link_approvals,
	support_messages,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		settings::Settings,
		support::{
			SupportError,
			SupportResult,
			agent::{
				drafts::{self, Delivered, newer_input},
				fanout,
				handoff::{self, Outcome},
				turns::{data_loss_after_delivery, lock_ticket, turn_at},
				update
			},
			events,
			guardrails,
			held::{self, LINK_APPROVAL},
			history::{self, ReasonQuery},
			persona,
			player::{announce_messages, announce_ticket},
			read_log::{self, Reach},
			staff::{
				access::{ManageGate, StaffGate},
				events::StaffEvent,
				replies::{Reply, SentReply, after_reply, deliver_held},
				views::user_names
			}
		}
	},
	utils::encryption::MessageCipher
};

const SWEEP_LIMIT: u64 = 200;
const LIST_LIMIT: u64 = 200;

type ApprovalReadGate = StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Decision {
	Approve,
	Deny,
	AlwaysAllow
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct DecideApproval {
	decision: Decision
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ApprovalPath {
	id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Decided {
	status: SupportLinkApprovalStatus,
	reply_sent: bool
}

pub(super) fn decide_doc(op: TransformOperation) -> TransformOperation {
	op.id("decideSupportLinkApproval")
		.summary("Approve or deny a link in a held agent reply")
		.description(
			"`approve` lets the link go out, `deny` takes it out of the reply, and \
			 `always_allow` approves it and adds its host to the link allowlist (needs \
			 `ADMINISTRATOR`, refused with `409 shared_host` for shared hosts; \
			 `reason`, at most 500 characters, goes on its settings history row). Once \
			 every link on the reply is answered, the reply goes to the player. `409 \
			 decided` when the request was already answered, expired or cancelled. \
			 Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

enum Released {
	Reply {
		sent: SentReply,
		ticket: support_tickets::Model,
		lines: Vec<support_messages::Model>,
		moved: bool,
		handed: Option<Outcome>
	},
	Draft(Box<Delivered>)
}

async fn release(
	state: &ApiState,
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket: support_tickets::Model,
	message_id: i64,
	actor: Option<i32>
) -> SupportResult<Option<Released>> {
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(None);
	}
	let Some(message) = SupportMessages::find_by_id(message_id)
		.lock_exclusive()
		.one(db)
		.await?
		.filter(|message| {
			message.delivery == SupportMessageDelivery::Held && message.deleted_at.is_none()
		})
	else {
		return Ok(None);
	};
	let approvals = SupportLinkApprovals::find()
		.filter(support_link_approvals::Column::MessageId.eq(message.id))
		.all(db)
		.await?;
	if approvals
		.iter()
		.any(|approval| approval.status == SupportLinkApprovalStatus::Open)
	{
		return Ok(None);
	}
	let mut content = cipher
		.decrypt(&message.content)
		.map_err(|_| SupportError::internal("couldn't read the held reply"))?;
	for approval in &approvals {
		if matches!(
			approval.status,
			SupportLinkApprovalStatus::Denied | SupportLinkApprovalStatus::Expired
		) {
			content = guardrails::without_link(&content, &approval.url);
		}
	}
	let content = content.trim().to_owned();
	if message.draft_state == Some(SupportDraftState::Pending) {
		if ticket.assignment != Some(SupportAssignment::Agent)
			|| newer_input(db, cipher, ticket.id, message.created_at).await?
		{
			held::drop_held(db, ticket.id, "draft_stale").await?;
			return Ok(None);
		}
		let delivered =
			drafts::deliver(state, db, settings, ticket, message, &content, actor)
				.await?;
		return Ok(Some(Released::Draft(Box::new(delivered))));
	}
	let turn_id = turn_at(db, ticket.id, message.created_at).await?;
	let queued: Vec<update::Fields> = message
		.draft_actions
		.as_ref()
		.and_then(|value| value.get("actions"))
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter(|action| action.get("kind").and_then(Value::as_str) == Some(update::ACTION))
		.filter_map(|action| action.get("fields").cloned())
		.filter_map(|fields| serde_json::from_value(fields).ok())
		.collect();
	let mut active: support_messages::ActiveModel = message.clone().into();
	active.draft_actions = Set(None);
	active.content = Set(cipher.encrypt(&content));
	active.delivery = Set(SupportMessageDelivery::Sent);
	active.created_at = Set(Utc::now().fixed_offset());
	let message = active.update(db).await?;
	let split_lines =
		persona::splits_lines(&settings.support_agent, persona::name(&ticket));
	let sent = deliver_held(db, cipher, ticket, message.clone(), Reply {
		author_kind: SupportAuthorKind::Agent,
		author_user_id: None,
		card: None,
		content: &content,
		macro_id: message.macro_id,
		article_id: None,
		agent_run_id: message.agent_run_id,
		keep_status: false,
		offers_fix: message.offers_fix,
		files_ask: None,
		split_lines
	})
	.await?;
	let mut ticket = sent.ticket.clone();
	let mut lines = Vec::new();
	for fields in queued {
		if drafts::passed_on(&sent.ticket, &ticket) {
			break;
		}
		let applied = update::apply_queued(
			db,
			cipher,
			settings,
			ticket,
			fields,
			message.agent_run_id
		)
		.await?;
		ticket = applied.ticket;
		lines.extend(applied.lines);
	}
	let moved = ticket.category != sent.ticket.category
		|| ticket.project_ids != sent.ticket.project_ids;
	let handed = data_loss_after_delivery(db, cipher, ticket.clone(), turn_id).await?;
	if let Some(outcome) = &handed {
		ticket = outcome.ticket().clone();
	}
	Ok(Some(Released::Reply {
		sent,
		ticket,
		lines,
		moved,
		handed
	}))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ListStatus {
	Open,
	Decided
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ApprovalsQuery {
	status: Option<ListStatus>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ApprovalView {
	id: Uuid,
	ticket_id: Uuid,
	ticket_number: Option<i64>,
	message_id: i64,
	url: String,
	host: String,
	link_text: Option<String>,
	text_names_other_site: bool,
	shared_host: bool,
	held_reply: Option<String>,
	status: SupportLinkApprovalStatus,
	always_allow: bool,
	decided_by: Option<i32>,
	created_at: DateTime<FixedOffset>,
	expires_at: DateTime<FixedOffset>,
	decided_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Approvals {
	items: Vec<ApprovalView>,
	total: usize
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportLinkApprovals")
		.summary("Links waiting for approval")
		.description(
			"`status=open` (the default) lists the requests still waiting and not \
			 expired, oldest first; `status=decided` lists the last 200 answered, \
			 expired or cancelled ones, newest first. Each row has the ticket number, \
			 the link's text from the reply (`link_text`, `null` for a bare link), \
			 `text_names_other_site` when that text names a different site than the \
			 link goes to, `shared_host` when the host is on \
			 `support_agent.shared_hosts` (so it can't be always allowed) and the held \
			 reply as it stands. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ApprovalReadGate,
	Query(query): Query<ApprovalsQuery>
) -> SupportResult<Json<Approvals>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let db = &state.database;
	let now = Utc::now().fixed_offset();
	let rows = match query.status.unwrap_or(ListStatus::Open) {
		ListStatus::Open =>
			SupportLinkApprovals::find()
				.filter(
					support_link_approvals::Column::Status
						.eq(SupportLinkApprovalStatus::Open)
				)
				.filter(support_link_approvals::Column::ExpiresAt.gt(now))
				.order_by_asc(support_link_approvals::Column::CreatedAt)
				.limit(LIST_LIMIT)
				.all(db)
				.await?,
		ListStatus::Decided =>
			SupportLinkApprovals::find()
				.filter(
					Condition::any()
						.add(
							support_link_approvals::Column::Status
								.ne(SupportLinkApprovalStatus::Open)
						)
						.add(support_link_approvals::Column::ExpiresAt.lte(now))
				)
				.order_by_desc(support_link_approvals::Column::CreatedAt)
				.limit(LIST_LIMIT)
				.all(db)
				.await?,
	};
	let ticket_ids: Vec<Uuid> = rows.iter().map(|row| row.ticket_id).collect();
	let numbers: HashMap<Uuid, i64> = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(ticket_ids.clone()))
		.all(db)
		.await?
		.into_iter()
		.map(|ticket| (ticket.id, ticket.number))
		.collect();
	let message_ids: Vec<i64> = rows.iter().map(|row| row.message_id).collect();
	let mut replies: HashMap<i64, String> = HashMap::new();
	for message in SupportMessages::find()
		.filter(support_messages::Column::Id.is_in(message_ids))
		.all(db)
		.await?
	{
		if message.deleted_at.is_none() {
			replies.insert(message.id, cipher.decrypt(&message.content)?);
		}
	}
	let items: Vec<ApprovalView> = rows
		.into_iter()
		.map(|row| {
			let held_reply = replies.get(&row.message_id).cloned();
			let link_text = held_reply
				.as_deref()
				.and_then(|reply| guardrails::link_text(reply, &row.url));
			ApprovalView {
				text_names_other_site: link_text
					.as_deref()
					.is_some_and(|label| guardrails::names_other_site(label, &row.host)),
				shared_host: guardrails::shared(
					&row.host,
					&settings.support_agent.shared_hosts
				),
				ticket_number: numbers.get(&row.ticket_id).copied(),
				link_text,
				held_reply,
				id: row.id,
				ticket_id: row.ticket_id,
				message_id: row.message_id,
				url: row.url,
				host: row.host,
				status: row.status,
				always_allow: row.always_allow,
				decided_by: row.decided_by,
				created_at: row.created_at,
				expires_at: row.expires_at,
				decided_at: row.decided_at
			}
		})
		.collect();
	read_log::panel_read(
		db,
		&staff,
		"GET /admin/support/link-approvals",
		Reach::Many,
		ticket_ids
	)
	.await;
	Ok(Json(Approvals {
		total: items.len(),
		items
	}))
}

fn decided() -> SupportError {
	SupportError::conflict("decided", "This link request was already answered")
}

pub(super) async fn decide(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<ApprovalPath>,
	Query(query): Query<ReasonQuery>,
	Json(body): Json<DecideApproval>
) -> SupportResult<Json<Decided>> {
	let reason = query.cleaned()?;
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	if body.decision == Decision::AlwaysAllow && !staff.holds(perm::ADMINISTRATOR) {
		return Err(SupportError::Forbidden(
			"Only administrators can always allow a site"
		));
	}
	let peek = SupportLinkApprovals::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	if body.decision == Decision::AlwaysAllow
		&& guardrails::shared(&peek.host, &settings.support_agent.shared_hosts)
	{
		return Err(SupportError::conflict(
			"shared_host",
			"Anyone can post on this site, so approve its links one at a time"
		));
	}
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, peek.ticket_id).await?;
	let approval = SupportLinkApprovals::find_by_id(path.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	let now = Utc::now().fixed_offset();
	if approval.status != SupportLinkApprovalStatus::Open || approval.expires_at <= now {
		let by = match approval.decided_by {
			Some(id) => user_names(&txn, [id]).await?.remove(&id),
			None => None
		};
		return Err(match by {
			Some(name) =>
				SupportError::conflict("decided", format!("Already answered by {name}")),
			None => decided()
		});
	}
	let status = match body.decision {
		Decision::Deny => SupportLinkApprovalStatus::Denied,
		Decision::Approve | Decision::AlwaysAllow => SupportLinkApprovalStatus::Approved
	};
	let mut active: support_link_approvals::ActiveModel = approval.clone().into();
	active.status = Set(status);
	active.decided_by = Set(Some(staff.user.id));
	active.decided_at = Set(Some(now));
	active.always_allow = Set(body.decision == Decision::AlwaysAllow);
	active.update(&txn).await?;
	events::write(
		&txn,
		ticket.id,
		Some(staff.user.id),
		LINK_APPROVAL,
		json!({ "action": "decided", "approval_id": approval.id, "decision": body.decision, "host": approval.host })
	)
	.await?;
	let number = ticket.number;
	let sent = release(
		&state,
		&txn,
		cipher,
		&settings,
		ticket,
		approval.message_id,
		Some(staff.user.id)
	)
	.await?;
	txn.commit().await?;
	if body.decision == Decision::AlwaysAllow {
		allow_host(&state, &approval, number, staff.user.id, reason).await;
	}
	let reply_sent = sent.is_some();
	finish(&state, approval.ticket_id, sent).await;
	Ok(Json(Decided { status, reply_sent }))
}

async fn allow_host(
	state: &ApiState,
	approval: &support_link_approvals::Model,
	number: i64,
	actor: i32,
	reason: Option<String>
) {
	let host = approval.host.as_str();
	let current = state.settings.get();
	let mut list = current.support_agent.link_allowlist.clone();
	if list
		.iter()
		.any(|entry| entry.trim().eq_ignore_ascii_case(host))
	{
		return;
	}
	list.push(host.to_owned());
	match state
		.settings
		.update(json!({ "support_agent": { "link_allowlist": list } }))
	{
		Ok((before, after)) => {
			history::record_or_log(
				state,
				&before,
				&after,
				Some(actor),
				history::with_reason(
					json!({
						"via": "always_allow",
						"approval_id": approval.id,
						"ticket_id": approval.ticket_id,
						"ticket_number": number,
					}),
					reason
				)
			)
			.await;
		}
		Err(error) =>
			tracing::warn!(%error, host, "couldn't add a host to the link allowlist"),
	}
}

async fn finish(state: &ApiState, ticket_id: Uuid, released: Option<Released>) {
	state.support_runtime.staff_events().publish(StaffEvent {
		name: LINK_APPROVAL,
		ticket_id,
		appeal: false,
		data: json!({ "action": "decided", "reply_sent": released.is_some() })
	});
	match released {
		Some(Released::Reply {
			sent,
			ticket,
			lines,
			moved,
			handed
		}) => {
			after_reply(state, &sent).await;
			let staff = state.support_runtime.staff_events();
			staff.ticket_updated(&ticket);
			staff.messages(&ticket, lines.iter());
			if !lines.is_empty()
				&& let Some(user) = &sent.user
			{
				announce_messages(state, user, &ticket, lines).await;
				announce_ticket(state, user, &ticket).await;
			}
			if let Some(outcome) = &handed {
				handoff::after(state, outcome).await;
			}
			if moved {
				fanout::release_if_off(state, ticket.id).await;
			}
		}
		Some(Released::Draft(delivered)) =>
			drafts::after_delivered(state, *delivered).await,
		None => {}
	}
}

pub(in crate::api) async fn expire(state: &ApiState) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let now = Utc::now().fixed_offset();
	let due: Vec<(Uuid, i64)> = SupportLinkApprovals::find()
		.select_only()
		.column(support_link_approvals::Column::TicketId)
		.column(support_link_approvals::Column::MessageId)
		.filter(
			support_link_approvals::Column::Status.eq(SupportLinkApprovalStatus::Open)
		)
		.filter(support_link_approvals::Column::ExpiresAt.lte(now))
		.limit(SWEEP_LIMIT)
		.into_tuple()
		.all(&state.database)
		.await?;
	let messages: BTreeSet<(Uuid, i64)> = due.into_iter().collect();
	let mut any = false;
	for (ticket_id, message_id) in messages {
		match expire_one(state, cipher, &settings, ticket_id, message_id, now).await {
			Ok(sent) => any |= sent,
			Err(error) => {
				tracing::warn!(
					%ticket_id,
					message_id,
					%error,
					"a link approval expiry failed"
				);
			}
		}
	}
	Ok(any)
}

async fn expire_one(
	state: &ApiState,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket_id: Uuid,
	message_id: i64,
	now: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, ticket_id).await?;
	let expired = SupportLinkApprovals::update_many()
		.col_expr(
			support_link_approvals::Column::Status,
			Expr::cust("'expired'::support_link_approval_status")
		)
		.col_expr(
			support_link_approvals::Column::DecidedAt,
			Expr::value(Some(now))
		)
		.filter(support_link_approvals::Column::MessageId.eq(message_id))
		.filter(
			support_link_approvals::Column::Status.eq(SupportLinkApprovalStatus::Open)
		)
		.filter(support_link_approvals::Column::ExpiresAt.lte(now))
		.exec(&txn)
		.await?
		.rows_affected;
	if expired == 0 {
		return Ok(false);
	}
	events::write(
		&txn,
		ticket.id,
		None,
		LINK_APPROVAL,
		json!({ "action": "expired", "message_id": message_id, "count": expired })
	)
	.await?;
	let sent = release(state, &txn, cipher, settings, ticket, message_id, None).await?;
	txn.commit().await?;
	let released = sent.is_some();
	finish(state, ticket_id, sent).await;
	Ok(released)
}
