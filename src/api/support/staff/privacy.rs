use std::collections::{BTreeSet, HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{Json, extract::State};
use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportTurnOutcome,
	support_agent_turns,
	support_contacts,
	support_deliveries,
	support_issues,
	support_link_approvals,
	support_messages,
	support_needs_you,
	support_pointer_replies,
	support_queued_messages,
	support_test_builds,
	support_ticket_issues,
	support_tickets,
	support_uploads
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	QueryTrait,
	Set,
	TransactionTrait,
	prelude::Json as JsonValue,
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
		agent::regression,
		issue_edits::{self, Edit},
		issue_sync,
		queue,
		staff::{
			access::{APPEAL, StaffGate, maintainers_of},
			events::{REMOVED_AUDIENCE, StaffEvent, TICKET_REMOVED},
			exports,
			issues::{IssueFields, panel_origin, render},
			needs_you::{AdminGate, GITHUB_PURGE, SCAN_DATA_REMOVAL}
		},
		sweepers::{purge, queue_purges, stored_keys}
	}
};

const GONE_DELETED: &str = "deleted";
const GONE_TRANSFERRED: &str = "transferred_out";

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub(in crate::api) struct Subject {
	#[serde(default)]
	pub(in crate::api) user_id: Option<i32>,
	#[serde(default)]
	pub(in crate::api) discord_user_id: Option<String>
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(in crate::api) struct Deleted {
	contacts: usize,
	tickets: usize,
	deliveries: u64,
	pointer_replies: u64,
	pointer_replies_cleared: u64,
	files_pending: usize,
	issues_edited: Vec<Uuid>,
	issues_not_edited: Vec<Uuid>,
	needs_you: Vec<Uuid>
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
	Skip,
	DropDraft,
	ScrubDraft,
	AskOnly,
	Edit { next: Option<(i64, Uuid)> }
}

fn plan(
	filed: bool,
	gone_reason: Option<&str>,
	body_ticket: Option<Uuid>,
	linked: &[(i64, Uuid)],
	deleted: &HashSet<Uuid>
) -> Plan {
	if gone_reason == Some(GONE_DELETED) {
		return Plan::Skip;
	}
	let Some(body) = body_ticket.or_else(|| {
		linked
			.iter()
			.min_by_key(|(number, _)| *number)
			.map(|(_, id)| *id)
	}) else {
		return Plan::Skip;
	};
	if !deleted.contains(&body) {
		return Plan::Skip;
	}
	let next = linked
		.iter()
		.filter(|(_, id)| !deleted.contains(id))
		.min_by_key(|(number, _)| *number)
		.copied();
	match (filed, next, gone_reason) {
		(false, None, _) => Plan::DropDraft,
		(false, Some(_), _) => Plan::ScrubDraft,
		(true, _, Some(GONE_TRANSFERRED)) => Plan::AskOnly,
		(true, next, _) => Plan::Edit { next }
	}
}

fn purge_item(issue: &support_issues::Model) -> support_needs_you::ActiveModel {
	support_needs_you::ActiveModel {
		id: Set(Uuid::now_v7()),
		kind: Set(GITHUB_PURGE.to_owned()),
		issue_id: Set(Some(issue.id)),
		ticket_id: Set(None),
		project_id: Set(issue.project_id),
		incident_id: Set(None),
		asked_at: Set(Utc::now().fixed_offset()),
		reasked_at: Set(None),
		done_at: Set(None),
		data: Set(None)
	}
}

fn discord_id(raw: Option<String>) -> SupportResult<Option<String>> {
	let Some(id) = raw
		.map(|id| id.trim().to_owned())
		.filter(|id| !id.is_empty())
	else {
		return Ok(None);
	};
	if !id.chars().all(|ch| ch.is_ascii_digit()) {
		return Err(SupportError::invalid(
			"discord_user_id must be a Discord user ID"
		));
	}
	Ok(Some(id))
}

pub(in crate::api) async fn run(
	state: &ApiState,
	subject: Subject
) -> SupportResult<Deleted> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let discord = discord_id(subject.discord_user_id)?;
	if subject.user_id.is_none() && discord.is_none() {
		return Err(SupportError::invalid("Give a user_id or a discord_user_id"));
	}
	let user = match subject.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	let mut who = Condition::any();
	if let Some(id) = subject.user_id {
		who = who.add(support_contacts::Column::UserId.eq(id));
	}
	if let Some(id) = &discord {
		who = who.add(support_contacts::Column::DiscordUserId.eq(id.clone()));
	}
	let contacts = SupportContacts::find().filter(who).all(db).await?;
	if user.is_none() && contacts.is_empty() && discord.is_none() {
		return Err(SupportError::NotFound);
	}
	let mut discord_ids: BTreeSet<String> = discord.into_iter().collect();
	discord_ids.extend(
		contacts
			.iter()
			.filter_map(|contact| contact.discord_user_id.clone())
	);
	let discord_ids: Vec<String> = discord_ids.into_iter().collect();
	let minecraft_name = user.as_ref().and_then(|user| user.username.clone());
	let contact_ids: Vec<Uuid> = contacts.iter().map(|contact| contact.id).collect();

	let tickets = if contact_ids.is_empty() {
		Vec::new()
	} else {
		SupportTickets::find()
			.filter(support_tickets::Column::ContactId.is_in(contact_ids.clone()))
			.all(db)
			.await?
	};
	let ticket_ids: Vec<Uuid> = tickets.iter().map(|ticket| ticket.id).collect();
	let deleted: HashSet<Uuid> = ticket_ids.iter().copied().collect();

	let mut keys = Vec::new();
	let mut maintainers = HashMap::new();
	for ticket in &tickets {
		keys.extend(stored_keys(db, ticket.id).await?);
		maintainers.insert(ticket.id, maintainers_of(db, ticket).await?);
	}
	if !ticket_ids.is_empty() {
		let builds: Vec<String> = SupportTestBuilds::find()
			.select_only()
			.column(support_test_builds::Column::S3Key)
			.filter(support_test_builds::Column::TicketId.is_in(ticket_ids.clone()))
			.into_tuple()
			.all(db)
			.await?;
		keys.extend(builds);
	}
	keys.extend(exports::keys_for(db, &contact_ids).await?);
	if !contact_ids.is_empty() {
		let uploads: Vec<String> = SupportUploads::find()
			.select_only()
			.column(support_uploads::Column::S3Key)
			.filter(support_uploads::Column::ContactId.is_in(contact_ids.clone()))
			.into_tuple()
			.all(db)
			.await?;
		keys.extend(uploads);
		let queued: Vec<JsonValue> = SupportQueuedMessages::find()
			.select_only()
			.column(support_queued_messages::Column::Attachments)
			.filter(support_queued_messages::Column::ContactId.is_in(contact_ids.clone()))
			.into_tuple()
			.all(db)
			.await?;
		for attachments in &queued {
			keys.extend(queue::stored_keys(attachments));
		}
		keys.extend(regression::keys_for_contacts(db, &contact_ids).await?);
	}

	let issue_ids: Vec<Uuid> = if ticket_ids.is_empty() {
		Vec::new()
	} else {
		let mut found: HashSet<Uuid> = SupportTicketIssues::find()
			.select_only()
			.column(support_ticket_issues::Column::IssueId)
			.filter(support_ticket_issues::Column::TicketId.is_in(ticket_ids.clone()))
			.into_tuple::<Uuid>()
			.all(db)
			.await?
			.into_iter()
			.collect();
		found.extend(
			SupportIssues::find()
				.select_only()
				.column(support_issues::Column::Id)
				.filter(support_issues::Column::BodyTicketId.is_in(ticket_ids.clone()))
				.into_tuple::<Uuid>()
				.all(db)
				.await?
		);
		found.into_iter().collect()
	};
	let issues = if issue_ids.is_empty() {
		Vec::new()
	} else {
		SupportIssues::find()
			.filter(support_issues::Column::Id.is_in(issue_ids.clone()))
			.all(db)
			.await?
	};
	let pairs: Vec<(Uuid, Uuid)> = if issue_ids.is_empty() {
		Vec::new()
	} else {
		SupportTicketIssues::find()
			.select_only()
			.columns([
				support_ticket_issues::Column::IssueId,
				support_ticket_issues::Column::TicketId
			])
			.filter(support_ticket_issues::Column::IssueId.is_in(issue_ids))
			.into_tuple()
			.all(db)
			.await?
	};
	let linked_ids: Vec<Uuid> = pairs.iter().map(|(_, ticket_id)| *ticket_id).collect();
	let numbers: HashMap<Uuid, i64> = if linked_ids.is_empty() {
		HashMap::new()
	} else {
		SupportTickets::find()
			.select_only()
			.columns([support_tickets::Column::Id, support_tickets::Column::Number])
			.filter(support_tickets::Column::Id.is_in(linked_ids))
			.into_tuple::<(Uuid, i64)>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	let mut linked: HashMap<Uuid, Vec<(i64, Uuid)>> = HashMap::new();
	for (issue_id, ticket_id) in &pairs {
		if let Some(number) = numbers.get(ticket_id) {
			linked
				.entry(*issue_id)
				.or_default()
				.push((*number, *ticket_id));
		}
	}

	let panel = panel_origin(state);
	let mut report = Deleted {
		contacts: contacts.len(),
		tickets: tickets.len(),
		..Default::default()
	};
	let mut edits = Vec::new();
	let now = Utc::now().fixed_offset();
	let txn = db.begin().await?;

	if !ticket_ids.is_empty() {
		let open_turns = SupportAgentTurns::find()
			.filter(support_agent_turns::Column::TicketId.is_in(ticket_ids.clone()))
			.filter(support_agent_turns::Column::EndedAt.is_null())
			.all(&txn)
			.await?;
		for turn in open_turns {
			let mut active: support_agent_turns::ActiveModel = turn.into();
			active.ended_at = Set(Some(now));
			active.outcome = Set(Some(SupportTurnOutcome::Error));
			active.update(&txn).await?;
		}
		SupportLinkApprovals::delete_many()
			.filter(support_link_approvals::Column::TicketId.is_in(ticket_ids.clone()))
			.exec(&txn)
			.await?;
	}
	if !contact_ids.is_empty() {
		SupportQueuedMessages::delete_many()
			.filter(support_queued_messages::Column::ContactId.is_in(contact_ids.clone()))
			.exec(&txn)
			.await?;
		SupportUploads::delete_many()
			.filter(support_uploads::Column::ContactId.is_in(contact_ids.clone()))
			.exec(&txn)
			.await?;
		regression::delete_for_contacts(&txn, &contact_ids).await?;
	}

	let mut deliveries = Condition::any();
	if !discord_ids.is_empty() {
		deliveries = deliveries
			.add(support_deliveries::Column::DiscordUserId.is_in(discord_ids.clone()));
	}
	if !ticket_ids.is_empty() {
		let messages = SupportMessages::find()
			.select_only()
			.column(support_messages::Column::Id)
			.filter(support_messages::Column::TicketId.is_in(ticket_ids.clone()))
			.into_query();
		deliveries = deliveries
			.add(support_deliveries::Column::TicketId.is_in(ticket_ids.clone()))
			.add(support_deliveries::Column::MessageId.in_subquery(messages));
	}
	if !discord_ids.is_empty() || !ticket_ids.is_empty() {
		report.deliveries = SupportDeliveries::delete_many()
			.filter(deliveries)
			.exec(&txn)
			.await?
			.rows_affected;
	}

	if !discord_ids.is_empty() {
		report.pointer_replies = SupportPointerReplies::delete_many()
			.filter(
				support_pointer_replies::Column::AuthorDiscordUserId
					.is_in(discord_ids.clone())
			)
			.exec(&txn)
			.await?
			.rows_affected;
		report.pointer_replies_cleared = SupportPointerReplies::update_many()
			.col_expr(
				support_pointer_replies::Column::RepliedToContent,
				Expr::value(Option::<String>::None)
			)
			.col_expr(
				support_pointer_replies::Column::RepliedToAuthorName,
				Expr::value(Option::<String>::None)
			)
			.col_expr(
				support_pointer_replies::Column::RepliedToAuthorNames,
				Expr::value(Option::<JsonValue>::None)
			)
			.col_expr(
				support_pointer_replies::Column::RepliedToAuthorDiscordUserId,
				Expr::value(Option::<String>::None)
			)
			.col_expr(
				support_pointer_replies::Column::ReplyToAuthor,
				Expr::value(false)
			)
			.filter(
				support_pointer_replies::Column::RepliedToAuthorDiscordUserId
					.is_in(discord_ids.clone())
			)
			.exec(&txn)
			.await?
			.rows_affected;
	}

	let mut alerts = Condition::any();
	if !discord_ids.is_empty() {
		alerts = alerts.add(Expr::cust_with_values(
			"support_alerts.data->>'discord_user_id' = ANY($1)",
			[discord_ids.clone()]
		));
	}
	if let Some(id) = subject.user_id {
		alerts = alerts.add(Expr::cust_with_values(
			"support_alerts.data->>'user_id' = $1",
			[id.to_string()]
		));
	}
	if !discord_ids.is_empty() || subject.user_id.is_some() {
		SupportAlerts::delete_many()
			.filter(alerts)
			.exec(&txn)
			.await?;
	}

	let unlinked: Vec<(String, Option<i32>)> = issues
		.iter()
		.map(|issue| (issue.repo.clone(), issue.number))
		.collect();
	for issue in issues {
		let ticket_list = linked.get(&issue.id).map(Vec::as_slice).unwrap_or_default();
		let step = plan(
			issue.number.is_some(),
			issue.gone_reason.as_deref(),
			issue.body_ticket_id,
			ticket_list,
			&deleted
		);
		if step == Plan::Skip {
			continue;
		}
		if step == Plan::DropDraft {
			SupportIssues::delete_by_id(issue.id).exec(&txn).await?;
			continue;
		}
		let fields = serde_json::from_value::<IssueFields>(issue.fields.clone())
			.ok()
			.map(IssueFields::without_ticket_details);
		let next = ticket_list
			.iter()
			.filter(|(_, id)| !deleted.contains(id))
			.min_by_key(|(number, _)| *number);
		let mut active: support_issues::ActiveModel = issue.clone().into();
		if let Some(fields) = &fields {
			let stored = serde_json::to_value(fields)
				.map_err(|error| SupportError::internal(error.to_string()))?;
			active.fields = Set(stored);
		}
		if step != Plan::AskOnly
			&& let Some((_, id)) = next
		{
			active.body_ticket_id = Set(Some(*id));
		}
		if active.is_changed() {
			active.update(&txn).await?;
		}
		if step == Plan::ScrubDraft {
			continue;
		}
		let item = purge_item(&issue).insert(&txn).await?;
		report.needs_you.push(item.id);
		match (step, &fields, issue.number) {
			(Plan::Edit { next }, Some(fields), Some(number)) => edits.push(
				issue_edits::queue(&txn, Edit {
					issue_id: issue.id,
					repo: issue.repo.clone(),
					number,
					body: render(fields, next, panel.as_deref())
				})
				.await?
			),
			_ => report.issues_not_edited.push(issue.id)
		}
	}

	let scan_ids: Vec<Option<String>> = if discord_ids.is_empty() {
		vec![None]
	} else {
		discord_ids.iter().cloned().map(Some).collect()
	};
	if !discord_ids.is_empty() || minecraft_name.is_some() {
		for discord_user_id in scan_ids {
			let data = cipher.encrypt_json(&json!({
				"discord_user_id": discord_user_id,
				"minecraft_name": minecraft_name,
			}));
			let item = support_needs_you::ActiveModel {
				id: Set(Uuid::now_v7()),
				kind: Set(SCAN_DATA_REMOVAL.to_owned()),
				issue_id: Set(None),
				ticket_id: Set(None),
				project_id: Set(None),
				incident_id: Set(None),
				asked_at: Set(now),
				reasked_at: Set(None),
				done_at: Set(None),
				data: Set(Some(data))
			}
			.insert(&txn)
			.await?;
			report.needs_you.push(item.id);
		}
	}

	if !ticket_ids.is_empty() {
		SupportTickets::delete_many()
			.filter(support_tickets::Column::Id.is_in(ticket_ids))
			.exec(&txn)
			.await?;
	}
	if !contact_ids.is_empty() {
		SupportContacts::delete_many()
			.filter(support_contacts::Column::Id.is_in(contact_ids))
			.exec(&txn)
			.await?;
	}
	queue_purges(&txn, &keys).await?;
	txn.commit().await?;
	report.files_pending = purge(state, &keys).await?;
	for (repo, number) in &unlinked {
		issue_sync::tracker_attach(repo, *number);
	}

	let staff_events = state.support_runtime.staff_events();
	for ticket in &tickets {
		staff_events.publish(StaffEvent {
			name: TICKET_REMOVED,
			ticket_id: ticket.id,
			appeal: ticket.category.as_deref() == Some(APPEAL),
			data: json!({
				"ticket_id": ticket.id,
				"number": ticket.number,
				REMOVED_AUDIENCE: maintainers.remove(&ticket.id).unwrap_or_default(),
			})
		});
	}

	for edit in edits {
		let issue_id = edit.issue_id;
		if issue_edits::attempt(state, edit).await? {
			report.issues_edited.push(issue_id);
		}
	}
	for issue_id in issue_edits::pending(&state.database).await? {
		if !report.issues_not_edited.contains(&issue_id) {
			report.issues_not_edited.push(issue_id);
		}
	}
	Ok(report)
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportPerson")
		.summary("Delete a person's support data")
		.description(
			"`ADMINISTRATOR` only. Runs the deletion job for an account deletion or a \
			 privacy request, by `user_id`, `discord_user_id` or both. It deletes the \
			 person's contacts (with the stored Discord user name and join date), their \
			 tickets and files, queued messages, uploads and link approvals, ends open \
			 agent turns, deletes deliveries and pointer replies by Discord ID, clears \
			 the replied-to text, names and ID on other people's pointer rows, and \
			 removes alerts that name them. A filed GitHub issue whose body came from a \
			 deleted ticket has its log lines, versions and ticket link removed and \
			 gets a `github_purge` Needs you item (a `transferred_out` issue only gets \
			 the item, a `deleted` one is skipped). A `scan_data_removal` item keeps \
			 the Discord ID and Minecraft name for `scan-data/`. `issues_not_edited` \
			 lists every issue whose GitHub edit is still waiting, from this run or an \
			 earlier one. Failed edits are retried with backoff until they succeed, and \
			 an alert is raised after 5 failures. Stored files are deleted after the \
			 records; `files_pending` counts the ones that couldn't be deleted yet, \
			 which stay on a cleanup list and are retried every hour until they're \
			 gone."
		)
		.tag("support")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate,
	Json(subject): Json<Subject>
) -> SupportResult<Json<Deleted>> {
	let deleted = run(&state, subject).await?;
	tracing::info!(
		admin = staff.user.id,
		contacts = deleted.contacts,
		tickets = deleted.tickets,
		"support data deleted on request"
	);
	Ok(Json(deleted))
}

#[cfg(test)]
mod tests {
	use std::collections::HashSet;

	use uuid::Uuid;

	use super::{Plan, discord_id, plan};

	#[test]
	fn issues_are_edited_only_when_their_body_came_from_a_deleted_ticket() {
		let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
		let linked = [(20, b), (10, a), (30, c)];
		let first: HashSet<Uuid> = [a].into();
		let later: HashSet<Uuid> = [b].into();
		let all: HashSet<Uuid> = [a, b, c].into();

		assert_eq!(plan(true, None, None, &linked, &first), Plan::Edit {
			next: Some((20, b))
		});
		assert_eq!(plan(true, None, None, &linked, &later), Plan::Skip);
		assert_eq!(plan(true, None, None, &linked, &all), Plan::Edit {
			next: None
		});
		assert_eq!(
			plan(true, Some("deleted"), None, &linked, &first),
			Plan::Skip
		);
		assert_eq!(
			plan(true, Some("transferred_out"), None, &linked, &first),
			Plan::AskOnly
		);
		assert_eq!(plan(false, None, None, &linked, &first), Plan::ScrubDraft);
		assert_eq!(plan(false, None, None, &linked, &all), Plan::DropDraft);
		assert_eq!(plan(true, None, None, &[], &first), Plan::Skip);
	}

	#[test]
	fn discord_ids_must_be_digits() {
		assert_eq!(discord_id(None).ok(), Some(None));
		assert_eq!(discord_id(Some("  ".to_owned())).ok(), Some(None));
		assert_eq!(
			discord_id(Some(" 123456789012345678 ".to_owned())).ok(),
			Some(Some("123456789012345678".to_owned()))
		);
		assert!(discord_id(Some("12ab".to_owned())).is_err());
	}
}
