use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportDraftState,
		SupportMessageDelivery,
		SupportRequestKind,
		SupportTicketStatus
	},
	support_agent_turns,
	support_attachments,
	support_messages,
	support_requests,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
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
		settings::Settings,
		support::{
			SupportError,
			SupportResult,
			agent::{
				escalate,
				fanout,
				handoff::{self, Outcome},
				issues,
				releases,
				reply::{
					Check,
					announce_approvals,
					check_links,
					fail_guardrail,
					guardrail_failed,
					open_approvals
				},
				requests,
				triage::{Triage, triage},
				turns::{data_loss_after_delivery, live, lock_ticket},
				update
			},
			contacts,
			escalation::{self, Escalated},
			events,
			held,
			incidents::Joined,
			issue_sync,
			persona,
			player::{announce_messages, announce_ticket},
			requests as ticket_requests,
			settings::AgentMode,
			staff::{
				access::{ManageGate, StaffGate},
				replies::{Reply, SentReply, after_reply, deliver_held}
			}
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const EVENT: &str = held::AGENT_DRAFT;

pub(super) enum Act {
	Now,
	Draft(Box<support_messages::Model>)
}

pub(super) fn reply_first() -> SupportError {
	SupportError::conflict(
		"reply_first",
		"In shadow and draft modes, send the reply before the turn's other actions"
	)
}

pub(super) fn draft_mode(mode: AgentMode) -> bool {
	matches!(mode, AgentMode::Shadow | AgentMode::Draft)
}

pub(super) async fn of_turn(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	turn_id: Uuid
) -> Result<Option<support_messages::Model>, DbErr> {
	SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(support_messages::Column::DraftState.eq(SupportDraftState::Pending))
		.filter(Expr::cust_with_values(
			"support_messages.draft_actions->>'turn_id' = $1",
			[turn_id.to_string()]
		))
		.order_by_desc(support_messages::Column::Id)
		.one(db)
		.await
}

pub(super) async fn act(
	db: &impl ConnectionTrait,
	mode: AgentMode,
	turn: &support_agent_turns::Model
) -> SupportResult<Act> {
	if !draft_mode(mode) {
		return Ok(Act::Now);
	}
	of_turn(db, turn.ticket_id, turn.id)
		.await?
		.map(|draft| Act::Draft(Box::new(draft)))
		.ok_or_else(reply_first)
}

pub(super) async fn queue(
	db: &impl ConnectionTrait,
	draft: &support_messages::Model,
	action: Value
) -> Result<(), DbErr> {
	SupportMessages::update_many()
		.col_expr(
			support_messages::Column::DraftActions,
			Expr::cust_with_values(
				"jsonb_set(COALESCE(support_messages.draft_actions, '{}'::jsonb), \
				 '{actions}', COALESCE(support_messages.draft_actions->'actions', \
				 '[]'::jsonb) || jsonb_build_array($1::jsonb))",
				[action]
			)
		)
		.filter(support_messages::Column::Id.eq(draft.id))
		.exec(db)
		.await?;
	Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct DraftPath {
	id: Uuid,
	message_id: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct DraftSent {
	message_id: i64,
	actions_applied: usize,
	delivery: &'static str,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	approval_ids: Vec<Uuid>
}

pub(super) fn send_doc(op: TransformOperation) -> TransformOperation {
	op.id("sendSupportAgentDraft")
		.summary("Send an agent draft to the player")
		.description(
			"Sends a pending agent draft as the agent's reply and applies the actions \
			 that waited with it, skipping any field change that no longer passes the \
			 agent's update checks. The draft goes through the same guardrails as an \
			 agent reply in `send` mode: a failed guardrail keeps it as a note and \
			 hands the ticket off (`409 guardrail`), and a link off the allowlist holds \
			 it for link approval (`delivery: held` with `approval_ids`); the draft and \
			 its actions go out once every link is answered. `409 draft_stale` when the \
			 draft was replaced, dropped or already sent, the agent no longer owns the \
			 ticket, or the player wrote (other than a plain acknowledgement) or a \
			 whisper arrived after it. `409 draft_discarded` when staff deleted the \
			 draft. `409 draft_in_progress` while the agent's turn that wrote it is \
			 still running, since the turn can still add actions to it. `409 \
			 link_approval` while it waits on a link approval. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

fn draft_stale() -> SupportError {
	SupportError::conflict("draft_stale", "This draft can't be sent anymore")
}

pub(super) async fn newer_input(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	since: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let rows = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::CreatedAt.gt(since))
		.filter(
			support_messages::Column::AuthorKind
				.eq(SupportAuthorKind::Contact)
				.or(support_messages::Column::ToAgent.eq(true))
		)
		.all(db)
		.await?;
	for row in rows {
		if row.to_agent || row.internal {
			return Ok(true);
		}
		let attachments = SupportAttachments::find()
			.filter(support_attachments::Column::MessageId.eq(row.id))
			.all(db)
			.await?
			.len();
		let content = cipher.decrypt(&row.content).unwrap_or_default();
		if triage(&content, attachments) != Triage::Ack {
			return Ok(true);
		}
	}
	Ok(false)
}

pub(super) struct Delivered {
	sent: SentReply,
	ticket: support_tickets::Model,
	lines: Vec<support_messages::Model>,
	requested: Vec<support_requests::Model>,
	kicks: Vec<Uuid>,
	fire: Vec<Uuid>,
	joins: Vec<Joined>,
	escalations: Vec<Escalated>,
	handed: Option<Outcome>,
	moved: bool,
	actions: usize
}

pub(super) async fn deliver(
	state: &ApiState,
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket: support_tickets::Model,
	draft: support_messages::Model,
	content: &str,
	actor: Option<i32>
) -> SupportResult<Delivered> {
	let cipher = state.support_runtime.cipher()?;
	let actions = draft
		.draft_actions
		.as_ref()
		.and_then(|value| value.get("actions"))
		.and_then(Value::as_array)
		.cloned()
		.unwrap_or_default();
	let category_before = ticket.category.clone();
	let projects_before = ticket.project_ids.clone();
	let mut active: support_messages::ActiveModel = draft.clone().into();
	active.content = Set(cipher.encrypt(content));
	active.internal = Set(false);
	active.delivery = Set(SupportMessageDelivery::Sent);
	active.draft_state = Set(Some(SupportDraftState::Sent));
	active.created_at = Set(Utc::now().fixed_offset());
	let message = active.update(db).await?;
	let kinds: Vec<SupportRequestKind> = actions
		.iter()
		.filter(|action| {
			action.get("kind").and_then(Value::as_str) == Some(requests::ACTION)
		})
		.filter_map(|action| serde_json::from_value(action.get("kinds")?.clone()).ok())
		.flat_map(|kinds: Vec<SupportRequestKind>| kinds)
		.collect();
	let mut requested = Vec::new();
	let mut files_ask = None;
	if !kinds.is_empty() && ticket.status != SupportTicketStatus::Closed {
		requested = requests::apply(db, &ticket, &kinds, draft.agent_run_id).await?;
		if let Some(contact) = contacts::by_id(db, ticket.contact_id).await? {
			files_ask =
				ticket_requests::discord_ask(state, db, &ticket, &contact, &requested)
					.await?;
		}
	}
	let split_lines =
		persona::splits_lines(&settings.support_agent, persona::name(&ticket));
	let sent = deliver_held(db, cipher, ticket, message, Reply {
		author_kind: SupportAuthorKind::Agent,
		author_user_id: None,
		card: None,
		content,
		macro_id: draft.macro_id,
		article_id: draft.article_id,
		agent_run_id: draft.agent_run_id,
		keep_status: false,
		offers_fix: draft.offers_fix,
		files_ask,
		split_lines
	})
	.await?;
	let mut ticket = sent.ticket.clone();
	let mut lines = Vec::new();
	let mut kicks = Vec::new();
	let mut fire = Vec::new();
	let mut joins = Vec::new();
	let mut escalations = Vec::new();
	for action in &actions {
		if passed_on(&sent.ticket, &ticket) {
			break;
		}
		match action.get("kind").and_then(Value::as_str) {
			Some(update::ACTION) => {
				let Some(fields) = action.get("fields").cloned() else {
					continue;
				};
				let fields: update::Fields = serde_json::from_value(fields)
					.map_err(|_| SupportError::internal("a draft action is broken"))?;
				let applied = update::apply_queued(
					db,
					cipher,
					settings,
					ticket,
					fields,
					draft.agent_run_id
				)
				.await?;
				ticket = applied.ticket;
				lines.extend(applied.lines);
			}
			Some(releases::WATCH_ADD) => kicks.extend(
				releases::queued_watch(db, &ticket, action, draft.agent_run_id).await?
			),
			Some(issues::ACTION) => {
				let (queued, added) = issues::queued(db, ticket, action).await?;
				ticket = queued;
				fire.extend(added);
			}
			Some(releases::WATCH_REMOVE) => {
				releases::queued_unwatch(db, &ticket, action, draft.agent_run_id).await?;
			}
			Some(escalate::ACTION) => {
				if let Some(escalated) = escalate::queued(
					db,
					cipher,
					ticket.clone(),
					action,
					draft.agent_run_id
				)
				.await?
				{
					ticket = escalated.ticket.clone();
					escalations.push(escalated);
				}
			}
			Some(releases::INCIDENT) => {
				if let Some(joined) =
					releases::queued_join(db, cipher, &settings.support, ticket.clone(), action).await?
				{
					ticket = joined.ticket.clone();
					joins.push(joined);
				}
			}
			_ => {}
		}
	}
	events::write(
		db,
		ticket.id,
		actor,
		EVENT,
		json!({ "action": "sent", "message_id": draft.id, "actions": actions.len() })
	)
	.await?;
	let handed =
		data_loss_after_delivery(db, cipher, ticket.clone(), turn_of(&draft)).await?;
	if let Some(outcome) = &handed {
		ticket = outcome.ticket().clone();
	}
	let moved =
		ticket.category != category_before || ticket.project_ids != projects_before;
	Ok(Delivered {
		sent,
		ticket,
		lines,
		requested,
		kicks,
		fire,
		joins,
		escalations,
		handed,
		moved,
		actions: actions.len()
	})
}

/// A queued update can hand the ticket to a person. The actions after it would
/// then change a ticket the agent no longer owns.
pub(super) fn passed_on(
	before: &support_tickets::Model,
	now: &support_tickets::Model
) -> bool {
	before.assignment == Some(SupportAssignment::Agent)
		&& now.assignment != before.assignment
}

pub(super) async fn after_delivered(state: &ApiState, delivered: Delivered) {
	let Delivered {
		sent,
		ticket,
		lines,
		requested,
		kicks,
		fire,
		joins,
		escalations,
		handed,
		moved,
		..
	} = delivered;
	ticket_requests::announce_in_game(state, &ticket, &requested).await;
	after_reply(state, &sent).await;
	releases::after_queued(state, &kicks, &joins).await;
	issue_sync::fire_watches(state, &fire).await;
	for escalated in &escalations {
		escalation::after_escalate(state, escalated);
	}
	state.support_runtime.staff_events().ticket_updated(&ticket);
	state
		.support_runtime
		.staff_events()
		.messages(&ticket, lines.iter());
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

async fn turn_running(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket_id: Uuid,
	turn_id: Option<Uuid>
) -> Result<bool, DbErr> {
	let Some(turn_id) = turn_id else {
		return Ok(false);
	};
	let now = Utc::now().fixed_offset();
	Ok(SupportAgentTurns::find_by_id(turn_id)
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.one(db)
		.await?
		.is_some_and(|turn| live(&turn, now, &settings.support_agent)))
}

fn turn_of(draft: &support_messages::Model) -> Option<Uuid> {
	draft
		.draft_actions
		.as_ref()
		.and_then(|value| value.get("turn_id"))
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok())
}

pub(super) async fn send(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<DraftPath>
) -> SupportResult<Json<DraftSent>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, path.id).await?;
	let draft = SupportMessages::find_by_id(path.message_id)
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if draft.deleted_at.is_some() {
		return Err(SupportError::conflict(
			"draft_discarded",
			"This draft was discarded"
		));
	}
	if draft.author_kind != SupportAuthorKind::Agent
		|| draft.draft_state != Some(SupportDraftState::Pending)
		|| draft.delivery == SupportMessageDelivery::Dropped
		|| ticket.assignment != Some(SupportAssignment::Agent)
		|| ticket.status == SupportTicketStatus::Closed
		|| newer_input(&txn, cipher, ticket.id, draft.created_at).await?
	{
		return Err(draft_stale());
	}
	if turn_running(&txn, &settings, ticket.id, turn_of(&draft)).await? {
		return Err(SupportError::conflict(
			"draft_in_progress",
			"The agent is still working on this draft. Send it once its turn ends."
		));
	}
	if draft.delivery == SupportMessageDelivery::Held {
		return Err(SupportError::conflict(
			"link_approval",
			"This draft is waiting for its links to be approved"
		));
	}
	let content = cipher
		.decrypt(&draft.content)
		.map_err(|_| SupportError::internal("couldn't read the draft"))?;
	match check_links(
		&txn,
		&ticket,
		&content,
		&settings.support_agent,
		state.support_runtime.public_url()
	)
	.await?
	{
		Check::Failed(problem) => {
			let outcome = fail_guardrail(
				&txn,
				cipher,
				ticket,
				draft.id,
				problem,
				draft.agent_run_id,
				turn_of(&draft)
			)
			.await?;
			txn.commit().await?;
			handoff::after(&state, &outcome).await;
			Err(guardrail_failed())
		}
		Check::Approve(links) => {
			let mut active: support_messages::ActiveModel = draft.into();
			active.internal = Set(false);
			active.delivery = Set(SupportMessageDelivery::Held);
			let message = active.update(&txn).await?;
			let approval_ids = open_approvals(
				&txn,
				ticket.id,
				message.id,
				links,
				&settings.support_agent
			)
			.await?;
			txn.commit().await?;
			announce_approvals(&state, &ticket, &message, &approval_ids);
			Ok(Json(DraftSent {
				message_id: message.id,
				actions_applied: 0,
				delivery: "held",
				approval_ids
			}))
		}
		Check::Clean => {
			let message_id = draft.id;
			let delivered = deliver(
				&state,
				&txn,
				&settings,
				ticket,
				draft,
				&content,
				Some(staff.user.id)
			)
			.await?;
			txn.commit().await?;
			let actions_applied = delivered.actions;
			after_delivered(&state, delivered).await;
			Ok(Json(DraftSent {
				message_id,
				actions_applied,
				delivery: "sent",
				approval_ids: Vec::new()
			}))
		}
	}
}
