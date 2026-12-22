use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::Utc;
use entities::{prelude::*, support_agent_turns, support_agent_usage};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	EntityTrait,
	QueryFilter,
	Set,
	TransactionTrait,
	sea_query::Expr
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
			TurnPath,
			pacing::{self, Pick},
			turns::{Stop, after_stop, apply_stop, hold_turn}
		},
		alerts,
		contacts
	}
};

const MAX_MODEL: usize = 100;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentUsage {
	run_id: Option<Uuid>,
	turn_id: Option<Uuid>,
	model: String,
	tokens_in: u64,
	tokens_out: u64,
	cost_usd: f64,
	key_ref: Option<String>
}

pub(super) fn usage_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentUsage")
		.summary("Report model usage")
		.description(
			"One row per model call. `turn_id` is null for the audit batch and \
			 keep-alive refreshes; with a turn, its tokens and cost count against the \
			 turn's and the ticket's budget. `key_ref` defaults to the turn's key and \
			 picks the organization the spend counts against for daily pacing. `run_id` \
			 defaults to the `X-Agent-Run` header."
		)
		.tag("support-agent")
}

fn to_i64(value: u64) -> i64 { i64::try_from(value).unwrap_or(i64::MAX) }

pub(super) async fn usage(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Json(body): Json<AgentUsage>
) -> SupportResult<StatusCode> {
	let model = body.model.trim();
	if model.is_empty() || model.chars().count() > MAX_MODEL {
		return Err(SupportError::invalid("model is 1 to 100 characters"));
	}
	if !body.cost_usd.is_finite() || body.cost_usd < 0.0 {
		return Err(SupportError::invalid("cost_usd must be zero or more"));
	}
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let turn = match body.turn_id {
		Some(turn_id) => Some(
			SupportAgentTurns::find_by_id(turn_id)
				.one(&txn)
				.await?
				.ok_or(SupportError::NotFound)?
		),
		None => None
	};
	if let Some(turn) = &turn {
		SupportAgentTurns::update_many()
			.col_expr(
				support_agent_turns::Column::TokensIn,
				Expr::col(support_agent_turns::Column::TokensIn)
					.add(to_i64(body.tokens_in))
			)
			.col_expr(
				support_agent_turns::Column::TokensOut,
				Expr::col(support_agent_turns::Column::TokensOut)
					.add(to_i64(body.tokens_out))
			)
			.col_expr(
				support_agent_turns::Column::CostUsd,
				Expr::col(support_agent_turns::Column::CostUsd).add(body.cost_usd)
			)
			.filter(support_agent_turns::Column::Id.eq(turn.id))
			.exec(&txn)
			.await?;
	}
	let key_ref = body
		.key_ref
		.clone()
		.or_else(|| turn.as_ref().and_then(|turn| turn.key_ref.clone()));
	let organization = key_ref
		.as_deref()
		.and_then(|key_ref| pacing::organization_of(&settings.support_agent, key_ref))
		.map(|key| key.organization.clone());
	support_agent_usage::ActiveModel {
		run_id: Set(body.run_id.unwrap_or(caller.run_id)),
		turn_id: Set(turn.as_ref().map(|turn| turn.id)),
		organization: Set(organization),
		model: Set(model.to_owned()),
		tokens_in: Set(to_i64(body.tokens_in)),
		tokens_out: Set(to_i64(body.tokens_out)),
		cost_usd: Set(body.cost_usd),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	}
	.insert(&txn)
	.await?;
	txn.commit().await?;
	let refresh = state.clone();
	tokio::spawn(async move {
		if let Err(error) = pacing::refresh(&refresh).await {
			tracing::warn!(%error, "couldn't refresh the agent's pacing");
		}
	});
	Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct KeyEmpty {
	key_ref: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct NextKey {
	key_ref: String
}

pub(super) fn key_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentKeyEmpty")
		.summary("Report that a key ran out of credit")
		.description(
			"Marks the key's organization empty until its next grant (the overflow \
			 organization for 24 hours) and answers the next key to use for this turn. \
			 With no key left the ticket goes to a person and the route answers `503 \
			 agent_paused`. `409 turn_stale` when the turn no longer holds the ticket."
		)
		.tag("support-agent")
}

pub(super) async fn key_empty(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<TurnPath>,
	Json(body): Json<KeyEmpty>
) -> SupportResult<Json<NextKey>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let key = pacing::organization_of(agent, body.key_ref.trim())
		.ok_or_else(|| SupportError::invalid("Unknown key_ref"))?;
	let now = Utc::now();
	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, path.turn_id).await?;
	let until = pacing::mark_empty(&txn, key, now).await?;
	match pacing::pick(&txn, agent, Some(&held.ticket), now).await? {
		Pick::Key {
			organization,
			key_ref
		} => {
			let mut active: support_agent_turns::ActiveModel = held.turn.into();
			active.key_ref = Set(Some(key_ref.clone()));
			active.update(&txn).await?;
			txn.commit().await?;
			pacing::raise(
				&state,
				alerts::AGENT_KEY_SWITCH,
				json!({ "from": key.organization, "to": organization, "empty_until": until })
			)
			.await?;
			Ok(Json(NextKey { key_ref }))
		}
		Pick::Exhausted | Pick::Unconfigured => {
			let contact = contacts::by_id(&txn, held.ticket.contact_id)
				.await?
				.ok_or(SupportError::NotFound)?;
			let stopped =
				apply_stop(&txn, cipher, held.ticket, &contact, Stop::Paused).await?;
			txn.commit().await?;
			after_stop(&state, &stopped).await;
			if let Err(error) = pacing::refresh(&state).await {
				tracing::warn!(%error, "couldn't refresh the agent's pacing");
			}
			Err(SupportError::AgentPaused)
		}
	}
}
