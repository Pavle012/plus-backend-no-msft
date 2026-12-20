use std::slice;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportChannel,
		SupportIncidentStatus,
		SupportRequestStatus,
		SupportResolution,
		SupportTicketStatus
	},
	support_attachments,
	support_contacts,
	support_deliveries,
	support_link_approvals,
	support_messages,
	support_queued_messages,
	support_release_watches,
	support_requests,
	support_reviews,
	support_test_builds,
	support_ticket_issues,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	NotSet,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::{Expr, OnConflict}
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		agent::{assign, tracked},
		bridge::announce_settled,
		choices,
		contacts,
		copy,
		discord::{self, Route, Say},
		events,
		incidents::{self, DETACH, DiscordNote},
		intake::Context,
		logs,
		messages,
		player::{announce_messages, announce_ticket},
		rules,
		settings::AgentMode,
		snooze,
		staff::{
			TicketPath,
			access::{APPEAL, ManageGate, Need, StaffGate},
			issues::filing_in_progress,
			public_name,
			views::{StaffTicketSummary, summaries}
		},
		tickets::{self, NewTicket, Welcome}
	}
};

const MAX_SUBJECT: usize = 120;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SplitBody {
	message_ids: Vec<i64>,
	subject: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MergeBody {
	into: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Merged {
	merged: StaffTicketSummary,
	into: StaffTicketSummary
}

pub(super) fn split_doc(op: TransformOperation) -> TransformOperation {
	op.id("splitSupportTicket")
		.summary("Split messages into a new ticket")
		.description(
			"Moves the picked messages to a new ticket for the same contact and returns \
			 it. The new ticket keeps the original's owner and gets its own welcome. \
			 The player's Discord messages keep going to the original. Queued messages \
			 stay with the original. Splits skip the new-ticket limits and don't count \
			 toward them. `subject` names the new ticket; without it, the subject comes \
			 from the first player message moved, or the original ticket's subject. \
			 Tracked issues and issue links stay with the original. `409 closed` on a \
			 closed ticket. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) fn merge_doc(op: TransformOperation) -> TransformOperation {
	op.id("mergeSupportTicket")
		.summary("Merge a ticket into another")
		.description(
			"Closes this ticket as `duplicate` and points the player to `into`. Its \
			 issue links, tracked issues, release watches, open requests, test builds \
			 and queued messages move to `into`; a tracked issue whose key `into` \
			 already has merges into it, keeping the less finished state (open when the \
			 two wait on different things) and joining the titles. It leaves its \
			 incident; when that incident is active and `into` is in none, `into` joins \
			 it as if added by hand, without a Discord message. `409 \
			 different_incident` when the two tickets are in different incidents. `409 \
			 different_contact` unless both tickets belong to the same contact, `409 \
			 closed` when either ticket is closed, `409 resolved_target` when `into` is \
			 resolved and this ticket has tracked issues that aren't done, `409 \
			 issue_filing` while a GitHub issue for either ticket is being filed. \
			 Requires `MANAGE_SUPPORT` on both."
		)
		.tag("support")
}

async fn locked(
	db: &impl ConnectionTrait,
	id: Uuid
) -> SupportResult<support_tickets::Model> {
	SupportTickets::find_by_id(id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)
}

async fn lock_contact_of(db: &impl ConnectionTrait, id: Uuid) -> SupportResult<Uuid> {
	let ticket = tickets::by_id(db, id)
		.await?
		.ok_or(SupportError::NotFound)?;
	contacts::lock(db, ticket.contact_id).await?;
	Ok(ticket.contact_id)
}

async fn contact_of(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> SupportResult<(support_contacts::Model, Option<user::Model>)> {
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	Ok((contact, user))
}

async fn move_message(
	db: &impl ConnectionTrait,
	row: support_messages::Model,
	ticket_id: Uuid
) -> Result<support_messages::Model, DbErr> {
	let old_id = row.id;
	let old_ticket_id = row.ticket_id;
	let discord_message_id = row.discord_message_id.clone();
	let mut active: support_messages::ActiveModel = row.into();
	active.id = NotSet;
	active.ticket_id = Set(ticket_id);
	active.discord_message_id = Set(None);
	let moved = active.insert(db).await?;
	SupportAttachments::update_many()
		.col_expr(
			support_attachments::Column::MessageId,
			Expr::value(moved.id)
		)
		.filter(support_attachments::Column::MessageId.eq(old_id))
		.exec(db)
		.await?;
	SupportDeliveries::update_many()
		.col_expr(support_deliveries::Column::MessageId, Expr::value(moved.id))
		.col_expr(support_deliveries::Column::TicketId, Expr::value(ticket_id))
		.filter(support_deliveries::Column::MessageId.eq(old_id))
		.exec(db)
		.await?;
	SupportLinkApprovals::update_many()
		.col_expr(
			support_link_approvals::Column::MessageId,
			Expr::value(moved.id)
		)
		.col_expr(
			support_link_approvals::Column::TicketId,
			Expr::value(ticket_id)
		)
		.filter(support_link_approvals::Column::MessageId.eq(old_id))
		.exec(db)
		.await?;
	SupportReviews::update_many()
		.col_expr(support_reviews::Column::MessageId, Expr::value(moved.id))
		.col_expr(support_reviews::Column::TicketId, Expr::value(ticket_id))
		.filter(support_reviews::Column::MessageId.eq(old_id))
		.exec(db)
		.await?;
	SupportRequests::update_many()
		.col_expr(support_requests::Column::MessageId, Expr::value(moved.id))
		.col_expr(support_requests::Column::TicketId, Expr::value(ticket_id))
		.filter(support_requests::Column::MessageId.eq(old_id))
		.exec(db)
		.await?;
	tickets::move_message_refs(db, old_ticket_id, old_id, ticket_id, moved.id).await?;
	SupportMessages::delete_by_id(old_id).exec(db).await?;
	if discord_message_id.is_none() {
		return Ok(moved);
	}
	let mut active: support_messages::ActiveModel = moved.into();
	active.discord_message_id = Set(discord_message_id);
	active.update(db).await
}

fn split_route(
	found: Option<Route>,
	fallback: bool,
	contact: &support_contacts::Model,
	ticket: &support_tickets::Model
) -> Option<Route> {
	if found.is_some() || !fallback {
		return found;
	}
	let _ = ticket;
	contact
		.discord_user_id
		.clone()
		.map(|discord_user_id| Route { discord_user_id })
}

pub(super) async fn split(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<SplitBody>
) -> SupportResult<(StatusCode, Json<StaffTicketSummary>)> {
	let cipher = state.support_runtime.cipher()?;
	let all = state.settings.get();
	let settings = &all.support;
	let me = staff.user.id;
	let picked_subject = match body.subject.as_deref().map(str::trim) {
		Some(subject) if subject.chars().count() > MAX_SUBJECT => {
			return Err(SupportError::invalid(
				"The subject can be at most 120 characters"
			));
		}
		Some(subject) if !subject.is_empty() => Some(subject.to_owned()),
		_ => None
	};
	let mut ids = body.message_ids;
	ids.sort_unstable();
	ids.dedup();
	if ids.is_empty() {
		return Err(SupportError::invalid(
			"Pick at least one message to split off"
		));
	}

	let txn = state.database.begin().await?;
	let contact_id = lock_contact_of(&txn, path.id).await?;
	let original = locked(&txn, path.id).await?;
	if original.contact_id != contact_id {
		return Err(SupportError::Unavailable);
	}
	staff.require(&txn, &original, Need::Manage).await?;
	if original.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	let picked = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(original.id))
		.filter(support_messages::Column::Id.is_in(ids.clone()))
		.order_by_asc(support_messages::Column::Id)
		.lock_exclusive()
		.all(&txn)
		.await?;
	if picked.len() != ids.len() {
		return Err(SupportError::invalid(
			"Some of those messages aren't on this ticket"
		));
	}
	if picked.iter().any(|row| row.awaiting_choice) {
		return Err(SupportError::invalid(
			"Messages still waiting on Same problem or Something new can't be split off"
		));
	}
	let (contact, user) = contact_of(&txn, &original).await?;
	let original_route = discord::route(&txn, &original, &contact).await?;
	let moved_contact = picked
		.iter()
		.any(|row| row.author_kind == SupportAuthorKind::Contact);
	let fallback =
		contact.user_id.is_none() || (!moved_contact && original_route.is_some());

	let first_contact = picked.iter().find(|row| {
		row.author_kind == SupportAuthorKind::Contact
			&& !row.internal
			&& !row.to_agent
			&& row.deleted_at.is_none()
	});
	let subject = match (picked_subject, first_contact) {
		(Some(subject), _) => subject,
		(None, Some(row)) => messages::subject_from(&cipher.decrypt(&row.content)?),
		(None, None) => original.subject.clone()
	};
	let category = original
		.category
		.clone()
		.filter(|category| category == APPEAL);

	let created = tickets::insert(&txn, NewTicket {
		contact_id: contact.id,
		source: SupportChannel::Panel,
		category,
		subject,
		language: original.language.clone(),
		client_info: original.client_info.clone(),
		project_ids: Vec::new(),
		previous_ticket_id: None,
		idempotency_key: None
	})
	.await?;
	SupportContacts::update_many()
		.col_expr(
			support_contacts::Column::ActiveTicketId,
			Expr::value(original.id)
		)
		.filter(support_contacts::Column::Id.eq(contact.id))
		.exec(&txn)
		.await?;
	let mut active: support_tickets::ActiveModel = created.into();
	active.assignee_id = Set(original.assignee_id);
	active.assignment = Set(original.assignment);
	active.assigned_by_id = Set(original.assigned_by_id);
	active.owned_at = Set(original.owned_at);
	active.up_for_grabs_since = Set(original.up_for_grabs_since);
	let ticket = active.update(&txn).await?;

	let mode = assign::kept_owner_mode(&all.support_agent, &ticket);
	let (ticket, welcome) = tickets::write_welcome(
		&txn,
		cipher,
		settings,
		&all.support_agent,
		ticket,
		Welcome {
			mode,
			persona: original.persona.as_deref(),
			shown: false
		}
	)
	.await?;
	let split_text = copy::split_from(original.number);
	let split_line = messages::system_line(&txn, cipher, ticket.id, &split_text).await?;
	let old_ids: Vec<i64> = picked.iter().map(|row| row.id).collect();
	let mut moved = Vec::with_capacity(picked.len());
	for row in picked {
		moved.push(move_message(&txn, row, ticket.id).await?);
	}
	let new_ids: Vec<i64> = moved.iter().map(|row| row.id).collect();
	let moved_summary = original.log_summary.clone().and_then(|mut summary| {
		let id = summary.get("message_id").and_then(Value::as_i64)?;
		let at = old_ids.iter().position(|old| *old == id)?;
		summary["message_id"] = json!(new_ids[at]);
		Some(summary)
	});
	let ticket = match &moved_summary {
		Some(summary) => {
			let mut active: support_tickets::ActiveModel = ticket.into();
			active.log_summary = Set(Some(summary.clone()));
			active.update(&txn).await?
		}
		None => ticket
	};
	let found = discord::route(&txn, &ticket, &contact).await?;
	let inherited = found.is_none();
	let route = split_route(found, fallback, &contact, &ticket);
	let inherited = inherited && route.is_some();

	let mut status = json!({
		"to": SupportTicketStatus::Open,
		"reason": "split",
		"source": ticket.source,
		"split_from": original.id,
	});
	if ticket.assignment == Some(SupportAssignment::Agent) {
		status["wake"] = json!("split");
	}
	events::write(&txn, ticket.id, Some(me), "status", status).await?;
	events::write(
		&txn,
		ticket.id,
		Some(me),
		"merge",
		json!({
			"action": "split_from",
			"ticket_id": original.id,
			"number": original.number,
			"message_ids": new_ids,
			"discord_route": inherited,
		})
	)
	.await?;
	events::write(
		&txn,
		original.id,
		Some(me),
		"merge",
		json!({
			"action": "split_to",
			"ticket_id": ticket.id,
			"number": ticket.number,
			"message_ids": old_ids,
		})
	)
	.await?;
	tracked::keep_on_split(&txn, original.id, ticket.id, me).await?;

	let name = public_name::shown_name(&txn, &staff.user).await?;
	let count = moved.len();
	let moved_line = messages::system_line(
		&txn,
		cipher,
		original.id,
		&copy::moved_to_new_ticket(&name, count, ticket.number)
	)
	.await?;
	let mut active: support_tickets::ActiveModel = original.clone().into();
	active.updated_at = Set(Utc::now().fixed_offset());
	if moved_summary.is_some() {
		active.log_summary = Set(None);
	}
	let original = active.update(&txn).await?;

	let new_on_discord = route.is_some();
	let ticket = if route.is_none() && mode == AgentMode::Send {
		tickets::mark_disclosed(&txn, ticket).await?
	} else {
		ticket
	};
	if let Some(route) = route {
		let discord_user_id = route.discord_user_id.clone();
		discord::send_welcome_via(
			&txn, cipher, settings, mode, &contact, &ticket, &welcome, route
		)
		.await?;
		discord::say(&txn, cipher, &discord_user_id, Say {
			message_id: Some(split_line.id),
			..Say::text(Some(ticket.id), &split_text)
		})
		.await?;
	}
	if let Some(route) = original_route {
		let notice = if new_on_discord {
			copy::moved_to_new_ticket_discord(&name, count, ticket.number)
		} else {
			copy::moved_to_new_ticket_elsewhere(&name, count, ticket.number)
		};
		discord::say(&txn, cipher, &route.discord_user_id, Say {
			message_id: Some(moved_line.id),
			..Say::text(Some(original.id), &notice)
		})
		.await?;
	}

	txn.commit().await?;

	let runtime = &state.support_runtime;
	runtime.stream().wake();
	let staff_events = runtime.staff_events();
	staff_events.ticket_created(&ticket);
	staff_events.ticket_updated(&original);
	let mut rows = vec![welcome, split_line];
	rows.extend(moved);
	staff_events.messages(&ticket, &rows);
	staff_events.message(&original, &moved_line);
	let resummarized = if moved_summary.is_some() {
		original.id
	} else {
		ticket.id
	};
	tokio::spawn(resummarize(state.clone(), resummarized));
	if let Some(message_id) = moved_summary
		.as_ref()
		.and_then(|summary| summary.get("message_id"))
		.and_then(Value::as_i64)
	{
		tokio::spawn(recheck_moved(state.clone(), ticket.id, message_id));
	}
	if let Some(user) = &user {
		announce_messages(&state, user, &original, vec![moved_line]).await;
		announce_ticket(&state, user, &original).await;
		announce_messages(&state, user, &ticket, rows).await;
		announce_ticket(&state, user, &ticket).await;
	}
	let summary = summaries(
		&state.database,
		slice::from_ref(&ticket),
		&state.settings.get().support_agent
	)
	.await?
	.pop()
	.ok_or_else(|| SupportError::internal("ticket summary missing"))?;
	Ok((StatusCode::CREATED, Json(summary)))
}

async fn resummarize(state: ApiState, ticket_id: Uuid) {
	let ids: Vec<i64> = match SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.inner_join(SupportAttachments)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.distinct()
		.order_by_desc(support_messages::Column::Id)
		.into_tuple()
		.all(&state.database)
		.await
	{
		Ok(ids) => ids,
		Err(error) => {
			tracing::warn!(ticket = %ticket_id, %error, "a split ticket's log summary couldn't be rebuilt");
			return;
		}
	};
	for id in ids {
		match logs::on_message(&state, ticket_id, id).await {
			Ok(Some(intake)) if intake.summarized => {
				if let Some(crash) = &intake.crash {
					logs::record_crash(&state, ticket_id, crash).await;
				}
				incidents::recheck(&state, ticket_id, Some(intake.logs.texts())).await;
				return;
			}
			Ok(_) => {}
			Err(error) => {
				tracing::warn!(ticket = %ticket_id, %error, "a split ticket's log summary couldn't be rebuilt");
				return;
			}
		}
	}
}

async fn recheck_moved(state: ApiState, ticket_id: Uuid, message_id: i64) {
	let texts = match logs::read(&state, message_id).await {
		Ok(read) => Some(read.texts()).filter(|texts| !texts.is_empty()),
		Err(error) => {
			tracing::warn!(ticket = %ticket_id, %error, "a split ticket's moved logs couldn't be read");
			None
		}
	};
	incidents::recheck(&state, ticket_id, texts).await;
}

async fn move_links(
	db: &impl ConnectionTrait,
	from: &support_tickets::Model,
	into: &support_tickets::Model
) -> Result<(), DbErr> {
	let links = SupportTicketIssues::find()
		.filter(support_ticket_issues::Column::TicketId.eq(from.id))
		.all(db)
		.await?;
	for link in links {
		let mut active: support_ticket_issues::ActiveModel = link.into();
		active.ticket_id = Set(into.id);
		SupportTicketIssues::insert(active)
			.on_conflict(
				OnConflict::columns([
					support_ticket_issues::Column::TicketId,
					support_ticket_issues::Column::IssueId
				])
				.do_nothing()
				.to_owned()
			)
			.exec_without_returning(db)
			.await?;
	}
	SupportTicketIssues::delete_many()
		.filter(support_ticket_issues::Column::TicketId.eq(from.id))
		.exec(db)
		.await?;
	SupportReleaseWatches::update_many()
		.col_expr(
			support_release_watches::Column::TicketId,
			Expr::value(into.id)
		)
		.filter(support_release_watches::Column::TicketId.eq(from.id))
		.exec(db)
		.await?;
	SupportRequests::update_many()
		.col_expr(support_requests::Column::TicketId, Expr::value(into.id))
		.filter(support_requests::Column::TicketId.eq(from.id))
		.filter(support_requests::Column::Status.eq(SupportRequestStatus::Open))
		.exec(db)
		.await?;
	SupportTestBuilds::update_many()
		.col_expr(support_test_builds::Column::TicketId, Expr::value(into.id))
		.filter(support_test_builds::Column::TicketId.eq(from.id))
		.exec(db)
		.await?;
	SupportQueuedMessages::update_many()
		.col_expr(
			support_queued_messages::Column::TicketId,
			Expr::value(into.id)
		)
		.filter(support_queued_messages::Column::TicketId.eq(from.id))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn merge(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<MergeBody>
) -> SupportResult<Json<Merged>> {
	if body.into == path.id {
		return Err(SupportError::invalid(
			"A ticket can't be merged target itself"
		));
	}
	let cipher = state.support_runtime.cipher()?;
	let all = state.settings.get();
	let settings = &all.support;
	let me = staff.user.id;

	let txn = state.database.begin().await?;
	let contact_id = lock_contact_of(&txn, path.id).await?;
	let (merged, target) = if path.id < body.into {
		let merged = locked(&txn, path.id).await?;
		(merged, locked(&txn, body.into).await?)
	} else {
		let target = locked(&txn, body.into).await?;
		(locked(&txn, path.id).await?, target)
	};
	if merged.contact_id != contact_id {
		return Err(SupportError::Unavailable);
	}
	staff.require(&txn, &merged, Need::Manage).await?;
	staff.require(&txn, &target, Need::Manage).await?;
	if merged.contact_id != target.contact_id {
		return Err(SupportError::conflict(
			"different_contact",
			"Only tickets from the same player can be merged"
		));
	}
	if merged.status == SupportTicketStatus::Closed
		|| target.status == SupportTicketStatus::Closed
	{
		return Err(SupportError::conflict(
			"closed",
			"A closed ticket can't be merged"
		));
	}
	if filing_in_progress(&txn, merged.id).await?
		|| filing_in_progress(&txn, target.id).await?
	{
		return Err(SupportError::conflict(
			"issue_filing",
			"An issue for one of these tickets is being filed right now. Try the merge \
			 again in a moment."
		));
	}
	if target.status == SupportTicketStatus::Resolved
		&& !tracked::unfinished(&txn, merged.id)
			.await?
			.not_done
			.is_empty()
	{
		return Err(SupportError::conflict(
			"resolved_target",
			format!(
				"#{} is resolved and this ticket has tracked issues that aren't done. \
				 Reopen #{} first, or merge it into this ticket instead.",
				target.number, target.number
			)
		));
	}
	if let (Some(from), Some(into)) = (merged.incident_id, target.incident_id)
		&& from != into
	{
		return Err(SupportError::conflict(
			"different_incident",
			"These tickets are in different incidents. Detach one of them first."
		));
	}
	let (contact, user) = contact_of(&txn, &merged).await?;

	let merged_text = copy::merged_in_game(target.number);
	let line = messages::system_line(&txn, cipher, merged.id, &merged_text).await?;
	if let Some(route) = discord::route(&txn, &merged, &contact).await? {
		discord::say(&txn, cipher, &route.discord_user_id, Say {
			message_id: Some(line.id),
			..Say::text(Some(merged.id), &merged_text)
		})
		.await?;
	}
	SupportContacts::update_many()
		.col_expr(
			support_contacts::Column::ActiveTicketId,
			Expr::value(target.id)
		)
		.filter(support_contacts::Column::Id.eq(contact.id))
		.filter(support_contacts::Column::ActiveTicketId.eq(merged.id))
		.exec(&txn)
		.await?;

	move_links(&txn, &merged, &target).await?;
	tracked::move_on_merge(&txn, cipher, merged.id, target.id, me).await?;
	let now = Utc::now().fixed_offset();
	let left_incident = merged.incident_id;
	let mut joined = None;
	let mut target = target;
	if let Some(incident_id) = left_incident
		&& target.incident_id.is_none()
		&& let Some(incident) = SupportIncidents::find_by_id(incident_id)
			.one(&txn)
			.await?
			.filter(|incident| incident.status == SupportIncidentStatus::Active)
		&& let Some(done) = incidents::join(
			&txn,
			cipher,
			target.clone(),
			&incident,
			Some(me),
			"merge",
			DiscordNote::Quiet
		)
		.await?
	{
		target = done.ticket.clone();
		joined = Some(done);
	}
	let mut active: support_tickets::ActiveModel = target.into();
	active.updated_at = Set(now);
	let reconciled = tracked::reconcile(
		&txn,
		active.update(&txn).await?,
		Some(me),
		Some(tracked::WAKE_OPEN)
	)
	.await?;
	let target = reconciled.ticket.clone();

	let (closed, orphans) = tickets::close(
		&txn,
		merged,
		Some((SupportResolution::Duplicate, None)),
		Some(me),
		"merge"
	)
	.await?;
	let mut active: support_tickets::ActiveModel = closed.into();
	active.incident_id = Set(None);
	let merged = active.update(&txn).await?;
	if let Some(incident_id) = left_incident {
		events::write(
			&txn,
			merged.id,
			Some(me),
			incidents::EVENT_KIND,
			json!({ "action": DETACH, "incident_id": incident_id, "by": "merge" })
		)
		.await?;
	}
	events::write(
		&txn,
		merged.id,
		Some(me),
		"merge",
		json!({
			"action": "merged_into",
			"ticket_id": target.id,
			"number": target.number,
			"message_id": line.id,
		})
	)
	.await?;
	events::write(
		&txn,
		target.id,
		Some(me),
		"merge",
		json!({
			"action": "merged_from",
			"ticket_id": merged.id,
			"number": merged.number,
		})
	)
	.await?;

	let context = Context {
		cipher,
		settings,
		agent: &all.support_agent,
		contact: &contact,
		user: user.as_ref(),
		alt: None
	};
	let settled = choices::settle(&txn, &context, orphans).await?;
	txn.commit().await?;

	let runtime = &state.support_runtime;
	runtime.stream().wake();
	// The target is announced to the player below.
	snooze::wake_after(&state, &target, reconciled.wake, false).await;
	choices::delete_dropped(&state, &settled.dropped_keys).await;
	let staff_events = runtime.staff_events();
	staff_events.ticket_updated(&merged);
	staff_events.ticket_updated(&target);
	staff_events.message(&merged, &line);
	staff_events.settled(&settled);
	rules::spawn_for_settled(&state, &settled);
	if let Some(incident_id) = left_incident {
		runtime
			.agent_events()
			.incident_updated(&merged, incident_id, DETACH);
	}
	if let Some(done) = &joined {
		incidents::after_join(&state, done).await;
	}
	if let Some(user) = &user {
		announce_messages(&state, user, &merged, vec![line]).await;
		announce_ticket(&state, user, &merged).await;
		announce_ticket(&state, user, &target).await;
		announce_settled(&state, user, &settled).await;
	}
	let mut views = summaries(
		&state.database,
		&[merged, target],
		&state.settings.get().support_agent
	)
	.await?;
	let target = views
		.pop()
		.ok_or_else(|| SupportError::internal("ticket summary missing"))?;
	let merged = views
		.pop()
		.ok_or_else(|| SupportError::internal("ticket summary missing"))?;
	Ok(Json(Merged {
		merged,
		into: target
	}))
}
