use aide::transform::TransformOperation;
use axum::{Json, extract::State, http::StatusCode};
use entities::{prelude::*, support_tickets};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{SupportError, SupportResult, agent::AgentCaller, alerts, copy, tickets}
};

const MAX_CANDIDATE_TICKETS: usize = 50;
const MAX_TOPIC_CHARS: usize = 100;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentKbGap {
	ticket_id: Uuid,
	question: String,
	topic: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentIncidentCandidate {
	ticket_ids: Vec<Uuid>,
	summary: String
}

fn checked<'a>(text: &'a str, field: &str, max: usize) -> SupportResult<&'a str> {
	let text = text.trim();
	if text.is_empty() {
		return Err(SupportError::invalid(format!("{field} can't be empty")));
	}
	if text.chars().count() > max {
		return Err(SupportError::unprocessable(
			"too_long",
			format!("{field} can be at most {max} characters")
		));
	}
	Ok(text)
}

pub(super) fn kb_gap_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentKbGap")
		.summary("Report a question the sources didn't answer")
		.description(
			"Records `question` as a Knowledgebase gap for the panel's KB gaps list, \
			 under `topic` (a few words, up to 100 characters, stored in lower case) so \
			 the panel can group gaps that share one. Gaps don't show in the feed and \
			 don't send push notifications. `404` for an unknown ticket, `422 too_long` \
			 over 4,000 characters."
		)
		.tag("support-agent")
}

pub(super) async fn kb_gap(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Json(body): Json<AgentKbGap>
) -> SupportResult<StatusCode> {
	let settings = state.settings.get();
	let cipher = state.support_runtime.cipher()?;
	let question = checked(
		&body.question,
		"question",
		settings.support.limits.max_message_chars
	)?;
	let topic = match body
		.topic
		.as_deref()
		.map(str::trim)
		.filter(|topic| !topic.is_empty())
	{
		Some(topic) => Some(checked(topic, "topic", MAX_TOPIC_CHARS)?.to_lowercase()),
		None => None
	};
	let ticket = tickets::by_id(&state.database, body.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	alerts::raise(
		&state.database,
		alerts::KB_GAP,
		json!({
			"ticket_id": ticket.id,
			"number": ticket.number,
			"question": cipher.encrypt(question),
			"topic": topic,
		})
	)
	.await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn incident_candidate_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentIncidentCandidate")
		.summary("Point out a possible incident")
		.description(
			"Alerts staff that the tickets in `ticket_ids` (1 to 50) look like one new \
			 problem, with `summary` saying what they share. The agent can't create \
			 incidents itself. `404` when a ticket doesn't exist, `422 too_long` for a \
			 summary over 4,000 characters."
		)
		.tag("support-agent")
}

pub(super) async fn incident_candidate(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Json(body): Json<AgentIncidentCandidate>
) -> SupportResult<StatusCode> {
	let settings = state.settings.get();
	let summary = checked(
		&body.summary,
		"summary",
		settings.support.limits.max_message_chars
	)?;
	let mut ids = body.ticket_ids;
	ids.sort_unstable();
	ids.dedup();
	if ids.is_empty() || ids.len() > MAX_CANDIDATE_TICKETS {
		return Err(SupportError::invalid(format!(
			"ticket_ids needs 1 to {MAX_CANDIDATE_TICKETS} tickets"
		)));
	}
	let found = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(ids.clone()))
		.all(&state.database)
		.await?;
	if found.len() != ids.len() {
		return Err(SupportError::NotFound);
	}
	let mut numbers: Vec<i64> = found.iter().map(|ticket| ticket.number).collect();
	numbers.sort_unstable();
	let alert = alerts::raise(
		&state.database,
		alerts::INCIDENT_CANDIDATE,
		json!({
			"source": "agent",
			"ticket_ids": ids,
			"detail": copy::candidate_detail(&numbers),
			"numbers": numbers,
			"summary": summary,
		})
	)
	.await?;
	alerts::announce(&state.support_runtime, &alert);
	Ok(StatusCode::NO_CONTENT)
}
