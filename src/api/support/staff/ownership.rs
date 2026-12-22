use std::slice;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportChannel, SupportTicketStatus},
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ConnectionTrait,
	EntityTrait,
	QuerySelect,
	Set,
	TransactionTrait
};
use serde::Deserialize;
use serde_json::json;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		agent::handoff::NEEDS_HUMAN,
		contacts,
		discord::{self, Say},
		events,
		held,
		localized,
		messages::{self, NewMessage},
		ownership::{self, Owner},
		persona,
		player::{announce_messages, announce_ticket},
		settings::{AgentMode, SupportSettings},
		solve_check,
		staff::{
			TicketPath,
			access::{
				ManageGate,
				Need,
				Ownership,
				StaffGate,
				SupportStaff,
				owner_of,
				ownership_of
			},
			replies::check_content,
			views::{StaffTicketSummary, summaries}
		},
		stream::DISCLOSES,
		tickets
	}
};

fn closed() -> SupportError { SupportError::conflict("closed", "This ticket is closed") }

fn agent_owner() -> SupportError {
	SupportError::conflict(
		"agent_owner",
		"The agent owns this ticket. Take it over first."
	)
}

fn needs_assign() -> SupportError {
	SupportError::Forbidden("Changing someone else's ticket needs ASSIGN_SUPPORT")
}

async fn check_claim_limit(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	staff: &SupportStaff,
	ticket: &support_tickets::Model
) -> SupportResult<()> {
	let mut claimed = ticket.clone();
	claimed.assignee_id = Some(staff.user.id);
	if !ownership::counts_as_claim(&claimed) {
		return Ok(());
	}
	let held = ownership::waiting_claims(db, staff.user.id).await?;
	if held >= u64::from(settings.max_claims) {
		return Err(SupportError::refused(
			"claim_limit",
			format!(
				"You already have {held} claimed tickets waiting on you. Answer or \
				 release one first."
			),
			None
		));
	}
	Ok(())
}

async fn claim_for_self(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	staff: &SupportStaff,
	ticket: support_tickets::Model,
	via: &str
) -> SupportResult<support_tickets::Model> {
	let me = staff.user.id;
	let (kind, data) = match ownership_of(&ticket) {
		Ownership::Agent => return Err(agent_owner()),
		Ownership::UpForGrabs => ("claim", json!({ "auto": false, "via": via })),
		_ => match ticket.assignee_id {
			Some(owner) if owner == me => return Ok(ticket),
			owner => {
				if !staff.holds(perm::ASSIGN_SUPPORT) {
					return Err(needs_assign());
				}
				("takeover", json!({ "from": owner, "via": via }))
			}
		}
	};
	check_claim_limit(db, settings, staff, &ticket).await?;
	Ok(
		ownership::set_owner(db, ticket, Owner::Claimed(me), Some(me), kind, data)
			.await?
	)
}

async fn release_by(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	ticket: support_tickets::Model
) -> SupportResult<support_tickets::Model> {
	match ownership_of(&ticket) {
		Ownership::Agent => Err(agent_owner()),
		Ownership::UpForGrabs => Err(SupportError::conflict(
			"not_owned",
			"Nobody owns this ticket"
		)),
		_ => {
			if ticket.assignee_id != Some(staff.user.id)
				&& !staff.holds(perm::ASSIGN_SUPPORT)
			{
				return Err(needs_assign());
			}
			Ok(
				ownership::release(db, ticket, Some(staff.user.id), "release", None)
					.await?
			)
		}
	}
}

pub(super) async fn apply_assignee(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	staff: &SupportStaff,
	ticket: support_tickets::Model,
	target: Option<i32>
) -> SupportResult<support_tickets::Model> {
	let me = staff.user.id;
	if ticket.status == SupportTicketStatus::Closed {
		return Err(closed());
	}
	match target {
		None if ownership_of(&ticket) == Ownership::UpForGrabs => Ok(ticket),
		None => release_by(db, staff, ticket).await,
		Some(user_id) if user_id == me =>
			claim_for_self(db, settings, staff, ticket, "assign").await,
		Some(user_id) => {
			if !staff.holds(perm::ASSIGN_SUPPORT) {
				return Err(SupportError::Forbidden(
					"Assigning a ticket to someone else needs ASSIGN_SUPPORT"
				));
			}
			let ownership = ownership_of(&ticket);
			if ownership == Ownership::Agent {
				return Err(agent_owner());
			}
			if ownership == Ownership::Assigned && ticket.assignee_id == Some(user_id) {
				return Ok(ticket);
			}
			if !ownership::can_own(db, user_id).await? {
				return Err(SupportError::invalid(
					"That person can't own support tickets"
				));
			}
			let from = owner_of(&ticket);
			Ok(ownership::set_owner(
				db,
				ticket,
				Owner::Assigned { user_id, by: me },
				Some(me),
				"assign",
				json!({ "from": from, "to": user_id })
			)
			.await?)
		}
	}
}

async fn locked(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	path: &TicketPath
) -> SupportResult<support_tickets::Model> {
	let ticket = SupportTickets::find_by_id(path.id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Manage).await?;
	if ticket.status == SupportTicketStatus::Closed {
		return Err(closed());
	}
	Ok(ticket)
}

async fn answer(
	state: &ApiState,
	ticket: support_tickets::Model,
	changed: bool
) -> SupportResult<Json<StaffTicketSummary>> {
	if changed {
		state.support_runtime.staff_events().ticket_updated(&ticket);
	}
	let summary = summaries(
		&state.database,
		slice::from_ref(&ticket),
		&state.settings.get().support_agent
	)
	.await?
	.pop()
	.ok_or_else(|| SupportError::internal("ticket summary missing"))?;
	Ok(Json(summary))
}

pub(super) fn claim_doc(op: TransformOperation) -> TransformOperation {
	op.id("claimSupportTicket")
		.summary("Claim a ticket")
		.description(
			"Makes you the ticket's owner. `409 owned` when someone else already \
			 claimed or was assigned it, `409 agent_owner` while the agent owns it \
			 (take it over instead), `409 closed` on a closed ticket. `429 claim_limit` \
			 when you already hold `support.max_claims` claims waiting on you (status \
			 `open`, not snoozed or escalated). Claiming a ticket you already own \
			 changes nothing. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn claim(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<StaffTicketSummary>> {
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, &path).await?;
	match ownership_of(&ticket) {
		Ownership::Agent => return Err(agent_owner()),
		Ownership::Claimed | Ownership::Assigned => {
			if ticket.assignee_id == Some(staff.user.id) {
				return answer(&state, ticket, false).await;
			}
			return Err(SupportError::conflict(
				"owned",
				"Someone else owns this ticket"
			));
		}
		_ => {}
	}
	check_claim_limit(&txn, &settings.support, &staff, &ticket).await?;
	let me = staff.user.id;
	let claimed = ownership::set_owner(
		&txn,
		ticket,
		Owner::Claimed(me),
		Some(me),
		"claim",
		json!({ "auto": false })
	)
	.await?;
	txn.commit().await?;
	answer(&state, claimed, true).await
}

pub(super) fn release_doc(op: TransformOperation) -> TransformOperation {
	op.id("releaseSupportTicket")
		.summary("Release a ticket")
		.description(
			"Puts a claimed or assigned ticket back up for grabs. Releasing someone \
			 else's ticket needs `ASSIGN_SUPPORT`. `409 not_owned` when nobody owns it, \
			 `409 agent_owner` while the agent owns it, `409 closed` on a closed \
			 ticket. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn release(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<StaffTicketSummary>> {
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, &path).await?;
	let released = release_by(&txn, &staff, ticket).await?;
	txn.commit().await?;
	answer(&state, released, true).await
}

pub(super) fn takeover_doc(op: TransformOperation) -> TransformOperation {
	op.id("takeOverSupportTicket")
		.summary("Take over a ticket")
		.description(
			"Makes you the ticket's owner and ends what the agent runs on it: a Solved \
			 check or info-gathering. Taking over from the agent or an up-for-grabs \
			 ticket needs `MANAGE_SUPPORT`; from someone else, `ASSIGN_SUPPORT`. Taking \
			 over from the agent skips the claim limit. On a ticket you own it only \
			 ends what runs. Ending a Solved check records the player's choice as \
			 `solved_choice` on the `takeover` event: if the agent hadn't asked its \
			 question yet, the ticket goes back to `open` with a note for you; if it \
			 had, it stays `pending` and the pending clocks start now, resolving with \
			 the player's choice when they run out. `409 closed` on a closed ticket, \
			 `429 claim_limit` as for claims. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn take_over(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<StaffTicketSummary>> {
	let settings = state.settings.get();
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, &path).await?;
	let me = staff.user.id;
	let ownership = ownership_of(&ticket);
	let mine = ownership != Ownership::Agent && owner_of(&ticket) == Some(me);
	match ownership {
		Ownership::Agent => {}
		_ if mine => {}
		Ownership::Claimed | Ownership::Assigned
			if !staff.holds(perm::ASSIGN_SUPPORT) =>
			return Err(needs_assign()),
		_ => check_claim_limit(&txn, &settings.support, &staff, &ticket).await?
	}
	let running = ticket.solve_check.is_some() || ticket.info_gathering_since.is_some();
	if mine && !running {
		return answer(&state, ticket, false).await;
	}
	let from = match ownership {
		Ownership::Agent => json!("agent"),
		_ => json!(owner_of(&ticket))
	};
	if ownership == Ownership::Agent {
		held::supersede_drafts(&txn, ticket.id).await?;
	}
	let ended = solve_check::take_over(&txn, cipher, ticket, Some(me)).await?;
	let mut data = json!({ "from": from, "via": "takeover" });
	if let Some(choice) = ended.choice {
		data[solve_check::SOLVED_CHOICE] = choice.key().into();
	}
	let ticket = if mine {
		let mut active: support_tickets::ActiveModel = ended.ticket.into();
		active.info_gathering_since = Set(None);
		let ticket = active.update(&txn).await?;
		events::write(&txn, ticket.id, Some(me), "takeover", data).await?;
		ticket
	} else {
		ownership::set_owner(
			&txn,
			ended.ticket,
			Owner::Claimed(me),
			Some(me),
			"takeover",
			data
		)
		.await?
	};
	txn.commit().await?;
	let runtime = &state.support_runtime;
	runtime.staff_events().messages(&ticket, &ended.lines);
	if let Some(contact) = contacts::by_id(&state.database, ticket.contact_id).await?
		&& let Some(user_id) = contact.user_id
		&& let Some(user) = User::find_by_id(user_id).one(&state.database).await?
	{
		announce_ticket(&state, &user, &ticket).await;
	}
	answer(&state, ticket, true).await
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct HandBackBody {
	whisper: Option<String>
}

pub(super) fn hand_back_doc(op: TransformOperation) -> TransformOperation {
	op.id("handBackSupportTicket")
		.summary("Hand a ticket back to the agent")
		.description(
			"Gives a claimed, assigned or up-for-grabs ticket back to the agent and \
			 wakes it (`wake` reason `hand_back`). The player gets a line naming the \
			 persona as an AI before its next reply, and `ai_disclosed` is set once \
			 it's shown. A pause ends and the `needs_human` tag comes off. `whisper` \
			 adds a whisper for the agent's next turn. Handing back someone else's \
			 ticket needs `ASSIGN_SUPPORT`. `409 agent_owner` when the agent already \
			 owns it, `409 agent_off` when the agent is off for the ticket's category \
			 or project or still needs the category, `409 closed` on a closed \
			 ticket, `422 too_long` for a long whisper. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn hand_back(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<HandBackBody>
) -> SupportResult<Json<StaffTicketSummary>> {
	let settings = state.settings.get();
	let cipher = state.support_runtime.cipher()?;
	let whisper = body.whisper.filter(|text| !text.trim().is_empty());
	if let Some(text) = &whisper {
		check_content(text, settings.support.limits.max_message_chars)?;
	}
	let agent = &settings.support_agent;
	let me = staff.user.id;
	let txn = state.database.begin().await?;
	let ticket = locked(&txn, &staff, &path).await?;
	if ownership_of(&ticket) == Ownership::Agent {
		return Err(SupportError::conflict(
			"agent_owner",
			"The agent already owns this ticket"
		));
	}
	let from = owner_of(&ticket);
	if from.is_some_and(|owner| owner != me) && !staff.holds(perm::ASSIGN_SUPPORT) {
		return Err(needs_assign());
	}
	if agent.needs_category(ticket.category.as_deref())
		|| agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
			== AgentMode::Off
	{
		return Err(SupportError::conflict(
			"agent_off",
			"The agent is off for this ticket"
		));
	}
	let persona = match &ticket.persona {
		Some(persona) => persona.clone(),
		None => persona::chosen(agent, ticket.contact_id, ticket.id).to_owned()
	};
	let ticket = ownership::set_owner(
		&txn,
		ticket,
		Owner::Agent,
		Some(me),
		"hand_back",
		json!({ "from": from, "to": "agent", "wake": "hand_back" })
	)
	.await?;
	let previous_tags = ticket.tags.clone();
	let tags: Vec<String> = previous_tags
		.iter()
		.filter(|tag| tag.as_str() != NEEDS_HUMAN)
		.cloned()
		.collect();
	let untagged = tags.len() != previous_tags.len();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.persona = Set(Some(persona.clone()));
	if untagged {
		active.tags = Set(tags);
	}
	let ticket = active.update(&txn).await?;
	if untagged {
		events::write(
			&txn,
			ticket.id,
			Some(me),
			"tag",
			json!({ "from": previous_tags, "to": ticket.tags, "by": "hand_back" })
		)
		.await?;
	}

	let text = localized::hand_back(ticket.language.as_deref(), &persona);
	let line = messages::system_line(&txn, cipher, ticket.id, &text).await?;
	let contact = contacts::by_id(&txn, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let queued = match discord::route(&txn, &ticket, &contact).await? {
		Some(route) => {
			let mut extra = json!({});
			extra[DISCLOSES] = true.into();
			Some(
				discord::say(&txn, cipher, &route.discord_user_id, Say {
					message_id: Some(line.id),
					extra,
					..Say::text(Some(ticket.id), &text)
				})
				.await?
			)
		}
		None => None
	};
	let ticket = if queued.is_none() {
		tickets::mark_disclosed(&txn, ticket).await?
	} else {
		ticket
	};
	let whisper = match whisper {
		Some(content) => Some(
			messages::insert(&txn, cipher, NewMessage {
				ticket_id: ticket.id,
				author_kind: Some(SupportAuthorKind::Staff),
				author_user_id: Some(me),
				channel: Some(SupportChannel::Panel),
				content: &content,
				internal: true,
				to_agent: true,
				..Default::default()
			})
			.await?
		),
		None => None
	};
	txn.commit().await?;

	let runtime = &state.support_runtime;
	if queued.is_some() {
		runtime.stream().wake();
	}
	runtime.staff_events().message(&ticket, &line);
	if let Some(whisper) = &whisper {
		runtime.staff_events().message(&ticket, whisper);
	}
	runtime.agent_events().wake(&ticket, "hand_back");
	if let Some(user_id) = contact.user_id
		&& let Some(user) = User::find_by_id(user_id).one(&state.database).await?
	{
		announce_messages(&state, &user, &ticket, vec![line]).await;
		announce_ticket(&state, &user, &ticket).await;
	}
	answer(&state, ticket, true).await
}
