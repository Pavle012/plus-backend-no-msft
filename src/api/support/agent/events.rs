use std::{convert::Infallible, sync::Arc, time::Duration};

use aide::transform::TransformOperation;
use axum::{
	extract::State,
	response::{
		IntoResponse,
		Response,
		sse::{Event, KeepAlive, Sse}
	}
};
use chrono::{DateTime, FixedOffset};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportAuthorKind},
	support_messages,
	support_tickets
};
use futures::stream;
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use tokio::{
	sync::{
		Notify,
		broadcast::{self, error::RecvError}
	},
	time::{Instant, timeout_at}
};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportResult,
		agent::{
			AgentCaller,
			triage::{Triage, attachment_counts, quiet_window, triage, waiting}
		},
		settings::AgentMode,
		solve_check
	}
};

const CAPACITY: usize = 1024;
const RECHECK: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub(in crate::api) struct AgentEvent {
	name: &'static str,
	category: Option<String>,
	project_ids: Vec<Uuid>,
	triage: Option<(i64, bool)>,
	data: Value
}

#[derive(Clone)]
pub(in crate::api) struct AgentEvents {
	sender: broadcast::Sender<AgentEvent>,
	screen_wake: Arc<Notify>
}

impl AgentEvents {
	pub(in crate::api) fn new() -> Self {
		Self {
			sender: broadcast::channel(CAPACITY).0,
			screen_wake: Arc::new(Notify::new())
		}
	}

	pub(in crate::api) fn screen_wake(&self) -> Arc<Notify> { self.screen_wake.clone() }

	fn publish(&self, name: &'static str, ticket: &support_tickets::Model, data: Value) {
		self.send(name, ticket, None, data);
	}

	fn send(
		&self,
		name: &'static str,
		ticket: &support_tickets::Model,
		triage: Option<(i64, bool)>,
		data: Value
	) {
		if self.sender.receiver_count() == 0 {
			return;
		}
		let _ = self.sender.send(AgentEvent {
			name,
			category: ticket.category.clone(),
			project_ids: ticket.project_ids.clone(),
			triage,
			data
		});
	}

	pub(in crate::api) fn audit(
		&self,
		ticket: &support_tickets::Model,
		event_id: i64,
		kind: &str
	) {
		if ticket.assignment == Some(SupportAssignment::Agent) {
			self.publish(
				"audit",
				ticket,
				json!({
					"ticket_id": ticket.id,
					"number": ticket.number,
					"event_id": event_id,
					"kind": kind,
				})
			);
		}
	}

	pub(in crate::api) fn ticket_created(&self, ticket: &support_tickets::Model) {
		if ticket.assignment == Some(SupportAssignment::Agent)
			&& ticket.greeting_hold_at.is_none()
		{
			self.publish(
				"ticket_created",
				ticket,
				json!({ "ticket_id": ticket.id, "number": ticket.number })
			);
		}
	}

	pub(in crate::api) fn solve_check(&self, ticket: &support_tickets::Model) {
		let Some(check) = solve_check::read(ticket) else {
			return;
		};
		self.publish(
			"solve_check",
			ticket,
			json!({
				"ticket_id": ticket.id,
				"number": ticket.number,
				"choice": check.choice.key(),
			})
		);
	}

	pub(in crate::api) fn message(
		&self,
		ticket: &support_tickets::Model,
		message: &support_messages::Model
	) {
		if message.awaiting_choice || message.deleted_at.is_some() {
			return;
		}
		let agent_owned = ticket.assignment == Some(SupportAssignment::Agent);
		let (name, triage) = if message.to_agent {
			if !agent_owned {
				return;
			}
			("whisper", None)
		} else if message.author_kind == SupportAuthorKind::Contact && !message.internal {
			if !agent_owned
				&& ticket.solve_check.is_none()
				&& ticket.info_gathering_since.is_none()
			{
				return;
			}
			self.screen_wake.notify_one();
			if ticket.greeting_hold_at.is_some() {
				return;
			}
			("message", Some((message.id, ticket.solve_check.is_some())))
		} else {
			return;
		};
		self.send(
			name,
			ticket,
			triage,
			json!({
				"ticket_id": ticket.id,
				"number": ticket.number,
				"message_id": message.id,
				"created_at": message.created_at,
			})
		);
	}

	pub(in crate::api) fn wake(&self, ticket: &support_tickets::Model, reason: &str) {
		if ticket.assignment == Some(SupportAssignment::Agent) {
			self.publish(
				"wake",
				ticket,
				json!({ "ticket_id": ticket.id, "number": ticket.number, "reason": reason })
			);
		}
	}

	pub(in crate::api) fn incident_updated(
		&self,
		ticket: &support_tickets::Model,
		incident_id: Uuid,
		action: &str
	) {
		if ticket.assignment == Some(SupportAssignment::Agent) {
			self.publish(
				"incident_updated",
				ticket,
				json!({
					"ticket_id": ticket.id,
					"number": ticket.number,
					"incident_id": incident_id,
					"action": action,
				})
			);
		}
	}

	fn subscribe(&self) -> broadcast::Receiver<AgentEvent> { self.sender.subscribe() }
}

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentEvents")
		.summary("The agent's event stream")
		.description(
			"A server-sent event stream for the support agent process. Events: \
			 `ticket_created` for agent-owned tickets, `message` for contact messages \
			 on agent-owned tickets and tickets with `solve_check` or \
			 `info_gathering_since` set, `whisper` for whispers on agent-owned tickets, \
			 `solve_check` with the player's `choice` when a player presses Solved and \
			 the check starts, on any ticket, `wake` with `reason` (`hand_back`, \
			 `category_pick`, `snooze_end`, `release`, `resume`, `discarded`, \
			 `test_build_outcome` or `tracked_open`) when the agent gets a ticket, a \
			 snooze or staff pause ends, staff discard the agent's draft or held reply, \
			 a test build result reopens the ticket, or a tracked issue needs the agent \
			 (`tracked_open`: a staff edit or a merge leaves one `open`, a ticket \
			 reopens as it leaves an incident or its draft issue is filed, or something \
			 automatic would have resolved a ticket with one `open`), and \
			 `incident_updated` with `incident_id` and `action` (`join`, `detach`, \
			 `fixed`, `fix_sent`, `update`) for agent-owned tickets in an incident, and \
			 `audit` with `event_id` and `kind` when the daily audit finds a problem on \
			 an agent-owned ticket. Each carries `ticket_id`, `number` and, for \
			 messages, `message_id`; read the content through the ticket route. A \
			 `message` also carries `triage` (`run`, or `classify` for a short message \
			 the ACK/RUN classifier should place) and `ready_at`, when the quiet window \
			 ends and a turn may start. A message that already looks complete (a \
			 question mark, a file, a link, a pasted log or more than 12 words) has no \
			 quiet window, so its `ready_at` is when it was sent, or 13 seconds \
			 later per mclo.gs link, so the linked logs can be imported first. Plain \
			 acknowledgements send no event, except during a Solved check. A \
			 greeting-only ticket sends no `ticket_created` and no `message` while it's \
			 held; its next contact message arrives as `message`. `resync` means events \
			 were dropped, so read `/agent/support/work`. Only tickets whose effective \
			 mode isn't `off` are sent. The token is checked again every minute, and \
			 the stream ends when it's revoked or the agent is turned off. Needs an API \
			 token with the `support_agent` scope and `SUPPORT_AGENT`, and \
			 `X-Agent-Run`."
		)
		.tag("support-agent")
}

struct Listener {
	receiver: broadcast::Receiver<AgentEvent>,
	state: ApiState,
	caller: AgentCaller,
	recheck_at: Instant
}

fn wanted(state: &ApiState, event: &AgentEvent) -> bool {
	state
		.settings
		.get()
		.support_agent
		.effective_mode(event.category.as_deref(), &event.project_ids)
		!= AgentMode::Off
}

async fn placed(
	state: &ApiState,
	message_id: i64
) -> SupportResult<Option<(Triage, Option<DateTime<FixedOffset>>)>> {
	let cipher = state.support_runtime.cipher()?;
	let Some(message) = SupportMessages::find_by_id(message_id)
		.one(&state.database)
		.await?
	else {
		return Ok(None);
	};
	let files = attachment_counts(&state.database, vec![message_id]).await?;
	let text = cipher.decrypt(&message.content)?;
	let attached = files.get(&message_id).copied().unwrap_or(0);
	let ready_at = waiting(&state.database, cipher, message.ticket_id, true)
		.await?
		.ready_at(&state.settings.get().support_agent);
	Ok(Some((triage(&text, attached), ready_at)))
}

async fn shaped(state: &ApiState, event: AgentEvent) -> Option<Value> {
	let mut data = event.data;
	let Some((message_id, checking)) = event.triage else {
		return Some(data);
	};
	let (placed, ready_at) = match placed(state, message_id).await {
		Ok(Some((placed, ready_at))) => (Some(placed), ready_at),
		Ok(None) => (None, None),
		Err(error) => {
			tracing::warn!(%error, message_id, "couldn't triage a message for the agent");
			(Some(Triage::Run), None)
		}
	};
	if placed == Some(Triage::Ack) && !checking {
		return None;
	}
	if let Value::Object(map) = &mut data {
		map.insert("triage".to_owned(), json!(placed));
		let ready_at = ready_at.or_else(|| {
			let at = serde_json::from_value::<DateTime<FixedOffset>>(
				map.get("created_at")?.clone()
			)
			.ok()?;
			Some(at + quiet_window(&state.settings.get().support_agent))
		});
		if let Some(ready_at) = ready_at {
			map.insert("ready_at".to_owned(), json!(ready_at));
		}
	}
	Some(data)
}

pub(super) async fn events(
	State(state): State<ApiState>,
	caller: AgentCaller
) -> Response {
	let listener = Listener {
		receiver: state.support_runtime.agent_events().subscribe(),
		state,
		caller,
		recheck_at: Instant::now() + RECHECK
	};
	let updates = stream::unfold(listener, |mut listener| async move {
		loop {
			let received =
				timeout_at(listener.recheck_at, listener.receiver.recv()).await;
			if Instant::now() >= listener.recheck_at {
				if listener.caller.check(&listener.state).await.is_err() {
					return None;
				}
				listener.recheck_at = Instant::now() + RECHECK;
			}
			let event = match received {
				Ok(Ok(event)) => event,
				Ok(Err(RecvError::Lagged(_))) => {
					let resync = Event::default().event("resync").data("{}");
					return Some((Ok::<_, Infallible>(resync), listener));
				}
				Ok(Err(RecvError::Closed)) => return None,
				Err(_) => continue
			};
			if wanted(&listener.state, &event) {
				let name = event.name;
				let Some(data) = shaped(&listener.state, event).await else {
					continue;
				};
				let sse = Event::default().event(name).data(data.to_string());
				return Some((Ok(sse), listener));
			}
		}
	});
	Sse::new(updates)
		.keep_alive(KeepAlive::default())
		.into_response()
}
