use std::{
	collections::{HashMap, HashSet, hash_map::Entry},
	time::Duration
};

use chrono::{DateTime, TimeDelta, Utc};
use entities::{
	prelude::*,
	support_alerts,
	support_issues,
	support_ticket_issues,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	sea_query::Expr
};
use serde_json::{Value, json};
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use crate::api::{
	ApiState,
	admin_alerts,
	permissions::perm,
	support::{
		SupportRuntime,
		copy,
		staff::{
			access::{APPEAL, SupportStaff},
			events::StaffEvent
		},
		stream::Presence
	}
};

pub(in crate::api) const BOT_SERVICE_DOWN: &str = "bot_service_disconnected";
pub(in crate::api) const BOT_GATEWAY_DOWN: &str = "bot_gateway_disconnected";
pub(in crate::api) const NOT_ME_UNLINK: &str = "not_me_unlink";
pub(in crate::api) const DELIVERY_FAILED: &str = "delivery_failed";
pub(in crate::api) const INCIDENT_CANDIDATE: &str = "incident_candidate";
pub(in crate::api) const KB_GAP: &str = "kb_gap";
pub(in crate::api) const AGENT_CAP_PAUSED: &str = "agent_cap_paused";
pub(in crate::api) const AGENT_KILL_SWITCH: &str = "agent_kill_switch";
pub(in crate::api) const AGENT_WATCHDOG: &str = "agent_watchdog";
pub(in crate::api) const AGENT_CIRCUIT_BREAKER: &str = "agent_circuit_breaker";
pub(in crate::api) const AGENT_AUTO_DOWNGRADE: &str = "agent_auto_downgrade";
pub(in crate::api) const AGENT_PACING_STEP: &str = "agent_pacing_step";
pub(in crate::api) const AGENT_KEY_SWITCH: &str = "agent_key_switch";
pub(in crate::api) const AGENT_POOL_EXHAUSTED: &str = "agent_pool_exhausted";
pub(in crate::api) const AGENT_TOKEN_REJECTED: &str = "agent_token_rejected";
pub(in crate::api) const OVERFLOW_RECONFIRM: &str = "incident_overflow_reconfirm";
pub(in crate::api) const RELEASE_CHECKS_FAILING: &str = "release_checks_failing";
pub(in crate::api) const FIXED_VERSION_UNANSWERED: &str = "fixed_version_unanswered";
pub(in crate::api) const AUDIT_RUNS_FAILING: &str = "audit_runs_failing";
pub(in crate::api) const SAFETY_THREAT: &str = "safety_threat";
pub(in crate::api) const GITHUB_FAILING: &str = "github_failing";
pub(in crate::api) const ISSUE_NOT_FILED: &str = "issue_not_filed";
pub(in crate::api) const GITHUB_SUSPENDED: &str = "github_app_suspended";
pub(in crate::api) const ESCALATION_UNREACHABLE: &str = "escalation_unreachable";
pub(in crate::api) const ESCALATION_OVERDUE: &str = "escalation_overdue";
pub(in crate::api) const INCIDENT_FIX_UNREACHED: &str = "incident_fix_unreached";
pub(in crate::api) const INCIDENT_ISSUE_CLOSED: &str = "incident_issue_closed";
pub(in crate::api) const PRIVACY_EDIT_FAILING: &str = "privacy_edit_failing";
pub(in crate::api) const AGENT_CANARY_ROLLBACK: &str = "agent_canary_rollback";
pub(in crate::api) const AGENT_CANARY_EXPIRED: &str = "agent_canary_expired";
pub(in crate::api) const ADMIN_ALERT: &str = "admin_alert";
pub(in crate::api) const ISSUE_ALERT: &str = "issue_alert";
const NOT_IN_FEED: [&str; 1] = [KB_GAP];
const NO_PUSH: [&str; 2] = [KB_GAP, DELIVERY_FAILED];

const CHECK_INTERVAL: Duration = Duration::from_secs(15);
const ISSUE_CANDIDATE_LINKS: usize = 5;
const ISSUE_CANDIDATE_WINDOW: TimeDelta = TimeDelta::hours(24);
const ISSUE_SOURCE: &str = "issue";
const DOWN_AFTER: TimeDelta = TimeDelta::minutes(2);
pub(super) const FEED_UPSERT: &str = "feed_upsert";
pub(super) const FEED_REMOVE: &str = "feed_remove";

pub(super) async fn raise(
	db: &impl ConnectionTrait,
	kind: &str,
	data: Value
) -> Result<support_alerts::Model, DbErr> {
	support_alerts::ActiveModel {
		id: Set(Uuid::now_v7()),
		kind: Set(kind.to_owned()),
		data: Set(data),
		created_at: Set(Utc::now().fixed_offset()),
		resolved_at: Set(None)
	}
	.insert(db)
	.await
}

pub(super) async fn issue_candidate(
	db: &impl ConnectionTrait,
	issue: &support_issues::Model
) -> Result<Option<support_alerts::Model>, DbErr> {
	let since = (Utc::now() - ISSUE_CANDIDATE_WINDOW).fixed_offset();
	let ticket_ids: Vec<Uuid> = SupportTicketIssues::find()
		.select_only()
		.column(support_ticket_issues::Column::TicketId)
		.filter(support_ticket_issues::Column::IssueId.eq(issue.id))
		.filter(support_ticket_issues::Column::CreatedAt.gt(since))
		.order_by_asc(support_ticket_issues::Column::CreatedAt)
		.into_tuple()
		.all(db)
		.await?;
	if ticket_ids.len() < ISSUE_CANDIDATE_LINKS {
		return Ok(None);
	}
	let raised = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(INCIDENT_CANDIDATE))
		.filter(Expr::cust_with_values(
			"support_alerts.data->>'issue_id' = $1",
			[issue.id.to_string()]
		))
		.filter(support_alerts::Column::CreatedAt.gt(since))
		.count(db)
		.await?;
	if raised > 0 {
		return Ok(None);
	}
	let mut numbers: Vec<i64> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Number)
		.filter(support_tickets::Column::Id.is_in(ticket_ids.clone()))
		.into_tuple()
		.all(db)
		.await?;
	numbers.sort_unstable();
	raise(
		db,
		INCIDENT_CANDIDATE,
		json!({
			"source": ISSUE_SOURCE,
			"issue_id": issue.id,
			"ticket_ids": ticket_ids,
			"detail": copy::candidate_detail(&numbers),
			"numbers": numbers,
			"title": issue.title,
			"issue_url": issue.url,
			"project_id": issue.project_id,
		})
	)
	.await
	.map(Some)
}

pub(in crate::api) async fn raise_admin_alert(state: &ApiState, data: Value) {
	match raise(&state.database, ADMIN_ALERT, data).await {
		Ok(alert) => announce(&state.support_runtime, &alert),
		Err(error) => tracing::warn!(%error, "unable to raise an admin alert")
	}
}

pub(super) fn actor_of(data: &Value) -> Option<i32> {
	data.get("actor_user_id")
		.and_then(Value::as_i64)
		.and_then(|id| i32::try_from(id).ok())
}

pub(super) fn shown_to(staff: &SupportStaff, kind: &str, data: &Value) -> bool {
	kind != ADMIN_ALERT
		|| (staff.holds(perm::ADMINISTRATOR) && actor_of(data) != Some(staff.user.id))
}

pub(super) async fn resolve(
	db: &impl ConnectionTrait,
	alert: support_alerts::Model
) -> Result<support_alerts::Model, DbErr> {
	if alert.resolved_at.is_some() {
		return Ok(alert);
	}
	let mut active: support_alerts::ActiveModel = alert.into();
	active.resolved_at = Set(Some(Utc::now().fixed_offset()));
	active.update(db).await
}

pub(super) fn announce(runtime: &SupportRuntime, alert: &support_alerts::Model) {
	if !in_feed(&alert.kind) {
		return;
	}
	runtime.push().alert(alert);
	let (name, data) = if alert.resolved_at.is_some() {
		(
			FEED_REMOVE,
			json!({ "kind": "alert", "id": alert.id, "alert": view(alert) })
		)
	} else {
		(
			FEED_UPSERT,
			json!({ "kind": "alert", "alert": view(alert) })
		)
	};
	runtime.staff_events().publish(StaffEvent {
		name,
		ticket_id: Uuid::nil(),
		appeal: false,
		data
	});
}

pub(super) fn view(alert: &support_alerts::Model) -> Value {
	json!({
		"id": alert.id,
		"kind": alert.kind,
		"data": alert.data,
		"created_at": alert.created_at,
		"resolved_at": alert.resolved_at,
	})
}

pub(super) fn in_feed(kind: &str) -> bool { !NOT_IN_FEED.contains(&kind) }

pub(super) fn pushes(kind: &str) -> bool { !NO_PUSH.contains(&kind) }

pub(super) fn not_in_feed() -> [&'static str; 1] { NOT_IN_FEED }

fn ticket_refs(data: &Value) -> (Vec<Uuid>, Vec<i64>) {
	let single = data.get("ticket_id").and_then(Value::as_str);
	let many = data
		.get("ticket_ids")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(Value::as_str);
	let ids = single
		.into_iter()
		.chain(many)
		.filter_map(|id| Uuid::parse_str(id).ok())
		.collect();
	let numbers = data
		.get("numbers")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(Value::as_i64)
		.collect();
	(ids, numbers)
}

pub(super) async fn about_appeals<'a>(
	db: &impl ConnectionTrait,
	alerts: impl IntoIterator<Item = (Uuid, &'a Value)>
) -> Result<HashSet<Uuid>, DbErr> {
	let refs: Vec<(Uuid, Vec<Uuid>, Vec<i64>)> = alerts
		.into_iter()
		.map(|(id, data)| {
			let (ids, numbers) = ticket_refs(data);
			(id, ids, numbers)
		})
		.filter(|(_, ids, numbers)| !ids.is_empty() || !numbers.is_empty())
		.collect();
	if refs.is_empty() {
		return Ok(HashSet::new());
	}
	let ids: Vec<Uuid> = refs.iter().flat_map(|(_, ids, _)| ids.clone()).collect();
	let numbers: Vec<i64> = refs
		.iter()
		.flat_map(|(_, _, numbers)| numbers.clone())
		.collect();
	let appeals: Vec<(Uuid, i64)> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.column(support_tickets::Column::Number)
		.filter(support_tickets::Column::Category.eq(APPEAL))
		.filter(
			Condition::any()
				.add(support_tickets::Column::Id.is_in(ids))
				.add(support_tickets::Column::Number.is_in(numbers))
		)
		.into_tuple()
		.all(db)
		.await?;
	if appeals.is_empty() {
		return Ok(HashSet::new());
	}
	let appeal_ids: HashSet<Uuid> = appeals.iter().map(|(id, _)| *id).collect();
	let appeal_numbers: HashSet<i64> = appeals.iter().map(|(_, number)| *number).collect();
	Ok(refs
		.into_iter()
		.filter(|(_, ids, numbers)| {
			ids.iter().any(|id| appeal_ids.contains(id))
				|| numbers.iter().any(|number| appeal_numbers.contains(number))
		})
		.map(|(id, ..)| id)
		.collect())
}

fn canary_line(alert: &support_alerts::Model, rest: &str) -> String {
	match alert.data.get("prompt_version").and_then(Value::as_str) {
		Some(version) => format!("The {version} canary {rest}"),
		None => format!("The canary {rest}")
	}
}

pub(super) fn describe(alert: &support_alerts::Model) -> String {
	let number = alert.data.get("number").and_then(Value::as_i64);
	let bot = alert.data.get("bot").and_then(Value::as_str);
	match (alert.kind.as_str(), number, bot) {
		(BOT_SERVICE_DOWN, ..) => "The support bot service is offline.".to_owned(),
		(BOT_GATEWAY_DOWN, _, Some(bot)) => format!("{bot} lost its Discord connection."),
		(BOT_GATEWAY_DOWN, ..) => "A support bot lost its Discord connection.".to_owned(),
		(NOT_ME_UNLINK, ..) =>
			"A player used Not me to unlink a Discord account.".to_owned(),
		(DELIVERY_FAILED, Some(number), _) =>
			format!("A reply on ticket #{number} couldn't be delivered on Discord."),
		(INCIDENT_CANDIDATE, ..)
			if alert.data.get("source").and_then(Value::as_str) == Some(ISSUE_SOURCE) =>
			"Five or more tickets were linked to one issue within a day.".to_owned(),
		(INCIDENT_CANDIDATE, ..) => "The agent spotted a possible incident.".to_owned(),
		(AGENT_CAP_PAUSED, ..) => "The agent paused after reaching a cap.".to_owned(),
		(AGENT_KILL_SWITCH, ..) => "The agent kill switch is on.".to_owned(),
		(AGENT_WATCHDOG, ..) => "The agent watchdog handed off a ticket.".to_owned(),
		(AGENT_CIRCUIT_BREAKER, ..) => "The agent circuit breaker tripped.".to_owned(),
		(AGENT_AUTO_DOWNGRADE, ..) =>
			"A category was moved to draft mode after a quality drop.".to_owned(),
		(AGENT_CANARY_ROLLBACK, ..) => canary_line(
			alert,
			"was rolled back after crossing a quality limit. Everyone is on the live \
			 version again."
		),
		(AGENT_CANARY_EXPIRED, ..) =>
			canary_line(alert, "ran 14 days without being promoted, so it stopped."),
		(AGENT_PACING_STEP, ..) => "Agent pacing stepped down for today.".to_owned(),
		(AGENT_KEY_SWITCH, ..) => "The agent switched to another API key.".to_owned(),
		(AGENT_POOL_EXHAUSTED, ..) => "Every agent API key is used up.".to_owned(),
		(AGENT_TOKEN_REJECTED, ..) => "The backend refused the agent worker's API token. \
		                                Give it the support_agent scope and the \
		                                SUPPORT_AGENT permission."
			.to_owned(),
		(OVERFLOW_RECONFIRM, ..) =>
			"Incident overflow needs to be confirmed again.".to_owned(),
		(RELEASE_CHECKS_FAILING, ..) =>
			"Release checks keep failing for a project.".to_owned(),
		(FIXED_VERSION_UNANSWERED, ..) =>
			"A \"Fixed in which version?\" question has waited 14 days.".to_owned(),
		(AUDIT_RUNS_FAILING, ..) => "Two audit runs in a row failed.".to_owned(),
		(SAFETY_THREAT, Some(number), _) => format!(
			"Ticket #{number} mentions self-harm or a threat. It went to the team with \
			 high priority."
		),
		(ADMIN_ALERT, ..) => admin_alerts::describe(&alert.data),
		(PRIVACY_EDIT_FAILING, ..) => "A GitHub issue still shows a deleted player's \
		                               details. Editing it failed 5 times."
			.to_owned(),
		(GITHUB_FAILING, ..) =>
			"Three GitHub filings or syncs in a row failed.".to_owned(),
		(ISSUE_NOT_FILED, ..) => "A bug issue couldn't be filed on GitHub, so it's \
		                          saved as a draft."
			.to_owned(),
		(GITHUB_SUSPENDED, ..) =>
			"The GitHub app was suspended, so issues can't be filed or synced.".to_owned(),
		(ESCALATION_UNREACHABLE, Some(number), _) =>
			format!("No maintainer can be reached for ticket #{number}."),
		(ESCALATION_OVERDUE, Some(number), _) =>
			format!("The escalation on ticket #{number} has had no answer for 72 h."),
		(INCIDENT_FIX_UNREACHED, ..) =>
			"Some incident tickets still don't have the fix after 14 days.".to_owned(),
		(INCIDENT_ISSUE_CLOSED, ..) =>
			match alert.data.get("title").and_then(Value::as_str) {
				Some(title) => format!(
					"The GitHub issue for \"{title}\" was closed. Mark the incident \
					 fixed once the fix is released."
				),
				None => "An incident's GitHub issue was closed. Mark it fixed once the \
				         fix is released."
					.to_owned()
			},
		_ => "Something in the support feed needs a look.".to_owned()
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Target {
	Service,
	Bot
}

impl Target {
	fn all() -> impl Iterator<Item = Self> {
		[Self::Service, Self::Bot].into_iter()
	}

	fn kind(self) -> &'static str {
		match self {
			Self::Service => BOT_SERVICE_DOWN,
			Self::Bot => BOT_GATEWAY_DOWN
		}
	}

	fn data(self, since: DateTime<Utc>) -> Value {
		match self {
			Self::Service => json!({ "down_since": since }),
			Self::Bot => json!({
				"bot": BOT_NAME,
				"down_since": since,
			})
		}
	}

	fn of(alert: &support_alerts::Model) -> Option<Self> {
		match alert.kind.as_str() {
			BOT_SERVICE_DOWN => Some(Self::Service),
			BOT_GATEWAY_DOWN => Some(Self::Bot),
			_ => None
		}
	}
}

const BOT_NAME: &str = "Polyfrost Support";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
	Up,
	Down(DateTime<Utc>),
	Unknown
}

fn health(
	target: Target,
	service: Presence,
	bot: Presence,
	known_bot: bool,
	started: DateTime<Utc>
) -> Health {
	if !service.connected {
		return match target {
			Target::Service => Health::Down(service.since.unwrap_or(started)),
			Target::Bot => Health::Unknown
		};
	}
	if target == Target::Service {
		return Health::Up;
	}
	match (bot.connected, bot.since) {
		(true, _) => Health::Up,
		(false, Some(since)) => Health::Down(since),
		(false, None) if known_bot => Health::Down(service.since.unwrap_or(started)),
		(false, None) => Health::Unknown
	}
}

fn should_raise(health: Health, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
	match health {
		Health::Down(since) if now - since > DOWN_AFTER => Some(since),
		_ => None
	}
}

async fn load_open(
	db: &impl ConnectionTrait
) -> Result<HashMap<Target, support_alerts::Model>, DbErr> {
	let rows = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.is_in([BOT_SERVICE_DOWN, BOT_GATEWAY_DOWN]))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.order_by_asc(support_alerts::Column::CreatedAt)
		.all(db)
		.await?;
	let mut open = HashMap::new();
	for row in rows {
		if let Some(target) = Target::of(&row) {
			open.entry(target).or_insert(row);
		}
	}
	Ok(open)
}

async fn apply(
	state: &ApiState,
	open: &mut HashMap<Target, support_alerts::Model>,
	target: Target,
	health: Health,
	now: DateTime<Utc>
) -> Result<(), DbErr> {
	let runtime = &state.support_runtime;
	if let Some(since) = should_raise(health, now) {
		if let Entry::Vacant(slot) = open.entry(target) {
			let alert =
				raise(&state.database, slot.key().kind(), slot.key().data(since)).await?;
			announce(runtime, &alert);
			slot.insert(alert);
		}
	} else if health == Health::Up
		&& let Some(alert) = open.remove(&target)
	{
		match resolve(&state.database, alert.clone()).await {
			Ok(resolved) => announce(runtime, &resolved),
			Err(error) => {
				open.insert(target, alert);
				return Err(error);
			}
		}
	}
	Ok(())
}

pub(in crate::api) fn spawn_alert_watcher(state: ApiState) {
	tokio::spawn(async move {
		let started = Utc::now();
		let mut open = None;
		let mut interval = tokio::time::interval(CHECK_INTERVAL);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			let runtime = &state.support_runtime;
			if runtime.cipher().is_err() {
				continue;
			}
			if open.is_none() {
				match load_open(&state.database).await {
					Ok(loaded) => open = Some(loaded),
					Err(error) => {
						tracing::warn!(%error, "unable to load open support alerts");
						continue;
					}
				}
			}
			let Some(open) = open.as_mut() else { continue };
			let hub = runtime.stream();
			let service = hub.service();
			let bot = hub.bot();
			let now = Utc::now();
			for target in Target::all() {
				let known_bot = match target {
					Target::Bot => runtime.bot_user_id().is_some(),
					Target::Service => false
				};
				let health = health(target, service, bot, known_bot, started);
				if let Err(error) = apply(&state, open, target, health, now).await {
					tracing::warn!(%error, kind = target.kind(), "unable to update a support alert");
				}
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, Utc};

	use super::{Health, Target, health, should_raise};
	use crate::api::support::stream::Presence;

	fn presence(connected: bool, minutes_ago: Option<i64>) -> Presence {
		Presence {
			connected,
			since: minutes_ago.map(|minutes| Utc::now() - TimeDelta::minutes(minutes))
		}
	}

	#[test]
	fn the_service_alert_waits_two_minutes() {
		let bot = presence(true, Some(5));
		let started = Utc::now() - TimeDelta::minutes(10);
		let now = Utc::now();
		let short = health(
			Target::Service,
			presence(false, Some(1)),
			bot,
			false,
			started
		);
		assert!(should_raise(short, now).is_none());
		let long = health(
			Target::Service,
			presence(false, Some(3)),
			bot,
			false,
			started
		);
		assert!(should_raise(long, now).is_some());
		let never = health(
			Target::Service,
			presence(false, None),
			bot,
			false,
			started
		);
		assert!(should_raise(never, now).is_some());
		assert_eq!(
			health(
				Target::Service,
				presence(true, Some(3)),
				bot,
				false,
				started
			),
			Health::Up
		);
	}

	#[test]
	fn bot_alerts_need_a_connected_service() {
		let started = Utc::now() - TimeDelta::minutes(10);
		let now = Utc::now();
		let down = presence(false, Some(3));
		let up = presence(true, Some(3));
		let never = presence(false, None);
		let service = presence(true, Some(5));
		assert!(
			should_raise(health(Target::Bot, service, down, true, started), now).is_some()
		);
		assert_eq!(health(Target::Bot, service, up, true, started), Health::Up);
		assert!(
			should_raise(health(Target::Bot, service, never, true, started), now).is_some()
		);
		assert_eq!(
			health(Target::Bot, service, never, false, started),
			Health::Unknown
		);
		let offline = presence(false, Some(5));
		assert_eq!(
			health(Target::Bot, offline, down, true, started),
			Health::Unknown
		);
	}
}
