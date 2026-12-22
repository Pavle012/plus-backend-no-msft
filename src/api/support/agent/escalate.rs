use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::{DateTime, FixedOffset};
use entities::{sea_orm_active_enums::SupportAssignment, support_tickets};
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, TransactionTrait};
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
				AgentCaller,
				AgentTicketPath,
				drafts::{self, Act},
				require_on,
				turns::hold_turn
			},
			escalation::{self, Escalated, Escalator}
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const ACTION: &str = "escalate";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentEscalate {
	turn_id: Uuid,
	question: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentEscalated {
	escalated_at: Option<DateTime<FixedOffset>>,
	note_message_id: Option<i64>,
	drafted: bool
}

pub(super) async fn queued(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	action: &Value,
	run_id: Option<Uuid>
) -> SupportResult<Option<Escalated>> {
	let (Some(question), Some(run_id)) =
		(action.get("question").and_then(Value::as_str), run_id)
	else {
		return Ok(None);
	};
	match escalation::escalate(
		db,
		cipher,
		ticket,
		Escalator::Agent(run_id),
		Some(question)
	)
	.await
	{
		Ok(escalated) => Ok(Some(escalated)),
		Err(SupportError::Conflict { .. }) => Ok(None),
		Err(error) => Err(error)
	}
}

pub(super) fn escalate_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentEscalate")
		.summary("Ask a developer")
		.description(
			"Escalates the ticket to its primary project's maintainers with `question` \
			 as an internal note. The agent keeps the ticket. In shadow and draft 			 \
			 modes the escalation waits with the turn's draft and answers `drafted` 			 \
			 (`409 reply_first` until the turn has one). `409 turn_stale` when the turn \
			 no longer holds the ticket, `409 gathering_only` during info-gathering, \
			 `409 not_agent_owned` when the agent doesn't own it, `409 \
			 already_escalated`, `422 too_long` over 4,000 characters."
		)
		.tag("support-agent")
}

pub(super) async fn escalate(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentEscalate>
) -> SupportResult<Json<AgentEscalated>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let question = body.question.trim();
	if question.is_empty() {
		return Err(SupportError::invalid("question can't be empty"));
	}
	if question.chars().count() > settings.support.limits.max_message_chars {
		return Err(SupportError::unprocessable(
			"too_long",
			"That text is over 4,000 characters"
		));
	}
	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, body.turn_id).await?;
	let ticket = held.ticket;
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
	let mode = require_on(&settings, &ticket)?;
	if let Act::Draft(draft) = drafts::act(&txn, mode, &held.turn).await? {
		drafts::queue(
			&txn,
			&draft,
			json!({ "kind": ACTION, "question": question })
		)
		.await?;
		txn.commit().await?;
		return Ok(Json(AgentEscalated {
			escalated_at: None,
			note_message_id: None,
			drafted: true
		}));
	}
	let escalated = escalation::escalate(
		&txn,
		cipher,
		ticket,
		Escalator::Agent(caller.run_id),
		Some(question)
	)
	.await?;
	txn.commit().await?;
	escalation::after_escalate(&state, &escalated);
	Ok(Json(AgentEscalated {
		escalated_at: escalated.ticket.escalated_at,
		note_message_id: escalated.note.as_ref().map(|note| note.id),
		drafted: false
	}))
}
