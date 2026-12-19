use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportRequestKind, SupportRequestStatus},
	support_agent_turns,
	support_events,
	support_requests,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		agent::{
			AgentCaller,
			AgentTicketPath,
			drafts::{self, Act},
			require_category,
			require_on,
			turns::hold_turn
		},
		requests::{self as ticket_requests, Requester}
	}
};

pub(super) const ACTION: &str = "requests";
const REASON: &str = "agent";
const MAX_KINDS: usize = 8;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentRequests {
	turn_id: Uuid,
	kinds: Vec<SupportRequestKind>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RequestsAdded {
	request_ids: Vec<Uuid>,
	drafted: bool
}

pub(super) fn add_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentRequests")
		.summary("Ask the player for files")
		.description(
			"Opens one request per kind, skipping kinds that already have an open \
			 request. Allowed while gathering info. In shadow and draft modes the \
			 requests wait with the turn's draft (`409 reply_first` until the turn has \
			 one). On Discord the instructions go under the turn's reply, or on their \
			 own when the turn ends without one. `409 category_first` as for a \
			 reply. `409 turn_stale` when the turn no longer holds the ticket."
		)
		.tag("support-agent")
}

pub(super) async fn apply(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	kinds: &[SupportRequestKind],
	run_id: Option<Uuid>
) -> Result<Vec<support_requests::Model>, DbErr> {
	let by = match run_id {
		Some(run_id) => Requester::Agent(run_id),
		None => Requester::System
	};
	ticket_requests::add(db, ticket, kinds, by, REASON).await
}

/// Files asked for in a turn that hasn't replied yet. Discord hears about them
/// with the turn's reply, or on their own once it's clear no reply will carry
/// them.
pub(super) async fn unannounced(
	db: &impl ConnectionTrait,
	turn: &support_agent_turns::Model
) -> Result<Vec<support_requests::Model>, DbErr> {
	let ids: Vec<Uuid> = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(turn.ticket_id))
		.filter(support_events::Column::Kind.eq(ticket_requests::EVENT_KIND))
		.filter(support_events::Column::CreatedAt.gte(turn.started_at))
		.all(db)
		.await?
		.iter()
		.filter(|event| {
			event.data["reason"] == REASON
				&& event.data["agent_run_id"] == json!(turn.run_id)
				&& matches!(event.data["action"].as_str(), Some("added" | "reopened"))
		})
		.filter_map(|event| event.data["request_id"].as_str()?.parse().ok())
		.collect();
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	SupportRequests::find()
		.filter(support_requests::Column::Id.is_in(ids))
		.filter(support_requests::Column::Status.eq(SupportRequestStatus::Open))
		.order_by_asc(support_requests::Column::CreatedAt)
		.all(db)
		.await
}

pub(super) async fn add(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentRequests>
) -> SupportResult<Json<RequestsAdded>> {
	if body.kinds.is_empty() || body.kinds.len() > MAX_KINDS {
		return Err(SupportError::invalid("kinds lists 1 to 8 request kinds"));
	}
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, body.turn_id).await?;
	let mode = require_on(&settings, &held.ticket)?;
	require_category(&settings, &held.ticket, mode)?;
	let (added, drafted) = match drafts::act(&txn, mode, &held.turn).await? {
		Act::Now => (
			apply(&txn, &held.ticket, &body.kinds, Some(caller.run_id)).await?,
			false
		),
		Act::Draft(draft) => {
			drafts::queue(&txn, &draft, json!({ "kind": ACTION, "kinds": body.kinds }))
				.await?;
			(Vec::new(), true)
		}
	};
	txn.commit().await?;
	if held.turn.replied {
		ticket_requests::announce(&state, &held.ticket, &added).await;
	} else {
		ticket_requests::announce_in_game(&state, &held.ticket, &added).await;
	}
	let request_ids = added.iter().map(|request| request.id).collect();
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&held.ticket);
	Ok(Json(RequestsAdded {
		request_ids,
		drafted
	}))
}
