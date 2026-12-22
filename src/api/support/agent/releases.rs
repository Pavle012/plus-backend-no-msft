use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportIncidentStatus,
		SupportWatchSource
	},
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, EntityTrait, TransactionTrait};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};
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
				require_category,
				require_on,
				turns::hold_turn
			},
			incidents::{self, DiscordNote, Joined},
			releases::{self, NewWatch, SOURCE_SELF, WatchView},
			settings::SupportSettings,
			tickets::Release
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const WATCH_ADD: &str = "release_watch";
pub(super) const WATCH_REMOVE: &str = "release_watch_remove";
pub(super) const INCIDENT: &str = "incident";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentWatch {
	turn_id: Uuid,
	project_id: Uuid,
	mod_id: Option<String>,
	version: String,
	message: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentWatchPath {
	id: Uuid,
	watch_id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TurnQuery {
	turn_id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentIncident {
	turn_id: Uuid,
	incident_id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentJoined {
	joined: bool,
	drafted: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentWatchAdded {
	watch: Option<WatchView>,
	drafted: bool
}

#[derive(Debug, Deserialize)]
struct QueuedWatch {
	project_id: Uuid,
	mod_id: Option<String>,
	version: String,
	message: Option<String>
}

pub(super) async fn queued_watch(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	action: &Value,
	run_id: Option<Uuid>
) -> SupportResult<Option<Uuid>> {
	let Ok(queued) = from_value::<QueuedWatch>(action.clone()) else {
		return Ok(None);
	};
	let target =
		match releases::target(db, queued.project_id, queued.mod_id, &queued.version)
			.await
		{
			Ok(target) => target,
			Err(SupportError::NotFound | SupportError::Invalid(_)) => return Ok(None),
			Err(error) => return Err(error)
		};
	let kick =
		(target.project.release_source == SOURCE_SELF).then_some(target.project.id);
	releases::add_watch(db, ticket, NewWatch {
		target,
		message: queued.message,
		source: SupportWatchSource::Agent,
		actor: None,
		agent_run_id: run_id,
		test_build_id: None
	})
	.await?;
	Ok(kick)
}

pub(super) async fn queued_unwatch(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	action: &Value,
	run_id: Option<Uuid>
) -> SupportResult<()> {
	let Some(watch_id) = action
		.get("watch_id")
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok())
	else {
		return Ok(());
	};
	match releases::remove_watch(db, ticket, watch_id, None, run_id).await {
		Ok(()) | Err(SupportError::NotFound | SupportError::Conflict { .. }) => Ok(()),
		Err(error) => Err(error)
	}
}

pub(super) async fn queued_join(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	support: &SupportSettings,
	ticket: support_tickets::Model,
	action: &Value
) -> SupportResult<Option<Joined>> {
	let Some(incident_id) = action
		.get("incident_id")
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok())
	else {
		return Ok(None);
	};
	let Some(incident) = SupportIncidents::find_by_id(incident_id)
		.one(db)
		.await?
		.filter(|incident| incident.status == SupportIncidentStatus::Active)
	else {
		return Ok(None);
	};
	incidents::join_releasing(
		db,
		Release::new(cipher, support),
		ticket,
		&incident,
		None,
		"agent",
		DiscordNote::Message
	)
	.await
}

pub(super) async fn after_queued(state: &ApiState, kicks: &[Uuid], joins: &[Joined]) {
	for project_id in kicks {
		releases::kick(state, *project_id);
	}
	for joined in joins {
		incidents::after_join(state, joined).await;
	}
}

fn owned(ticket: &support_tickets::Model) -> SupportResult<()> {
	if ticket.assignment == Some(SupportAssignment::Agent) {
		Ok(())
	} else {
		Err(SupportError::conflict(
			"not_agent_owned",
			"The agent doesn't own this ticket"
		))
	}
}

pub(super) fn add_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentAddReleaseWatch")
		.summary("Watch for a release")
		.description(
			"Messages the player when `version` of the project reaches them. `message` \
			 replaces the standard release line and is checked against the guardrails \
			 when it's sent. `mod_id` is required for the OneClient bundles project. In \
			 shadow and draft modes the watch waits with the turn's draft (`drafted`, \
			 `watch` null, `409 reply_first` until the turn has one). `409 turn_stale` \
			 when the turn no longer holds the ticket, `409 not_agent_owned` when the \
			 agent doesn't own it, `422 too_long` over 1,000 characters."
		)
		.tag("support-agent")
}

pub(super) async fn add(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentWatch>
) -> SupportResult<(StatusCode, Json<AgentWatchAdded>)> {
	let settings = state.settings.get();
	let message = releases::clean_message(body.message)?;
	let target =
		releases::target(&state.database, body.project_id, body.mod_id, &body.version)
			.await?;
	let self_hosted = target.project.release_source == SOURCE_SELF;
	let project_id = target.project.id;
	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, body.turn_id).await?;
	owned(&held.ticket)?;
	let mode = require_on(&settings, &held.ticket)?;
	require_category(&settings, &held.ticket, mode)?;
	if let Act::Draft(draft) = drafts::act(&txn, mode, &held.turn).await? {
		drafts::queue(
			&txn,
			&draft,
			json!({
				"kind": WATCH_ADD,
				"project_id": project_id,
				"mod_id": target.mod_id,
				"version": target.version,
				"message": message
			})
		)
		.await?;
		txn.commit().await?;
		return Ok((
			StatusCode::ACCEPTED,
			Json(AgentWatchAdded {
				watch: None,
				drafted: true
			})
		));
	}
	let watch = releases::add_watch(&txn, &held.ticket, NewWatch {
		target,
		message,
		source: SupportWatchSource::Agent,
		actor: None,
		agent_run_id: Some(caller.run_id),
		test_build_id: None
	})
	.await?;
	txn.commit().await?;
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&held.ticket);
	if self_hosted {
		releases::kick(&state, project_id);
	}
	Ok((
		StatusCode::CREATED,
		Json(AgentWatchAdded {
			watch: Some(watch.into()),
			drafted: false
		})
	))
}

pub(super) fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentRemoveReleaseWatch")
		.summary("Stop watching for a release")
		.description(
			"Takes the turn as `turn_id` in the query. In shadow and draft modes the \
			 removal waits with the turn's draft and answers `202`. `409 fired` once \
			 the watch has fired, `409 turn_stale` when the turn no longer holds the \
			 ticket."
		)
		.tag("support-agent")
}

pub(super) async fn remove(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentWatchPath>,
	Query(query): Query<TurnQuery>
) -> SupportResult<StatusCode> {
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, query.turn_id).await?;
	owned(&held.ticket)?;
	let mode = require_on(&settings, &held.ticket)?;
	if let Act::Draft(draft) = drafts::act(&txn, mode, &held.turn).await? {
		drafts::queue(
			&txn,
			&draft,
			json!({ "kind": WATCH_REMOVE, "watch_id": path.watch_id })
		)
		.await?;
		txn.commit().await?;
		return Ok(StatusCode::ACCEPTED);
	}
	releases::remove_watch(&txn, &held.ticket, path.watch_id, None, Some(caller.run_id))
		.await?;
	txn.commit().await?;
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&held.ticket);
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn incident_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentJoinIncident")
		.summary("Add the ticket to an incident")
		.description(
			"For a ticket that is a known issue: the player gets the incident's public \
			 message, the ticket goes on hold and gets the fix message when the fix \
			 ships. The agent keeps the ticket. `joined` is false when it was already \
			 in the incident. In shadow and draft modes the join waits with the turn's \
			 draft and answers `drafted` (`409 reply_first` until the turn has one). \
			 `409 not_active` unless the incident is active, `409 turn_stale`, `409 \
			 not_agent_owned`."
		)
		.tag("support-agent")
}

pub(super) async fn incident(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentIncident>
) -> SupportResult<Json<AgentJoined>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let incident = SupportIncidents::find_by_id(body.incident_id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	if incident.status != SupportIncidentStatus::Active {
		return Err(SupportError::conflict(
			"not_active",
			"This incident isn't active"
		));
	}
	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, body.turn_id).await?;
	owned(&held.ticket)?;
	let mode = require_on(&settings, &held.ticket)?;
	require_category(&settings, &held.ticket, mode)?;
	if let Act::Draft(draft) = drafts::act(&txn, mode, &held.turn).await? {
		drafts::queue(
			&txn,
			&draft,
			json!({ "kind": INCIDENT, "incident_id": incident.id })
		)
		.await?;
		txn.commit().await?;
		return Ok(Json(AgentJoined {
			joined: false,
			drafted: true
		}));
	}
	let ticket = held.ticket;
	let joined = incidents::join_releasing(
		&txn,
		Release::new(cipher, &settings.support),
		ticket,
		&incident,
		None,
		"agent",
		DiscordNote::Message
	)
	.await?;
	txn.commit().await?;
	if let Some(joined) = &joined {
		incidents::after_join(&state, joined).await;
	}
	Ok(Json(AgentJoined {
		joined: joined.is_some(),
		drafted: false
	}))
}
