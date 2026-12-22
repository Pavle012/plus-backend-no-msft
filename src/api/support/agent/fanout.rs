use chrono::{DateTime, FixedOffset};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportTicketStatus},
	support_agent_turns,
	support_settings_history,
	support_tickets
};
use sea_orm::{
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	TransactionTrait,
	sea_query::Expr
};
use serde_json::{Map, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	settings::Settings,
	support::{
		SupportResult,
		agent::{handoff::stop_gathering, pacing, turns::lock_ticket},
		alerts,
		copy,
		history,
		messages,
		ownership::{self, Owner},
		settings::AgentMode
	}
};

const ENABLED_KEY: &str = "support_agent.enabled";
const RELEASE_BATCH: u64 = 500;

pub(super) async fn failed_twice(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	since: Option<DateTime<FixedOffset>>
) -> Result<bool, DbErr> {
	let mut select = SupportAgentTurns::find()
		.select_only()
		.column(support_agent_turns::Column::Failed)
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id));
	if let Some(since) = since {
		select = select.filter(support_agent_turns::Column::StartedAt.gt(since));
	}
	let last: Vec<bool> = select
		.filter(support_agent_turns::Column::EndedAt.is_not_null())
		.filter(Expr::cust("NOT (outcome = 'error' AND NOT failed)"))
		.order_by_desc(support_agent_turns::Column::EndedAt)
		.limit(2)
		.into_tuple()
		.all(db)
		.await?;
	Ok(last.len() == 2 && last.iter().all(|failed| *failed))
}

async fn enabled_since(
	db: &impl ConnectionTrait
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	let row = SupportSettingsHistory::find()
		.filter(support_settings_history::Column::Key.eq(ENABLED_KEY))
		.filter(Expr::cust("support_settings_history.after = 'true'::jsonb"))
		.order_by_desc(support_settings_history::Column::Id)
		.one(db)
		.await?;
	Ok(row.map(|row| row.created_at))
}

pub(super) async fn check_breaker(state: &ApiState) {
	if let Err(error) = breaker(state).await {
		tracing::warn!(%error, "the support agent circuit breaker check failed");
	}
}

async fn breaker(state: &ApiState) -> SupportResult<()> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	if !agent.enabled {
		return Ok(());
	}
	let db = &state.database;
	let trip = u64::from(agent.error_trip);
	let mut select = SupportAgentTurns::find()
		.select_only()
		.column(support_agent_turns::Column::Failed)
		.filter(support_agent_turns::Column::EndedAt.is_not_null())
		.filter(Expr::cust("NOT (outcome = 'error' AND NOT failed)"))
		.filter(support_agent_turns::Column::ScreeningError.eq(false))
		.filter(support_agent_turns::Column::SkipBreaker.eq(false));
	if let Some(since) = enabled_since(db).await? {
		select = select.filter(support_agent_turns::Column::EndedAt.gt(since));
	}
	let recent: Vec<bool> = select
		.order_by_desc(support_agent_turns::Column::EndedAt)
		.limit(trip)
		.into_tuple()
		.all(db)
		.await?;
	if (recent.len() as u64) < trip || !recent.iter().all(|failed| *failed) {
		return Ok(());
	}
	history::system_change(
		state,
		json!({ "support_agent": { "enabled": false } }),
		"circuit_breaker",
		Map::new()
	)
	.await?;
	tracing::error!(
		failed_turns = trip,
		"The support agent circuit breaker turned the agent off"
	);
	pacing::raise(
		state,
		alerts::AGENT_CIRCUIT_BREAKER,
		json!({ "failed_turns": trip })
	)
	.await?;
	release_all(state, "circuit_breaker").await;
	Ok(())
}

pub(in crate::api) async fn after_settings_change(
	state: &ApiState,
	before: &Settings,
	after: &Settings,
	actor: Option<i32>
) {
	if before.support_agent.enabled
		&& !after.support_agent.enabled
		&& let Err(error) =
			pacing::raise(state, alerts::AGENT_KILL_SWITCH, json!({ "by": actor })).await
	{
		tracing::warn!(%error, "couldn't raise the kill switch alert");
	}
	let state = state.clone();
	tokio::spawn(async move {
		release_all(&state, "mode_off").await;
	});
}

type ReleaseRow = (Uuid, Option<String>, Vec<Uuid>, Option<SupportAssignment>);

pub(super) async fn release_all(state: &ApiState, reason: &'static str) {
	let mut after: Option<Uuid> = None;
	loop {
		let mut select = SupportTickets::find()
			.select_only()
			.columns([
				support_tickets::Column::Id,
				support_tickets::Column::Category,
				support_tickets::Column::ProjectIds,
				support_tickets::Column::Assignment
			])
			.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
			.filter(
				Condition::any()
					.add(support_tickets::Column::Assignment.eq(SupportAssignment::Agent))
					.add(support_tickets::Column::InfoGatheringSince.is_not_null())
			);
		if let Some(after) = after {
			select = select.filter(support_tickets::Column::Id.gt(after));
		}
		let rows: Vec<ReleaseRow> = match select
			.order_by_asc(support_tickets::Column::Id)
			.limit(RELEASE_BATCH)
			.into_tuple()
			.all(&state.database)
			.await
		{
			Ok(rows) => rows,
			Err(error) => {
				tracing::warn!(%error, "couldn't list agent tickets to release");
				return;
			}
		};
		let full = rows.len() as u64 == RELEASE_BATCH;
		after = rows.last().map(|(id, ..)| *id);
		let settings = state.settings.get();
		for (id, category, projects, assignment) in rows {
			let mode = settings
				.support_agent
				.effective_mode(category.as_deref(), &projects);
			let agent_owned = assignment == Some(SupportAssignment::Agent);
			let wanted = if agent_owned {
				mode == AgentMode::Off
			} else {
				mode != AgentMode::Send
					|| settings.support_agent.needs_category(category.as_deref())
			};
			if wanted && let Err(error) = release_one(state, id, reason).await {
				tracing::warn!(%id, %error, "couldn't release an agent ticket");
			}
		}
		if !full {
			return;
		}
	}
}

async fn release_one(state: &ApiState, id: Uuid, reason: &str) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, id).await?;
	let mode = settings
		.support_agent
		.effective_mode(ticket.category.as_deref(), &ticket.project_ids);
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(());
	}
	if ticket.assignment == Some(SupportAssignment::Agent) {
		if mode != AgentMode::Off {
			return Ok(());
		}
		let note =
			messages::system_note(&txn, cipher, ticket.id, copy::AGENT_RELEASED).await?;
		let ticket = ownership::set_owner(
			&txn,
			ticket,
			Owner::UpForGrabs,
			None,
			"release",
			json!({ "from": "agent", "assignment": SupportAssignment::Agent, "reason": reason })
		)
		.await?;
		txn.commit().await?;
		let events = state.support_runtime.staff_events();
		events.ticket_updated(&ticket);
		events.message(&ticket, &note);
		return Ok(());
	}
	if ticket.info_gathering_since.is_none()
		|| (mode == AgentMode::Send
			&& !settings
				.support_agent
				.needs_category(ticket.category.as_deref()))
	{
		return Ok(());
	}
	let ticket = stop_gathering(&txn, ticket, reason, json!({})).await?;
	txn.commit().await?;
	state.support_runtime.staff_events().ticket_updated(&ticket);
	Ok(())
}

pub(in crate::api) async fn release_if_off(state: &ApiState, id: Uuid) {
	if let Err(error) = release_one(state, id, "mode_off").await {
		tracing::warn!(%id, %error, "couldn't release an agent ticket");
	}
}
