use std::{
	convert::Infallible,
	sync::{Mutex, PoisonError},
	time::Duration
};

use aide::transform::TransformOperation;
use axum::{
	extract::State,
	response::{
		IntoResponse,
		Response,
		sse::{Event, KeepAlive, Sse}
	}
};
use entities::{prelude::User, support_messages, support_test_builds, support_tickets};
use futures::stream;
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use tokio::{
	sync::{
		broadcast::{self, error::RecvError},
		mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel}
	},
	time::{Instant, timeout_at}
};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::{has, perm, roles_of, union},
	support::{
		agent::events::AgentEvents,
		alerts,
		choices::Settled,
		intake::Landing,
		staff::{
			access::{APPEAL, READ_ANY, StaffGate, SupportStaff},
			views::StaffTicketSummary
		},
		tickets
	}
};

const CAPACITY: usize = 1024;
const RECHECK: Duration = Duration::from_secs(60);
pub(in crate::api) const TICKET_REMOVED: &str = "ticket_removed";
pub(in crate::api) const REMOVED_AUDIENCE: &str = "maintainer_ids";
const STREAM_ANY: u64 = READ_ANY | perm::MANAGE_ISSUES;

#[derive(Debug, Clone)]
pub(in crate::api) struct StaffEvent {
	pub(in crate::api) name: &'static str,
	pub(in crate::api) ticket_id: Uuid,
	pub(in crate::api) appeal: bool,
	pub(in crate::api) data: Value
}

pub(in crate::api) struct StaffEvents {
	sender: broadcast::Sender<StaffEvent>,
	agent: AgentEvents,
	opened: UnboundedSender<support_tickets::Model>,
	opened_queue: Mutex<Option<UnboundedReceiver<support_tickets::Model>>>
}

impl StaffEvents {
	pub(in crate::api) fn new(agent: AgentEvents) -> Self {
		let (opened, queue) = unbounded_channel();
		Self {
			sender: broadcast::channel(CAPACITY).0,
			agent,
			opened,
			opened_queue: Mutex::new(Some(queue))
		}
	}

	pub(in crate::api) fn take_opened(
		&self
	) -> Option<UnboundedReceiver<support_tickets::Model>> {
		self.opened_queue
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take()
	}

	pub(in crate::api) fn publish(&self, event: StaffEvent) {
		let _ = self.sender.send(event);
	}

	pub(in crate::api) fn ticket_created(&self, ticket: &support_tickets::Model) {
		self.publish(ticket_event("ticket_created", ticket));
		if let Err(unsent) = self.opened.send(ticket.clone()) {
			self.agent.ticket_created(&unsent.0);
		}
	}

	pub(in crate::api) fn ticket_updated(&self, ticket: &support_tickets::Model) {
		self.publish(ticket_event("ticket_updated", ticket));
	}

	pub(in crate::api) fn test_build_updated(
		&self,
		ticket: &support_tickets::Model,
		build: &support_test_builds::Model
	) {
		self.publish(StaffEvent {
			name: "test_build_updated",
			ticket_id: ticket.id,
			appeal: is_appeal(ticket),
			data: json!({
				"test_build_id": build.id,
				"ticket_id": ticket.id,
				"number": ticket.number,
				"project_id": build.project_id,
				"bad": build.bad,
				"released_at": build.released_at,
				"sent_at": build.sent_at,
			})
		});
	}

	pub(in crate::api) fn message(
		&self,
		ticket: &support_tickets::Model,
		message: &support_messages::Model
	) {
		self.agent.message(ticket, message);
		if message.awaiting_choice {
			return;
		}
		self.publish(StaffEvent {
			name: "message",
			ticket_id: ticket.id,
			appeal: is_appeal(ticket),
			data: json!({
				"ticket_id": ticket.id,
				"number": ticket.number,
				"message_id": message.id,
				"author_kind": message.author_kind,
				"author_user_id": message.author_user_id,
				"internal": message.internal,
				"to_agent": message.to_agent,
				"edited": message.edited_at.is_some(),
				"deleted": message.deleted_at.is_some(),
				"created_at": message.created_at,
			})
		});
	}

	pub(in crate::api) fn messages<'a>(
		&self,
		ticket: &support_tickets::Model,
		rows: impl IntoIterator<Item = &'a support_messages::Model>
	) {
		for row in rows {
			self.message(ticket, row);
		}
	}

	pub(in crate::api::support) fn landing(&self, landing: &Landing) {
		match landing {
			Landing::Added(added) => {
				self.ticket_updated(&added.ticket);
				self.message(&added.ticket, &added.message);
				self.messages(&added.ticket, &added.released);
				self.messages(&added.ticket, &added.lines);
			}
			Landing::FollowUp(follow_up) => {
				if let Some(previous) = &follow_up.previous {
					self.ticket_updated(previous);
				}
				let opening = &follow_up.opening;
				self.ticket_created(&opening.ticket);
				self.message(&opening.ticket, &opening.welcome);
				self.message(&opening.ticket, &opening.first);
				self.messages(&opening.ticket, &opening.greeting);
				self.messages(&opening.ticket, &follow_up.lines);
			}
			Landing::Refused(_) => {}
		}
	}

	pub(in crate::api::support) fn settled(&self, settled: &Settled) {
		for opened in &settled.opened {
			self.ticket_created(&opened.ticket);
			self.messages(&opened.ticket, &opened.rows);
		}
	}

	pub(in crate::api) fn subscribe(&self) -> broadcast::Receiver<StaffEvent> {
		self.sender.subscribe()
	}
}

fn is_appeal(ticket: &support_tickets::Model) -> bool {
	ticket.category.as_deref() == Some(APPEAL)
}

fn ticket_event(name: &'static str, ticket: &support_tickets::Model) -> StaffEvent {
	StaffEvent {
		name,
		ticket_id: ticket.id,
		appeal: is_appeal(ticket),
		data: json!({ "ticket": StaffTicketSummary::of(ticket) })
	}
}

async fn may_see(state: &ApiState, staff: &SupportStaff, event: &StaffEvent) -> bool {
	if event.data.pointer("/alert/kind").and_then(Value::as_str)
		== Some(alerts::ISSUE_ALERT)
		&& let Some(target) = event
			.data
			.pointer("/alert/data/user_id")
			.and_then(Value::as_i64)
	{
		return target == i64::from(staff.user.id);
	}
	if matches!(event.name, "feed_upsert" | "feed_remove") && !staff.full_view() {
		return false;
	}
	if let Some(alert) = event.data.get("alert")
		&& let Some(kind) = alert.get("kind").and_then(Value::as_str)
		&& kind == alerts::ADMIN_ALERT
	{
		return alerts::shown_to(staff, kind, alert.get("data").unwrap_or(&Value::Null));
	}
	if staff.full_view() {
		return staff.sees_appeals()
			|| (!event.appeal && !alert_about_appeal(state, event).await);
	}
	if event.name == TICKET_REMOVED {
		let me = i64::from(staff.user.id);
		return staff.holds(perm::SUPPORT_DEV)
			&& (!event.appeal || staff.sees_appeals())
			&& event
				.data
				.get(REMOVED_AUDIENCE)
				.and_then(Value::as_array)
				.is_some_and(|ids| ids.iter().any(|id| id.as_i64() == Some(me)));
	}
	match tickets::by_id(&state.database, event.ticket_id).await {
		Ok(Some(ticket)) => {
			matches!(
				staff.ticket_access(&state.database, &ticket).await,
				Ok(Some(_))
			)
		}
		_ => false
	}
}

async fn alert_about_appeal(state: &ApiState, event: &StaffEvent) -> bool {
	let Some(data) = event.data.get("alert").and_then(|alert| alert.get("data")) else {
		return false;
	};
	match alerts::about_appeals(&state.database, [(Uuid::nil(), data)]).await {
		Ok(hidden) => !hidden.is_empty(),
		Err(error) => {
			tracing::warn!(%error, "couldn't check an alert's tickets for a support stream");
			true
		}
	}
}

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("supportStaffEvents")
		.summary("Live support updates for the panel")
		.description(
			"A server-sent event stream. Events: `ticket_created` and `ticket_updated` \
			 with `{ticket}`, and `message` with the ticket and message IDs, author and \
			 flags but no content. `feed_upsert` carries one feed item shaped like an \
			 item of `GET /admin/support/feed`, and `feed_remove` carries `{kind, \
			 ticket_id}` or `{kind, id, alert}`. `handover_request` carries `{ticket_id, \
			 number, request_id, requester_id, owner_id}`, and `handover_kept` the same \
			 fields when the owner keeps the ticket. `test_build_updated` carries \
			 `{test_build_id, ticket_id, number, project_id, bad, released_at, \
			 sent_at}`. `ticket_removed` carries `{ticket_id, number}` after a privacy \
			 deletion. `link_approval` carries `{action: opened, message_id, \
			 approval_ids}` or `{action: decided, reply_sent}`. `resync` means updates \
			 were dropped, so reload the queue and the feed. Only tickets the caller \
			 can see are sent. Permissions are checked again every minute, and the \
			 stream ends once the caller loses access. Requires `VIEW_SUPPORT`, \
			 `MANAGE_SUPPORT`, `SUPPORT_DEV` or `MANAGE_ISSUES`; `MANAGE_ISSUES` \
			 alone gets only the issue alerts sent to the caller."
		)
		.tag("support")
}

async fn still_staff(state: &ApiState, staff: &mut SupportStaff) -> bool {
	match User::find_by_id(staff.user.id).one(&state.database).await {
		Ok(Some(user)) if !user.blacklisted => {}
		Ok(_) => return false,
		Err(error) => {
			tracing::warn!(%error, "couldn't recheck a support stream's permissions");
			return false;
		}
	}
	let roles = match roles_of(&state.database, staff.user.id).await {
		Ok(roles) => roles,
		Err(error) => {
			tracing::warn!(%error, "couldn't recheck a support stream's permissions");
			return false;
		}
	};
	let bits = union(&roles);
	if !has(bits, perm::ADMINISTRATOR) && bits & STREAM_ANY == 0 {
		return false;
	}
	staff.bits = bits;
	true
}

struct Listener {
	receiver: broadcast::Receiver<StaffEvent>,
	state: ApiState,
	staff: SupportStaff,
	recheck_at: Instant
}

pub(super) async fn events(
	State(state): State<ApiState>,
	StaffGate(staff): StaffGate<STREAM_ANY>
) -> Response {
	let listener = Listener {
		receiver: state.support_runtime.staff_events().subscribe(),
		state,
		staff,
		recheck_at: Instant::now() + RECHECK
	};
	let updates = stream::unfold(listener, |mut listener| async move {
		loop {
			let received =
				timeout_at(listener.recheck_at, listener.receiver.recv()).await;
			if Instant::now() >= listener.recheck_at {
				if !still_staff(&listener.state, &mut listener.staff).await {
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
			if may_see(&listener.state, &listener.staff, &event).await {
				let mut data = event.data;
				if let Some(fields) = data.as_object_mut() {
					if event.name == TICKET_REMOVED {
						fields.remove(REMOVED_AUDIENCE);
					}
					fields
						.entry("ticket_id")
						.or_insert_with(|| event.ticket_id.to_string().into());
				}
				let sse = Event::default().event(event.name).data(data.to_string());
				return Some((Ok(sse), listener));
			}
		}
	});
	Sse::new(updates)
		.keep_alive(KeepAlive::default())
		.into_response()
}
