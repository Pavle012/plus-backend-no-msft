use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportIssueState,
		SupportMessageDelivery,
		SupportResolution,
		SupportTicketStatus
	},
	support_events,
	support_issues,
	support_messages,
	support_projects,
	support_ticket_issues,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	Set,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		settings::Settings,
		support::{
			SupportError,
			SupportResult,
			agent::{
				AgentCaller,
				AgentTicketPath,
				drafts::{self, Act},
				fanout,
				handoff::{Handoff, Outcome, hand_off},
				require_category,
				require_on,
				tracked,
				triage::covered_since,
				turns::{category_stop, gathering_only, hold_turn}
			},
			contacts,
			copy,
			discord,
			events,
			held::LINK_APPROVAL,
			incidents,
			macros::MacroActions,
			messages,
			persona,
			player::{announce_messages, announce_ticket},
			releases,
			reviews,
			rules,
			snooze::{self, SnoozeRelease},
			staff::tickets::{
				clean_language,
				clean_tags,
				detail_for,
				has_filed_issue,
				validate_resolution
			},
			tickets
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const ACTION: &str = "update";
const WORKAROUND: &str = "workaround";
const MAX_NOTE_LINES: usize = 40;
const BY_AGENT: &str = "agent";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Fields {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	category: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	project_ids: Option<Vec<Uuid>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	tags: Option<Vec<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	language: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	priority: Option<i16>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	status: Option<SupportTicketStatus>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	resolution: Option<SupportResolution>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	resolution_detail: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	agent_notes: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	snoozed_until: Option<DateTime<FixedOffset>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	snooze_release: Option<SnoozeRelease>
}

impl Fields {
	fn notes_only(&self) -> bool {
		self.category.is_none()
			&& self.project_ids.is_none()
			&& self.tags.is_none()
			&& self.language.is_none()
			&& self.priority.is_none()
			&& self.status.is_none()
			&& self.resolution.is_none()
			&& self.resolution_detail.is_none()
			&& self.snoozed_until.is_none()
			&& self.snooze_release.is_none()
	}

	fn finishes_check(&self) -> bool {
		self.category.is_none()
			&& self.project_ids.is_none()
			&& self.tags.is_none()
			&& self.language.is_none()
			&& self.priority.is_none()
			&& !self.snoozing()
			&& matches!(
				self.status,
				Some(SupportTicketStatus::Resolved | SupportTicketStatus::OnHold)
			)
	}

	fn without_notes(&self) -> Self {
		Self {
			agent_notes: None,
			..self.clone()
		}
	}

	fn snoozing(&self) -> bool {
		self.snoozed_until.is_some() || self.snooze_release.is_some()
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentUpdate {
	turn_id: Uuid,
	#[serde(flatten)]
	fields: Fields
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Updated {
	status: SupportTicketStatus,
	drafted: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	waiting: Option<&'static str>
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportAgentTicket")
		.summary("Change the ticket's fields as the agent")
		.description(
			"`priority` can only be raised. `status` is `pending`, `on_hold` or \
			 `resolved`; `on_hold` needs `snoozed_until` or `snooze_release`, every \
			 unfinished tracked issue waiting on a release, or puts back a ticket the \
			 Solved check took off hold. With tracked issues (`support_agent_issues`), \
			 `resolved` needs every one `done`, and `on_hold` and `pending` need none \
			 `open` (`422 issues_open` names them). `pending` is also refused while \
			 every unfinished one waits on a release (`422 issues_waiting_release`: use \
			 `on_hold`). Tracked issues never set either one themselves. `resolved` \
			 needs a `resolution`: `fixed`, `answered`, `user_error`, `third_party_mod` \
			 (with `resolution_detail`), `player_setup`, `self_resolved`, `bug_filed` \
			 (with a filed linked issue), and `not_support`, `unsupported` or \
			 `wont_fix` only after a reply that used a macro setting them (or \
			 `wont_fix` when a linked issue closed as not planned). A ticket tagged \
			 `workaround` resolves only as `bug_filed` (`422 workaround`). \
			 `self_resolved` needs a player message this turn covers (`422 \
			 not_confirmed`). `agent_notes` is at most 40 lines. While gathering info \
			 only `agent_notes` is allowed (`409 gathering_only`). On a ticket a person \
			 owns, a Solved check may only resolve it or put it back on hold, with \
			 `agent_notes` (`409 not_agent_owned` otherwise). In shadow and draft modes \
			 the other fields wait with the turn's draft, and `409 reply_first` until \
			 the turn has one. An update that gives an uncategorised ticket its \
			 category doesn't wait, unless it also changes the status or a snooze. In \
			 `send` mode, when the turn's reply is held for link approval, the other \
			 fields wait with it and apply once it goes out (`waiting: link_approval`); \
			 they're dropped with it if it never does, and if one stops passing these \
			 checks before then, only that change is dropped. Once the turn's reply is \
			 dropped or discarded, the turn can only change `agent_notes` (`409 \
			 reply_discarded`). `409 turn_stale` when the turn no longer holds the \
			 ticket."
		)
		.tag("support-agent")
}

fn agent_resolution(resolution: SupportResolution) -> bool {
	matches!(
		resolution,
		SupportResolution::Fixed
			| SupportResolution::Answered
			| SupportResolution::UserError
			| SupportResolution::ThirdPartyMod
			| SupportResolution::PlayerSetup
			| SupportResolution::SelfResolved
			| SupportResolution::BugFiled
			| SupportResolution::NotSupport
			| SupportResolution::Unsupported
			| SupportResolution::WontFix
	)
}

fn macro_only(resolution: SupportResolution) -> bool {
	matches!(
		resolution,
		SupportResolution::NotSupport
			| SupportResolution::Unsupported
			| SupportResolution::WontFix
	)
}

pub(super) fn check_issue_resolution(resolution: SupportResolution) -> SupportResult<()> {
	if !agent_resolution(resolution) {
		return Err(SupportError::invalid("The agent can't use that resolution"));
	}
	Ok(())
}

fn note_lines(notes: &str) -> usize { notes.lines().count() }

fn check(settings: &Settings, fields: &mut Fields) -> SupportResult<()> {
	if let Some(category) = &fields.category
		&& !settings.support.categories.contains(category)
	{
		return Err(SupportError::invalid(format!(
			"Unknown category {category}. Categories: {}",
			settings.support.categories.join(", ")
		)));
	}
	if let Some(priority) = fields.priority
		&& !(0..=1).contains(&priority)
	{
		return Err(SupportError::invalid("priority is 0 (normal) or 1 (high)"));
	}
	if let Some(tags) = fields.tags.take() {
		fields.tags = Some(clean_tags(tags)?);
	}
	if let Some(language) = fields.language.take() {
		fields.language = clean_language(Some(language))?;
	}
	if let Some(status) = fields.status
		&& !matches!(
			status,
			SupportTicketStatus::Pending
				| SupportTicketStatus::OnHold
				| SupportTicketStatus::Resolved
		) {
		return Err(SupportError::invalid(
			"status can only be pending, on_hold or resolved"
		));
	}
	fields.resolution_detail = fields
		.resolution_detail
		.take()
		.map(|detail| detail.trim().to_owned())
		.filter(|detail| !detail.is_empty());
	match (fields.status, fields.resolution) {
		(Some(SupportTicketStatus::Resolved), None) =>
			return Err(SupportError::invalid(
				"resolution is required to resolve a ticket"
			)),
		(status, Some(_)) if status != Some(SupportTicketStatus::Resolved) =>
			return Err(SupportError::invalid("A resolution needs status resolved")),
		_ => {}
	}
	if let Some(resolution) = fields.resolution {
		check_issue_resolution(resolution)?;
		validate_resolution(resolution, fields.resolution_detail.as_deref())?;
	}
	if let Some(notes) = &fields.agent_notes {
		if note_lines(notes) > MAX_NOTE_LINES {
			return Err(SupportError::unprocessable(
				"too_long",
				"agent_notes is at most 40 lines"
			));
		}
		if notes.chars().count() > settings.support.limits.max_message_chars {
			return Err(SupportError::unprocessable(
				"too_long",
				"agent_notes is too long"
			));
		}
	}
	if fields.snoozed_until.is_some() && fields.snooze_release.is_some() {
		return Err(SupportError::invalid(
			"Snooze until a time or until a release, not both"
		));
	}
	if fields
		.snoozed_until
		.is_some_and(|until| until <= Utc::now())
	{
		return Err(SupportError::invalid("snoozed_until must be in the future"));
	}
	if fields.snoozing()
		&& fields
			.status
			.is_some_and(|status| status != SupportTicketStatus::OnHold)
	{
		return Err(SupportError::invalid("A snoozed ticket stays on hold"));
	}
	Ok(())
}

async fn macro_allows(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	resolution: SupportResolution
) -> SupportResult<bool> {
	let last = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(
			support_messages::Column::AuthorKind
				.is_in([SupportAuthorKind::Agent, SupportAuthorKind::Auto])
		)
		.filter(support_messages::Column::ToAgent.eq(false))
		.filter(
			support_messages::Column::Internal
				.eq(false)
				.or(support_messages::Column::DraftState.is_not_null())
		)
		// A sent draft keeps its id, so only the time it went out orders it.
		.order_by_desc(support_messages::Column::CreatedAt)
		.order_by_desc(support_messages::Column::Id)
		.one(db)
		.await?;
	let Some(macro_id) = last.and_then(|message| message.macro_id) else {
		return Ok(false);
	};
	let Some(found) = SupportMacros::find_by_id(macro_id).one(db).await? else {
		return Ok(false);
	};
	let actions: MacroActions = serde_json::from_value(found.actions).unwrap_or_default();
	Ok(actions.resolution == Some(resolution))
}

async fn player_wrote(db: &impl ConnectionTrait, ticket_id: Uuid) -> SupportResult<bool> {
	let mut select = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null());
	if let Some(since) = covered_since(db, ticket_id).await? {
		select = select.filter(support_messages::Column::CreatedAt.gt(since));
	}
	Ok(select.count(db).await? > 0)
}

async fn closed_not_planned(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> SupportResult<bool> {
	let linked = SupportTicketIssues::find()
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket_id))
		.filter(support_issues::Column::State.eq(SupportIssueState::ClosedNotPlanned))
		.count(db)
		.await?;
	Ok(linked > 0)
}

async fn solve_check_took_off_hold(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> SupportResult<bool> {
	if ticket.solve_check.is_none() {
		return Ok(false);
	}
	let last = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq("status"))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?;
	Ok(last.is_some_and(|event| {
		event.data.get("from").and_then(Value::as_str) == Some("on_hold")
	}))
}

fn tracked_gate(
	moving: Option<SupportTicketStatus>,
	holding: bool,
	tracked: &tracked::Open
) -> SupportResult<()> {
	if moving == Some(SupportTicketStatus::Resolved) && !tracked.not_done.is_empty() {
		return Err(SupportError::unprocessable(
			"issues_open",
			format!(
				"Tracked issues aren't done: {}. Mark each done with a resolution \
				 (support_agent_issues) before resolving the ticket",
				tracked.not_done.join(", ")
			)
		));
	}
	if moving == Some(SupportTicketStatus::Pending) {
		if !tracked.open.is_empty() {
			return Err(SupportError::unprocessable(
				"issues_open",
				format!(
					"Tracked issues are still open: {}. An open issue keeps the ticket \
					 open: answer it, or set it waiting_player or waiting_release, \
					 before setting the ticket pending",
					tracked.open.join(", ")
				)
			));
		}
		if tracked.release_only {
			return Err(SupportError::unprocessable(
				"issues_waiting_release",
				"Every unfinished tracked issue waits on a release. Put the ticket \
				 on_hold instead: it wakes with the release"
			));
		}
	}
	if holding && !tracked.open.is_empty() {
		return Err(SupportError::unprocessable(
			"issues_open",
			format!(
				"Tracked issues are still open: {}. Answer those first, or set them \
				 waiting_player or waiting_release, before putting the ticket on hold",
				tracked.open.join(", ")
			)
		));
	}
	Ok(())
}

async fn check_against(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	fields: &Fields
) -> SupportResult<()> {
	if let Some(priority) = fields.priority
		&& priority < ticket.priority
	{
		return Err(SupportError::invalid("The agent can only raise priority"));
	}
	if let Some(ids) = &fields.project_ids {
		let found = SupportProjects::find()
			.filter(support_projects::Column::Id.is_in(ids.clone()))
			.count(db)
			.await?;
		if found != ids.len() as u64 {
			return Err(SupportError::invalid("Unknown project in project_ids"));
		}
	}
	let moving = fields.status.filter(|status| *status != ticket.status);
	if moving.is_some() && ticket.status == SupportTicketStatus::Resolved {
		return Err(SupportError::conflict(
			"resolved",
			"The agent can't reopen a resolved ticket"
		));
	}
	if (fields.snoozing() || moving.is_some())
		&& ticket.status == SupportTicketStatus::Closed
	{
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	let tracked = tracked::unfinished(db, ticket.id).await?;
	tracked_gate(
		moving,
		fields.snoozing() || moving == Some(SupportTicketStatus::OnHold),
		&tracked
	)?;
	if moving == Some(SupportTicketStatus::OnHold)
		&& !fields.snoozing()
		&& !tracked.release_only
		&& !solve_check_took_off_hold(db, ticket).await?
	{
		return Err(SupportError::invalid(
			"on_hold needs a snooze, unfinished tracked issues that all wait on a \
			 release, or a ticket the Solved check took off hold"
		));
	}
	let workaround = fields
		.tags
		.as_ref()
		.unwrap_or(&ticket.tags)
		.iter()
		.any(|tag| tag == WORKAROUND);
	if workaround
		&& fields
			.resolution
			.is_some_and(|resolution| resolution != SupportResolution::BugFiled)
	{
		return Err(SupportError::unprocessable(
			"workaround",
			"A workaround on our bug isn't a fix: resolve it as bug_filed once the \
			 issue is filed"
		));
	}
	match fields.resolution {
		Some(SupportResolution::BugFiled) if !has_filed_issue(db, ticket.id).await? =>
			Err(SupportError::unprocessable(
				"no_issue",
				"Link a filed issue before resolving as bug filed"
			)),
		Some(SupportResolution::WontFix)
			if !macro_allows(db, ticket.id, SupportResolution::WontFix).await?
				&& !closed_not_planned(db, ticket.id).await? =>
			Err(SupportError::invalid(
				"wont_fix needs a macro reply that sets it, or an issue closed as not \
				 planned"
			)),
		Some(resolution)
			if resolution != SupportResolution::WontFix
				&& macro_only(resolution)
				&& !macro_allows(db, ticket.id, resolution).await? =>
			Err(SupportError::invalid(
				"That resolution needs a macro reply that sets it"
			)),
		_ => Ok(())
	}
}

pub(super) struct Applied {
	pub(super) ticket: support_tickets::Model,
	pub(super) lines: Vec<support_messages::Model>
}

pub(super) async fn release_target(
	db: &impl ConnectionTrait,
	release: &SnoozeRelease
) -> SupportResult<SnoozeRelease> {
	let target = releases::target(
		db,
		release.project_id,
		release.mod_id.clone(),
		&release.version
	)
	.await?;
	Ok(SnoozeRelease {
		project_id: target.project.id,
		mod_id: target.mod_id,
		version: target.version
	})
}

async fn move_status(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	to: SupportTicketStatus
) -> SupportResult<support_tickets::Model> {
	let from = ticket.status;
	if from == to {
		return Ok(ticket);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(to);
	active.updated_at = Set(Utc::now().fixed_offset());
	active.pending_since = Set(None);
	active.reminded_at = Set(None);
	active.greeting_hold_at = Set(None);
	let moved = active.update(db).await?;
	events::write(
		db,
		moved.id,
		None,
		"status",
		json!({ "from": from, "to": to, "reason": BY_AGENT })
	)
	.await?;
	Ok(moved)
}

pub(super) async fn apply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket: support_tickets::Model,
	mut fields: Fields,
	run_id: Option<Uuid>
) -> SupportResult<Applied> {
	check(settings, &mut fields)?;
	check_against(db, &ticket, &fields).await?;
	if let Some(release) = fields.snooze_release.take() {
		fields.snooze_release = Some(release_target(db, &release).await?);
	}
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.clone().into();
	let mut changed = false;
	let category_before = ticket.category.clone();
	let project_before = ticket.project_ids.first().copied();
	let by = json!({ "by": BY_AGENT, "run_id": run_id });
	let write = |kind: &'static str, from: Value, to: Value| {
		let mut data = json!({ "from": from, "to": to });
		if let (Some(data), Some(by)) = (data.as_object_mut(), by.as_object()) {
			data.extend(by.clone());
		}
		(kind, data)
	};
	let mut pending_events = Vec::new();
	if let Some(category) = fields
		.category
		.clone()
		.filter(|category| ticket.category.as_ref() != Some(category))
	{
		pending_events.push(write("category", json!(ticket.category), json!(category)));
		active.category = Set(Some(category));
		changed = true;
	}
	if let Some(ids) = fields
		.project_ids
		.clone()
		.filter(|ids| *ids != ticket.project_ids)
	{
		pending_events.push(write("project", json!(ticket.project_ids), json!(ids)));
		active.project_ids = Set(ids);
		changed = true;
	}
	if let Some(tags) = fields.tags.clone().filter(|tags| *tags != ticket.tags) {
		pending_events.push(write("tag", json!(ticket.tags), json!(tags)));
		active.tags = Set(tags);
		changed = true;
	}
	if let Some(language) = fields
		.language
		.clone()
		.filter(|language| ticket.language.as_ref() != Some(language))
	{
		pending_events.push(write("language", json!(ticket.language), json!(language)));
		active.language = Set(Some(language));
		changed = true;
	}
	if let Some(priority) = fields
		.priority
		.filter(|priority| *priority > ticket.priority)
	{
		pending_events.push(write("priority", json!(ticket.priority), json!(priority)));
		active.priority = Set(priority);
		changed = true;
	}
	if let Some(notes) = &fields.agent_notes {
		active.agent_notes = Set(Some(cipher.encrypt(notes.trim())));
		active.agent_notes_updated_at = Set(Some(now));
		changed = true;
	}
	for (kind, data) in pending_events {
		events::write(db, ticket.id, None, kind, data).await?;
	}
	let mut ticket = if changed {
		active.updated_at = Set(now);
		active.update(db).await?
	} else {
		ticket
	};
	// Before any status change, so a ticket that needs a person isn't resolved.
	if (ticket.category != category_before
		|| ticket.project_ids.first().copied() != project_before)
		&& ticket.assignment == Some(SupportAssignment::Agent)
		&& ticket.status != SupportTicketStatus::Resolved
		&& let Some(reason) =
			category_stop(db, &settings.support_agent, &ticket, category_before.is_none()).await?
	{
		let outcome = hand_off(db, cipher, ticket, Handoff {
			reason,
			note: None,
			run_id,
			turn_id: None,
			extra: json!({ "by": "backend" })
		})
		.await?;
		return Ok(match outcome {
			Outcome::Handed { ticket, line, .. } => Applied {
				ticket,
				lines: vec![*line]
			},
			Outcome::Stopped(ticket) | Outcome::Skipped(ticket) => Applied {
				ticket,
				lines: Vec::new()
			}
		});
	}
	if fields.snoozing() {
		let until = fields.snoozed_until;
		let release = fields.snooze_release.as_ref();
		events::write(db, ticket.id, None, snooze::EVENT_KIND, {
			let mut data = snooze::set_event(until, release);
			if let Some(data) = data.as_object_mut() {
				data.insert("by".to_owned(), json!(BY_AGENT));
			}
			data
		})
		.await?;
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.snoozed_until = Set(until);
		active.snooze_release = Set(release.map(SnoozeRelease::stored));
		active.updated_at = Set(now);
		ticket = active.update(db).await?;
	}
	let target = if fields.snoozing() {
		Some(SupportTicketStatus::OnHold)
	} else {
		fields.status
	};
	let mut lines = Vec::new();
	match target {
		Some(SupportTicketStatus::Resolved) => {
			let resolution = fields.resolution.ok_or_else(|| {
				SupportError::invalid("resolution is required to resolve a ticket")
			})?;
			if ticket.status != SupportTicketStatus::Resolved {
				ticket = tickets::resolve(
					db,
					ticket,
					resolution,
					detail_for(resolution, fields.resolution_detail.clone()),
					None,
					BY_AGENT
				)
				.await?;
				reviews::sample_resolved(db, &settings.support_agent, &ticket).await?;
				let contact = contacts::by_id(db, ticket.contact_id)
					.await?
					.ok_or(SupportError::NotFound)?;
				let in_game = copy::persona_solved(persona::name(&ticket));
				let on_discord = if resolution == SupportResolution::BugFiled {
					copy::BUG_FILED_SOLVED
				} else {
					copy::MARKED_SOLVED
				};
				lines.push(messages::system_line(db, cipher, ticket.id, &in_game).await?);
				discord::solved_line(db, cipher, &contact, &ticket, on_discord, true)
					.await?;
			}
		}
		Some(to) => {
			ticket = move_status(db, ticket, to).await?;
		}
		None => {}
	}
	Ok(Applied { ticket, lines })
}

pub(super) async fn apply_queued(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket: support_tickets::Model,
	fields: Fields,
	run_id: Option<Uuid>
) -> SupportResult<Applied> {
	let kept = still_valid(db, settings, &ticket, &fields).await;
	if kept == Fields::default() {
		return Ok(Applied {
			ticket,
			lines: Vec::new()
		});
	}
	apply(db, cipher, settings, ticket, kept, run_id).await
}

async fn passes(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket: &support_tickets::Model,
	fields: &Fields
) -> bool {
	let mut checked = fields.clone();
	if check(settings, &mut checked).is_err()
		|| check_against(db, ticket, &checked).await.is_err()
	{
		return false;
	}
	match &checked.snooze_release {
		Some(release) => release_target(db, release).await.is_ok(),
		None => true
	}
}

async fn still_valid(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket: &support_tickets::Model,
	fields: &Fields
) -> Fields {
	let groups: [fn(&mut Fields, &Fields); 7] = [
		|to, from| to.category = from.category.clone(),
		|to, from| to.project_ids = from.project_ids.clone(),
		|to, from| to.tags = from.tags.clone(),
		|to, from| to.language = from.language.clone(),
		|to, from| to.priority = from.priority,
		|to, from| {
			to.status = from.status;
			to.resolution = from.resolution;
			to.resolution_detail = from.resolution_detail.clone();
			to.snoozed_until = from.snoozed_until;
			to.snooze_release = from.snooze_release.clone();
		},
		|to, from| to.agent_notes = from.agent_notes.clone()
	];
	let mut kept = Fields::default();
	for group in groups {
		let mut candidate = kept.clone();
		group(&mut candidate, fields);
		if candidate != kept && passes(db, settings, ticket, &candidate).await {
			kept = candidate;
		}
	}
	kept
}

async fn held_reply(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	since: DateTime<FixedOffset>
) -> SupportResult<Option<support_messages::Model>> {
	Ok(SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(support_messages::Column::Delivery.eq(SupportMessageDelivery::Held))
		.filter(support_messages::Column::DraftState.is_null())
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::CreatedAt.gte(since))
		.order_by_desc(support_messages::Column::Id)
		.one(db)
		.await?)
}

async fn reply_dropped(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	since: DateTime<FixedOffset>
) -> SupportResult<bool> {
	Ok(SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(support_messages::Column::ToAgent.eq(false))
		.filter(support_messages::Column::Delivery.eq(SupportMessageDelivery::Dropped))
		.filter(support_messages::Column::DraftState.is_null())
		.filter(support_messages::Column::CreatedAt.gte(since))
		.count(db)
		.await?
		> 0)
}

fn reply_discarded() -> SupportError {
	SupportError::conflict(
		"reply_discarded",
		"This turn's reply was dropped, so only agent_notes can change now"
	)
}

pub(super) async fn wait_with(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket: support_tickets::Model,
	fields: &Fields,
	message: &support_messages::Model,
	run_id: Uuid
) -> SupportResult<Applied> {
	let mut later = fields.without_notes();
	check_against(db, &ticket, &later).await?;
	if let Some(release) = &later.snooze_release {
		later.snooze_release = Some(release_target(db, release).await?);
	}
	let applied = if fields.agent_notes.is_some() {
		let notes = Fields {
			agent_notes: fields.agent_notes.clone(),
			..Fields::default()
		};
		apply(db, cipher, settings, ticket, notes, Some(run_id)).await?
	} else {
		Applied {
			ticket,
			lines: Vec::new()
		}
	};
	drafts::queue(db, message, json!({ "kind": ACTION, "fields": later })).await?;
	Ok(applied)
}

/// The resolve a reply's macro makes when the agent sends it with
/// `macro_resolve`. The macro may only resolve: tags and requests are left to
/// the agent's own update.
pub(super) async fn macro_resolve(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket: &support_tickets::Model,
	actions: &MacroActions
) -> SupportResult<Fields> {
	let Some(resolution) = actions.resolution else {
		return Err(SupportError::invalid(
			"That macro doesn't resolve the ticket"
		));
	};
	if !actions.tags.is_empty() || !actions.requests.is_empty() {
		return Err(SupportError::invalid(
			"macro_resolve takes a macro whose only action is resolving"
		));
	}
	if ticket.assignment != Some(SupportAssignment::Agent) {
		return Err(if ticket.info_gathering_since.is_some() {
			gathering_only()
		} else {
			SupportError::conflict("not_agent_owned", "The agent doesn't own this ticket")
		});
	}
	if resolution == SupportResolution::SelfResolved
		&& !player_wrote(db, ticket.id).await?
	{
		return Err(SupportError::unprocessable(
			"not_confirmed",
			"self_resolved needs the player to say the problem stopped"
		));
	}
	let mut fields = Fields {
		status: Some(SupportTicketStatus::Resolved),
		resolution: Some(resolution),
		resolution_detail: actions.resolution_detail.clone(),
		..Fields::default()
	};
	check(settings, &mut fields)?;
	Ok(fields)
}

pub(super) async fn put(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentUpdate>
) -> SupportResult<Json<Updated>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let mut fields = body.fields;
	check(&settings, &mut fields)?;
	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, body.turn_id).await?;
	let ticket = held.ticket;
	let checking = ticket.solve_check.is_some()
		&& ticket.info_gathering_since.is_none()
		&& fields.finishes_check();
	if ticket.assignment != Some(SupportAssignment::Agent)
		&& !fields.notes_only()
		&& !checking
	{
		return Err(if ticket.info_gathering_since.is_some() {
			gathering_only()
		} else {
			SupportError::conflict("not_agent_owned", "The agent doesn't own this ticket")
		});
	}
	let mode = require_on(&settings, &ticket)?;
	let moves = fields.status.is_some()
		|| fields.resolution.is_some()
		|| fields.snoozed_until.is_some()
		|| fields.snooze_release.is_some();
	if moves && ticket.assignment == Some(SupportAssignment::Agent) {
		require_category(&settings, &ticket, mode)?;
	}
	if fields.resolution == Some(SupportResolution::SelfResolved)
		&& !player_wrote(&txn, ticket.id).await?
	{
		return Err(SupportError::unprocessable(
			"not_confirmed",
			"self_resolved needs the player to say the problem stopped. Ask for a new \
			 log instead."
		));
	}
	let category_before = ticket.category.clone();
	let projects_before = ticket.project_ids.clone();
	let mut drafted = false;
	let mut waiting = None;
	// Only a set category says which mode the ticket is in, so it can't wait for a
	// draft written under another one.
	let sorts = ticket.category.is_none() && fields.category.is_some() && !moves;
	let applied = if fields.notes_only() || sorts {
		apply(&txn, cipher, &settings, ticket, fields, Some(caller.run_id)).await?
	} else {
		match drafts::act(&txn, mode, &held.turn).await? {
			Act::Now => match held_reply(&txn, ticket.id, held.turn.started_at).await? {
				Some(reply) => {
					waiting = Some(LINK_APPROVAL);
					wait_with(
						&txn,
						cipher,
						&settings,
						ticket,
						&fields,
						&reply,
						caller.run_id
					)
					.await?
				}
				None => {
					if reply_dropped(&txn, ticket.id, held.turn.started_at).await? {
						return Err(reply_discarded());
					}
					apply(&txn, cipher, &settings, ticket, fields, Some(caller.run_id))
						.await?
				}
			},
			Act::Draft(draft) => {
				drafted = true;
				wait_with(
					&txn,
					cipher,
					&settings,
					ticket,
					&fields,
					&draft,
					caller.run_id
				)
				.await?
			}
		}
	};
	txn.commit().await?;
	let ticket = applied.ticket;
	let runtime = &state.support_runtime;
	runtime.stream().wake();
	runtime.staff_events().ticket_updated(&ticket);
	runtime
		.staff_events()
		.messages(&ticket, applied.lines.iter());
	if !applied.lines.is_empty()
		&& let Some(contact) = contacts::by_id(&state.database, ticket.contact_id).await?
		&& let Some(user_id) = contact.user_id
		&& let Some(user) = User::find_by_id(user_id).one(&state.database).await?
	{
		announce_messages(&state, &user, &ticket, applied.lines).await;
		announce_ticket(&state, &user, &ticket).await;
	}
	if ticket.category != category_before || ticket.project_ids != projects_before {
		fanout::release_if_off(&state, ticket.id).await;
	}
	if category_before.is_none() && ticket.category.is_some() {
		rules::run_for_first_category(&state, ticket.id).await;
		tokio::spawn({
			let state = state.clone();
			async move { incidents::recheck(&state, ticket.id, None).await }
		});
		let solved = tickets::by_id(&state.database, ticket.id)
			.await?
			.is_some_and(|now| now.status == SupportTicketStatus::Resolved);
		if solved && ticket.status != SupportTicketStatus::Resolved {
			return Err(SupportError::conflict(
				"closed",
				"A rule for this category solved the ticket, so don't reply"
			));
		}
	}
	Ok(Json(Updated {
		status: ticket.status,
		drafted,
		waiting
	}))
}

#[cfg(test)]
mod tests {
	use entities::{
		prelude::*,
		sea_orm_active_enums::{
			SupportAuthorKind,
			SupportMessageDelivery,
			SupportResolution,
			SupportTicketStatus
		},
		support_messages,
		support_tickets
	};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{
		ActiveModelTrait,
		ConnectionTrait,
		Database,
		DatabaseConnection,
		EntityTrait,
		Set
	};
	use serde_json::{Value, json};
	use tokio::sync::OnceCell;
	use uuid::Uuid;

	use super::{
		ACTION,
		Fields,
		WORKAROUND,
		apply,
		apply_queued,
		macro_allows,
		macro_resolve,
		tracked_gate,
		wait_with
	};
	use crate::{
		api::{
			settings::Settings,
			support::{
				SupportError,
				agent::tracked::{self, Actor, Open},
				macros::MacroActions,
				messages::{self, NewMessage}
			}
		},
		utils::encryption::MessageCipher
	};

	fn open(open: &[&str], waiting: &[&str]) -> Open {
		Open {
			open: open.iter().map(|key| (*key).to_owned()).collect(),
			not_done: open
				.iter()
				.chain(waiting)
				.map(|key| (*key).to_owned())
				.collect(),
			release_wait: !waiting.is_empty(),
			release_only: open.is_empty() && !waiting.is_empty()
		}
	}

	#[test]
	fn resolving_needs_every_tracked_issue_done() {
		let blocked = tracked_gate(
			Some(SupportTicketStatus::Resolved),
			false,
			&open(&["crash"], &["hud-scale"])
		)
		.expect_err("blocked")
		.to_string();
		assert!(blocked.contains("crash, hud-scale"), "{blocked}");
		assert!(
			tracked_gate(
				Some(SupportTicketStatus::Resolved),
				false,
				&open(&[], &["hud-scale"])
			)
			.is_err()
		);
		assert!(
			tracked_gate(Some(SupportTicketStatus::Resolved), false, &open(&[], &[]))
				.is_ok()
		);
	}

	#[test]
	fn on_hold_needs_no_open_tracked_issue() {
		let blocked = tracked_gate(
			Some(SupportTicketStatus::OnHold),
			true,
			&open(&["crash"], &["hud-scale"])
		)
		.expect_err("blocked")
		.to_string();
		assert!(
			blocked.contains("crash") && !blocked.contains("hud-scale"),
			"{blocked}"
		);
		assert!(
			tracked_gate(
				Some(SupportTicketStatus::OnHold),
				true,
				&open(&[], &["hud-scale"])
			)
			.is_ok()
		);
		assert!(tracked_gate(None, false, &open(&["crash"], &[])).is_ok());
	}

	#[test]
	fn pending_needs_no_open_issue_and_not_only_release_waits() {
		let pending = Some(SupportTicketStatus::Pending);
		assert!(tracked_gate(pending, false, &open(&["crash"], &[])).is_err());
		assert!(tracked_gate(pending, false, &open(&[], &["hud"])).is_err());
		assert!(tracked_gate(pending, false, &open(&[], &[])).is_ok());
	}

	fn cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("test step")
			.expect("test step")
	}

	fn code(error: SupportError) -> &'static str {
		match error {
			SupportError::Unprocessable { code, .. }
			| SupportError::Conflict { code, .. } => code,
			SupportError::Invalid(_) => "invalid",
			_ => "other"
		}
	}

	const AGENT: &str = "'agent'";

	fn actions(value: Value) -> MacroActions { MacroActions::read(&value) }

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	async fn scratch() -> Option<DatabaseConnection> {
		let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
		static MIGRATED: OnceCell<()> = OnceCell::const_new();
		let db = Database::connect(url).await.expect("test step");
		MIGRATED
			.get_or_init(|| async { Migrator::up(&db, None).await.expect("test step") })
			.await;
		Some(db)
	}

	async fn new_ticket(
		db: &DatabaseConnection,
		assignment: &str
	) -> support_tickets::Model {
		let contact = Uuid::new_v4();
		let id = Uuid::new_v4();
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{contact}', \
			 '{contact}'); INSERT INTO support_tickets (id, contact_id, source, status, \
			 assignment) VALUES ('{id}', '{contact}', 'discord', 'pending', \
			 {assignment})"
		))
		.await
		.expect("test step");
		SupportTickets::find_by_id(id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step")
	}

	async fn held_reply(
		db: &DatabaseConnection,
		cipher: &MessageCipher,
		ticket: &support_tickets::Model
	) -> support_messages::Model {
		let message = messages::insert(db, cipher, NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(SupportAuthorKind::Agent),
			content: "Here you go",
			..Default::default()
		})
		.await
		.expect("test step");
		let mut active: support_messages::ActiveModel = message.into();
		active.delivery = Set(SupportMessageDelivery::Held);
		active.update(db).await.expect("test step")
	}

	#[tokio::test]
	async fn a_sent_macro_reply_counts_after_an_automatic_message() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let ticket = new_ticket(&db, AGENT).await;
		let reply = held_reply(&db, &cipher, &ticket).await;
		messages::insert(&db, &cipher, NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(SupportAuthorKind::Auto),
			content: "1.2.0 is out",
			..Default::default()
		})
		.await
		.expect("test step");
		let found = Uuid::new_v4();
		db.execute_unprepared(&format!(
			"INSERT INTO support_macros (id, name, body, actions) VALUES ('{found}', \
			 '{found}', 'b', '{{\"resolution\":\"answered\"}}'); UPDATE \
			 support_messages SET macro_id = '{found}', delivery = 'sent', draft_state \
			 = 'sent', created_at = now() + interval '1 minute' WHERE id = {}",
			reply.id
		))
		.await
		.expect("test step");
		assert!(
			macro_allows(&db, ticket.id, SupportResolution::Answered)
				.await
				.expect("test step")
		);
	}

	#[tokio::test]
	async fn macro_resolve_takes_only_a_resolving_macro_on_an_agent_ticket() {
		let Some(db) = scratch().await else {
			return;
		};
		let settings = Settings::default();
		let ticket = new_ticket(&db, AGENT).await;
		let resolves = actions(json!({ "status": "resolved", "resolution": "answered" }));
		let fields = macro_resolve(&db, &settings, &ticket, &resolves)
			.await
			.expect("test step");
		assert_eq!(fields.status, Some(SupportTicketStatus::Resolved));
		assert_eq!(fields.resolution, Some(SupportResolution::Answered));
		let reply_only = actions(json!({}));
		let tagged = actions(
			json!({ "status": "resolved", "resolution": "answered", "tags": ["refund"] })
		);
		for other in [reply_only, tagged] {
			let error = macro_resolve(&db, &settings, &ticket, &other)
				.await
				.expect_err("refused");
			assert_eq!(code(error), "invalid");
		}
		let staff = new_ticket(&db, "NULL").await;
		let error = macro_resolve(&db, &settings, &staff, &resolves)
			.await
			.expect_err("refused");
		assert_eq!(code(error), "not_agent_owned");
	}

	#[tokio::test]
	async fn a_held_macro_reply_resolves_only_once_it_goes_out() {
		let Some(db) = scratch().await else {
			return;
		};
		let settings = Settings::default();
		let cipher = cipher();
		let ticket = new_ticket(&db, AGENT).await;
		let resolves = actions(json!({ "status": "resolved", "resolution": "answered" }));
		let fields = macro_resolve(&db, &settings, &ticket, &resolves)
			.await
			.expect("test step");
		let held = held_reply(&db, &cipher, &ticket).await;
		let waited = wait_with(
			&db,
			&cipher,
			&settings,
			ticket.clone(),
			&fields,
			&held,
			Uuid::new_v4()
		)
		.await
		.expect("test step");
		assert_eq!(waited.ticket.status, SupportTicketStatus::Pending);
		let held = SupportMessages::find_by_id(held.id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let queued = held
			.draft_actions
			.as_ref()
			.and_then(|value| value.pointer("/actions/0"))
			.cloned()
			.expect("queued");
		assert_eq!(queued["kind"], ACTION);
		let fields: Fields =
			serde_json::from_value(queued["fields"].clone()).expect("test step");
		let applied = apply_queued(&db, &cipher, &settings, ticket, fields, None)
			.await
			.expect("test step");
		assert_eq!(applied.ticket.status, SupportTicketStatus::Resolved);
		assert_eq!(applied.ticket.resolution, Some(SupportResolution::Answered));
	}

	#[tokio::test]
	async fn a_filed_bug_resolves_once_every_tracked_issue_is_done() {
		let Some(db) = scratch().await else {
			return;
		};
		let settings = Settings::default();
		let cipher = cipher();
		let mut ticket = new_ticket(&db, AGENT).await;
		ticket.tags = vec![WORKAROUND.to_owned()];
		let track = |fields: Value| {
			let (db, cipher, ticket) = (&db, &cipher, ticket.clone());
			let agent = &settings.support_agent;
			async move {
				let fields = serde_json::from_value(fields).expect("test step");
				let change = tracked::clean("crash", &fields, Some(agent))?;
				let actor = Actor::Agent(Uuid::new_v4());
				tracked::write(db, cipher, ticket, vec![change], actor)
					.await
					.map(|written| written.reconciled.ticket)
			}
		};
		let resolve = |resolution| {
			let fields = Fields {
				status: Some(SupportTicketStatus::Resolved),
				resolution: Some(resolution),
				..Fields::default()
			};
			apply(&db, &cipher, &settings, ticket.clone(), fields, None)
		};
		let bug_filed = SupportResolution::BugFiled;
		let done = json!({ "state": "done", "resolution": "bug_filed" });

		let refused = resolve(bug_filed).await.err().expect("refused");
		assert_eq!(code(refused), "no_issue");
		let refused = track(done.clone()).await;
		assert_eq!(code(refused.expect_err("refused")), "no_issue");

		let issue = Uuid::new_v4();
		db.execute_unprepared(&format!(
			"INSERT INTO support_issues (id, repo, number, title, state) VALUES \
			 ('{issue}', 'test/{issue}', 1, 'Crash', 'open'); INSERT INTO \
			 support_ticket_issues (ticket_id, issue_id) VALUES ('{}', '{issue}')",
			ticket.id
		))
		.await
		.expect("test step");
		track(json!({ "state": "open" })).await.expect("test step");
		let refused = resolve(bug_filed).await.err().expect("refused");
		assert_eq!(code(refused), "issues_open");
		track(done).await.expect("test step");
		let refused = resolve(SupportResolution::Answered).await.err();
		assert_eq!(code(refused.expect("refused")), "workaround");
		let applied = resolve(bug_filed).await.expect("test step");
		assert_eq!(applied.ticket.status, SupportTicketStatus::Resolved);
		assert_eq!(applied.ticket.resolution, Some(bug_filed));
	}

	#[tokio::test]
	async fn pending_waits_for_the_checklist_and_on_hold_takes_release_waits() {
		let Some(db) = scratch().await else {
			return;
		};
		let settings = Settings::default();
		let cipher = cipher();
		let release = "'waiting_release', '{\"project_id\": \
		               \"00000000-0000-0000-0000-000000000000\", \"version\": \"1\"}'";
		let asks = "'waiting_player', NULL";
		let pending = SupportTicketStatus::Pending;
		let on_hold = SupportTicketStatus::OnHold;
		for (issues, to, refused) in [
			(&["'open', NULL", asks][..], pending, Some("issues_open")),
			(&["'open', NULL"], on_hold, Some("issues_open")),
			(&[release], pending, Some("issues_waiting_release")),
			(&[release], on_hold, None),
			(&[release, asks], pending, None),
			(&[asks], pending, None),
			(&[asks], on_hold, Some("invalid"))
		] {
			let mut ticket = new_ticket(&db, AGENT).await;
			db.execute_unprepared(&format!(
				"UPDATE support_tickets SET status = 'open' WHERE id = '{}'",
				ticket.id
			))
			.await
			.expect("test step");
			ticket.status = SupportTicketStatus::Open;
			for (n, issue) in issues.iter().enumerate() {
				db.execute_unprepared(&format!(
					"INSERT INTO support_tracked_issues (ticket_id, key, state, \
					 snooze_release) VALUES ('{}', 'k{n}', {issue})",
					ticket.id
				))
				.await
				.expect("test step");
			}
			let fields = Fields {
				status: Some(to),
				..Fields::default()
			};
			let applied = apply(&db, &cipher, &settings, ticket, fields, None).await;
			match refused {
				Some(expected) => {
					assert_eq!(code(applied.err().expect("refused")), expected);
				}
				None => assert_eq!(applied.expect("test step").ticket.status, to)
			}
		}
	}
}
