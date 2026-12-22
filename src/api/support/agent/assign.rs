use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportAssignment,
	support_events,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	Set
};
use serde_json::json;

use crate::api::support::{
	agent::pacing,
	contacts,
	events,
	settings::{AgentMode, SupportAgentSettings}
};

pub(in crate::api) const PAUSE_EVENT: &str = "agent_pause";
pub(super) const INTAKE_VIA: &str = "intake";
pub(super) const CATEGORY_PICK_VIA: &str = "category_pick";

const NO_RETAKE: [&str; 4] = ["handoff", "release", "assign", PAUSE_EVENT];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intake {
	Take,
	Pause(&'static str),
	Leave
}

#[derive(Debug, Clone, Copy)]
pub(in crate::api) struct Plan {
	pub(in crate::api) welcome: AgentMode,
	intake: Intake
}

/// Until the ticket has the category it needs, the mode can still change, so
/// the welcome can't promise who answers.
fn welcome_mode(
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> AgentMode {
	if agent.needs_category(ticket.category.as_deref()) {
		AgentMode::Off
	} else {
		agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
	}
}

pub(in crate::api) async fn plan_new(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> Result<Plan, DbErr> {
	let leave = |welcome| Plan {
		welcome,
		intake: Intake::Leave
	};
	let mode = agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids);
	let welcome = welcome_mode(agent, ticket);
	match ticket.assignment {
		Some(SupportAssignment::Agent) => return Ok(leave(welcome)),
		Some(_) => return Ok(leave(AgentMode::Off)),
		None => {}
	}
	if mode == AgentMode::Off {
		return Ok(leave(AgentMode::Off));
	}
	Ok(match pause_reason(db, agent, ticket).await? {
		Some(reason) => Plan {
			welcome: AgentMode::Off,
			intake: Intake::Pause(reason)
		},
		None => Plan {
			welcome,
			intake: Intake::Take
		}
	})
}

pub(in crate::api) fn kept_owner_mode(
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> AgentMode {
	if ticket.assignment == Some(SupportAssignment::Agent) {
		welcome_mode(agent, ticket)
	} else {
		AgentMode::Off
	}
}

pub(in crate::api) async fn take_new(
	db: &impl ConnectionTrait,
	plan: Plan,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	match plan.intake {
		Intake::Take => assign_agent(db, ticket, INTAKE_VIA).await,
		Intake::Pause(reason) => {
			events::write(
				db,
				ticket.id,
				None,
				PAUSE_EVENT,
				json!({ "reason": reason })
			)
			.await?;
			pacing::count_paused(db, reason).await?;
			Ok(ticket)
		}
		Intake::Leave => Ok(ticket)
	}
}

pub(in crate::api) async fn on_category_pick(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	if ticket.assignment.is_some() {
		return Ok(ticket);
	}
	let earlier = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.is_in(NO_RETAKE))
		.count(db)
		.await?;
	if earlier > 0 {
		return Ok(ticket);
	}
	take(db, agent, ticket, CATEGORY_PICK_VIA).await
}

async fn pause_reason(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> Result<Option<&'static str>, DbErr> {
	let now = Utc::now().fixed_offset();
	let cut_off = contacts::by_id(db, ticket.contact_id)
		.await?
		.and_then(|contact| contact.agent_cutoff_until)
		.is_some_and(|until| until > now);
	if cut_off {
		return Ok(Some("screened"));
	}
	pacing::new_ticket_pause(db, agent, ticket.category.as_deref()).await
}

async fn take(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model,
	via: &str
) -> Result<support_tickets::Model, DbErr> {
	if !agent.enabled
		|| ticket.assignment.is_some()
		|| agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
			== AgentMode::Off
	{
		return Ok(ticket);
	}
	if let Some(reason) = pause_reason(db, agent, &ticket).await? {
		events::write(
			db,
			ticket.id,
			None,
			PAUSE_EVENT,
			json!({ "reason": reason })
		)
		.await?;
		pacing::count_paused(db, reason).await?;
		return Ok(ticket);
	}
	assign_agent(db, ticket, via).await
}

async fn assign_agent(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	via: &str
) -> Result<support_tickets::Model, DbErr> {
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.assignment = Set(Some(SupportAssignment::Agent));
	active.owned_at = Set(Some(now));
	active.up_for_grabs_since = Set(None);
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket.id,
		None,
		"assign",
		json!({ "to": "agent", "via": via })
	)
	.await?;
	Ok(ticket)
}
