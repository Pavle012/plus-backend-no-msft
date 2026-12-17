use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentKind,
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportChannel,
		SupportDraftState,
		SupportMessageDelivery,
		SupportResolution,
		SupportReviewSource,
		SupportTicketStatus,
		SupportTurnOutcome
	},
	support_agent_turns,
	support_attachments,
	support_contacts,
	support_events,
	support_issues,
	support_messages,
	support_projects,
	support_read_state,
	support_reviews,
	support_staff_status,
	support_ticket_issues,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Statement,
	sea_query::Expr
};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{
	api::support::{
		SupportError,
		SupportResult,
		agent::live,
		contacts,
		feed::{self, OWNERSHIP_EVENTS},
		messages::merge_targets,
		settings::SupportAgentSettings,
		snooze::SnoozeRelease,
		staff::{
			access::{Ownership, owner_of, ownership_of},
			handover::{self, HandoverRequest},
			public_name
		}
	},
	utils::encryption::{CipherError, MessageCipher}
};

const ACTIVITY_SQL: &str = concat!(
	"SELECT t.id, ",
	"(SELECT CASE WHEN e.kind = 'handoff' THEN e.data->>'reason' END ",
	"FROM support_events e WHERE e.ticket_id = t.id AND e.kind = ANY($2) ",
	"ORDER BY e.id DESC LIMIT 1) AS handoff_reason, ",
	"(SELECT CASE WHEN e.kind = 'handoff' THEN ",
	"COALESCE(e.data->>'detail', e.data->>'problem') END ",
	"FROM support_events e WHERE e.ticket_id = t.id AND e.kind = ANY($2) ",
	"ORDER BY e.id DESC LIMIT 1) AS handoff_detail, ",
	"(SELECT max(m.created_at) FROM support_messages m WHERE m.ticket_id = t.id ",
	"AND NOT m.internal AND m.deleted_at IS NULL AND m.delivery = 'sent' ",
	"AND (m.draft_state IS NULL OR m.draft_state = 'sent')) AS last_activity_at, ",
	"(SELECT count(*) FROM support_messages m WHERE m.ticket_id = t.id ",
	"AND m.author_kind = 'agent' AND NOT m.internal AND m.deleted_at IS NULL ",
	"AND (m.draft_state IS NULL OR m.draft_state = 'sent')) AS agent_replies ",
	"FROM support_tickets t WHERE t.id = ANY($1)"
);

const ESCALATED_TO_SQL: &str = concat!(
	"SELECT DISTINCT ON (ticket_id) ticket_id, ",
	"CASE WHEN data->>'action' IN ('escalate', 'next', 'pass') ",
	"THEN (data->>'notified_user_id')::int END AS notified ",
	"FROM support_events WHERE kind = 'escalate' AND ticket_id = ANY($1) ",
	"ORDER BY ticket_id, id DESC"
);

#[derive(Debug, FromQueryResult)]
struct EscalatedToRow {
	ticket_id: Uuid,
	notified: Option<i32>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct StaffRef {
	pub(in crate::api) id: i32,
	pub(in crate::api) name: Option<String>
}

#[derive(Debug, FromQueryResult)]
struct ActivityRow {
	id: Uuid,
	handoff_reason: Option<String>,
	handoff_detail: Option<String>,
	last_activity_at: Option<DateTime<FixedOffset>>,
	agent_replies: Option<i64>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct StaffTicketSummary {
	pub(in crate::api) id: Uuid,
	pub(in crate::api) number: i64,
	pub(in crate::api) subject: String,
	pub(in crate::api) status: SupportTicketStatus,
	pub(in crate::api) category: Option<String>,
	pub(in crate::api) source: SupportChannel,
	pub(in crate::api) ownership: Ownership,
	pub(in crate::api) assignee_id: Option<i32>,
	pub(in crate::api) assignee_name: Option<String>,
	pub(in crate::api) assigned_by_name: Option<String>,
	pub(in crate::api) contact_id: Uuid,
	pub(in crate::api) contact_name: Option<String>,
	pub(in crate::api) priority: i16,
	pub(in crate::api) tags: Vec<String>,
	pub(in crate::api) language: Option<String>,
	pub(in crate::api) project_ids: Vec<Uuid>,
	pub(in crate::api) incident_id: Option<Uuid>,
	pub(in crate::api) resolution: Option<SupportResolution>,
	pub(in crate::api) resolution_detail: Option<String>,
	pub(in crate::api) suggested_resolution: Option<SupportResolution>,
	pub(in crate::api) rating: Option<i16>,
	pub(in crate::api) escalated_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) escalated_to: Option<StaffRef>,
	pub(in crate::api) handover_requests: Vec<HandoverRequest>,
	pub(in crate::api) snoozed_until: Option<DateTime<FixedOffset>>,
	pub(in crate::api) agent_paused_until: Option<DateTime<FixedOffset>>,
	pub(in crate::api) agent_paused_by: Option<i32>,
	pub(in crate::api) agent_paused_by_name: Option<String>,
	pub(in crate::api) up_for_grabs_since: Option<DateTime<FixedOffset>>,
	pub(in crate::api) unreachable: bool,
	pub(in crate::api) solving: bool,
	pub(in crate::api) player_says_solved: bool,
	pub(in crate::api) previous_ticket_id: Option<Uuid>,
	pub(in crate::api) created_at: DateTime<FixedOffset>,
	pub(in crate::api) updated_at: DateTime<FixedOffset>,
	pub(in crate::api) first_response_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) resolved_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) closed_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) snooze_release: Option<SnoozeRelease>,
	pub(in crate::api) owned_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) owner_last_reply_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) owner_away: bool,
	pub(in crate::api) releases_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) handoff_reason: Option<String>,
	pub(in crate::api) handoff_detail: Option<String>,
	pub(in crate::api) last_activity_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) last_agent_action: Option<SupportTurnOutcome>,
	pub(in crate::api) agent_typing: bool,
	pub(in crate::api) draft_ready: bool,
	pub(in crate::api) agent_replies: i64,
	pub(in crate::api) info_gathering: bool,
	pub(in crate::api) unread: Option<bool>,
	pub(in crate::api) contact_uuid: Option<Uuid>,
	pub(in crate::api) contact_discord: bool
}

impl StaffTicketSummary {
	pub(in crate::api) fn of(ticket: &support_tickets::Model) -> Self {
		Self {
			id: ticket.id,
			number: ticket.number,
			subject: ticket.subject.clone(),
			status: ticket.status,
			category: ticket.category.clone(),
			source: ticket.source,
			ownership: ownership_of(ticket),
			assignee_id: ticket.assignee_id,
			assignee_name: None,
			assigned_by_name: None,
			contact_id: ticket.contact_id,
			contact_name: None,
			priority: ticket.priority,
			tags: ticket.tags.clone(),
			language: ticket.language.clone(),
			project_ids: ticket.project_ids.clone(),
			incident_id: ticket.incident_id,
			resolution: ticket.resolution,
			resolution_detail: ticket.resolution_detail.clone(),
			suggested_resolution: ticket.suggested_resolution,
			rating: ticket.rating,
			escalated_at: ticket.escalated_at,
			escalated_to: None,
			handover_requests: Vec::new(),
			snoozed_until: ticket.snoozed_until,
			agent_paused_until: ticket.agent_paused_until,
			agent_paused_by: ticket.agent_paused_by,
			agent_paused_by_name: None,
			up_for_grabs_since: ticket.up_for_grabs_since,
			unreachable: ticket.unreachable_at.is_some(),
			solving: ticket.solve_check.is_some(),
			player_says_solved: ticket.status == SupportTicketStatus::Open
				&& ticket.says_solved_at.is_some(),
			previous_ticket_id: ticket.previous_ticket_id,
			created_at: ticket.created_at,
			updated_at: ticket.updated_at,
			first_response_at: ticket.first_response_at,
			resolved_at: ticket.resolved_at,
			closed_at: ticket.closed_at,
			snooze_release: SnoozeRelease::of(ticket),
			owned_at: ticket.owned_at,
			owner_last_reply_at: ticket.owner_last_reply_at,
			owner_away: false,
			releases_at: None,
			handoff_reason: None,
			handoff_detail: None,
			last_activity_at: None,
			last_agent_action: None,
			agent_typing: false,
			draft_ready: false,
			agent_replies: 0,
			info_gathering: ticket.info_gathering_since.is_some(),
			unread: None,
			contact_uuid: None,
			contact_discord: false
		}
	}

	pub(in crate::api) fn redact(&mut self) { self.contact_uuid = None; }
}

pub(in crate::api) async fn summaries(
	db: &impl ConnectionTrait,
	tickets: &[support_tickets::Model],
	agent: &SupportAgentSettings
) -> Result<Vec<StaffTicketSummary>, DbErr> {
	if tickets.is_empty() {
		return Ok(Vec::new());
	}
	let ids: Vec<Uuid> = tickets.iter().map(|ticket| ticket.id).collect();
	let contact_ids: Vec<Uuid> = tickets.iter().map(|ticket| ticket.contact_id).collect();
	let contacts: HashMap<Uuid, support_contacts::Model> = SupportContacts::find()
		.filter(support_contacts::Column::Id.is_in(contact_ids))
		.all(db)
		.await?
		.into_iter()
		.map(|contact| (contact.id, contact))
		.collect();
	let linked: Vec<i32> = contacts
		.values()
		.filter_map(|contact| contact.user_id)
		.collect();
	let uuids: HashMap<i32, Uuid> = if linked.is_empty() {
		HashMap::new()
	} else {
		User::find()
			.select_only()
			.columns([user::Column::Id, user::Column::MinecraftUuid])
			.filter(user::Column::Id.is_in(linked))
			.into_tuple::<(i32, Uuid)>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	let escalated: Vec<Uuid> = tickets
		.iter()
		.filter(|ticket| ticket.escalated_at.is_some())
		.map(|ticket| ticket.id)
		.collect();
	let escalated_to: HashMap<Uuid, i32> = if escalated.is_empty() {
		HashMap::new()
	} else {
		EscalatedToRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			ESCALATED_TO_SQL,
			[escalated.into()]
		))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|row| Some((row.ticket_id, row.notified?)))
		.collect()
	};
	let mut handovers = handover::open_requests_of(db, tickets).await?;
	let assignees: Vec<i32> = tickets
		.iter()
		.filter_map(|ticket| ticket.assignee_id)
		.collect();
	let names = user_names(
		db,
		assignees
			.iter()
			.copied()
			.chain(tickets.iter().filter_map(|ticket| ticket.assigned_by_id))
			.chain(tickets.iter().filter_map(|ticket| ticket.agent_paused_by))
			.chain(escalated_to.values().copied())
	)
	.await?;
	let away: HashSet<i32> = if assignees.is_empty() {
		HashSet::new()
	} else {
		SupportStaffStatus::find()
			.select_only()
			.column(support_staff_status::Column::UserId)
			.filter(support_staff_status::Column::UserId.is_in(assignees))
			.filter(support_staff_status::Column::AwayUntil.gt(Utc::now().fixed_offset()))
			.into_tuple::<i32>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	let ownership: Vec<String> = OWNERSHIP_EVENTS
		.iter()
		.map(|&kind| kind.to_owned())
		.collect();
	let activity: HashMap<Uuid, ActivityRow> = ActivityRow::find_by_statement(
		Statement::from_sql_and_values(DbBackend::Postgres, ACTIVITY_SQL, [
			ids.clone().into(),
			ownership.into()
		])
	)
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.id, row))
	.collect();
	let drafts = feed::ready_drafts(db, &ids, agent).await?;
	let turns: HashMap<Uuid, support_agent_turns::Model> = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.is_in(ids))
		.distinct_on([support_agent_turns::Column::TicketId])
		.order_by_asc(support_agent_turns::Column::TicketId)
		.order_by_desc(support_agent_turns::Column::StartedAt)
		.order_by_desc(support_agent_turns::Column::Id)
		.all(db)
		.await?
		.into_iter()
		.map(|turn| (turn.ticket_id, turn))
		.collect();
	let now = Utc::now().fixed_offset();
	Ok(tickets
		.iter()
		.map(|ticket| {
			let mut summary = StaffTicketSummary::of(ticket);
			if let Some(contact) = contacts.get(&ticket.contact_id) {
				summary.contact_name = Some(contact.display_name.clone());
				summary.contact_discord = contact.discord_user_id.is_some();
				summary.contact_uuid =
					contact.user_id.and_then(|id| uuids.get(&id)).copied();
			}
			summary.assignee_name =
				ticket.assignee_id.and_then(|id| names.get(&id)).cloned();
			summary.agent_paused_by_name = ticket
				.agent_paused_by
				.and_then(|id| names.get(&id))
				.cloned();
			summary.assigned_by_name =
				ticket.assigned_by_id.and_then(|id| names.get(&id)).cloned();
			summary.owner_away = owner_of(ticket).is_some_and(|id| away.contains(&id));
			summary.escalated_to = escalated_to.get(&ticket.id).map(|&id| StaffRef {
				id,
				name: names.get(&id).cloned()
			});
			summary.handover_requests = handovers.remove(&ticket.id).unwrap_or_default();
			if let Some(row) = activity.get(&ticket.id) {
				if summary.ownership == Ownership::UpForGrabs {
					summary.handoff_reason = row.handoff_reason.clone();
					summary.handoff_detail = row.handoff_detail.clone();
				}
				summary.last_activity_at = row.last_activity_at;
				summary.agent_replies = row.agent_replies.unwrap_or(0);
			}
			summary.draft_ready = summary.ownership == Ownership::Agent
				&& ticket.status != SupportTicketStatus::Closed
				&& drafts.contains_key(&ticket.id);
			if let Some(turn) = turns.get(&ticket.id) {
				summary.last_agent_action = turn.outcome;
				summary.agent_typing = live(turn, now, agent);
			}
			summary
		})
		.collect())
}

pub(in crate::api) async fn staff_unread(
	db: &impl ConnectionTrait,
	user_id: i32,
	ticket_ids: &[Uuid]
) -> Result<HashSet<Uuid>, DbErr> {
	if ticket_ids.is_empty() {
		return Ok(HashSet::new());
	}
	let read: HashMap<Uuid, i64> = SupportReadState::find()
		.filter(support_read_state::Column::UserId.eq(user_id))
		.filter(support_read_state::Column::TicketId.is_in(ticket_ids.to_vec()))
		.all(db)
		.await?
		.into_iter()
		.map(|state| (state.ticket_id, state.last_read_message_id))
		.collect();
	let newest: Vec<(Uuid, Option<i64>)> = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::TicketId)
		.column_as(Expr::cust("max(support_messages.id)"), "newest")
		.filter(support_messages::Column::TicketId.is_in(ticket_ids.to_vec()))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null())
		.group_by(support_messages::Column::TicketId)
		.into_tuple()
		.all(db)
		.await?;
	Ok(newest
		.into_iter()
		.filter_map(|(ticket_id, newest)| {
			let newest = newest?;
			read.get(&ticket_id)
				.is_none_or(|&last| newest > last)
				.then_some(ticket_id)
		})
		.collect())
}

pub(in crate::api) async fn user_names(
	db: &impl ConnectionTrait,
	ids: impl IntoIterator<Item = i32>
) -> Result<HashMap<i32, String>, DbErr> {
	let mut ids: Vec<i32> = ids.into_iter().collect();
	ids.sort_unstable();
	ids.dedup();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(User::find()
		.filter(user::Column::Id.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.map(|user| (user.id, contacts::display_name(&user)))
		.collect())
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct StaffAttachment {
	pub(in crate::api) id: Uuid,
	pub(in crate::api) message_id: i64,
	pub(in crate::api) kind: SupportAttachmentKind,
	pub(in crate::api) storage: SupportAttachmentStorage,
	pub(in crate::api) file_name: String,
	pub(in crate::api) content_type: String,
	pub(in crate::api) size_bytes: i64,
	pub(in crate::api) redacted: bool,
	pub(in crate::api) ready: bool,
	pub(in crate::api) gone_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) created_at: DateTime<FixedOffset>
}

impl From<&support_attachments::Model> for StaffAttachment {
	fn from(value: &support_attachments::Model) -> Self {
		Self {
			id: value.id,
			message_id: value.message_id,
			kind: value.kind,
			storage: value.storage,
			file_name: value.file_name.clone(),
			content_type: value.content_type.clone(),
			size_bytes: value.size_bytes,
			redacted: value.redacted,
			ready: value.storage == SupportAttachmentStorage::DiscordRef
				|| value.s3_key.is_some(),
			gone_at: value.gone_at,
			created_at: value.created_at
		}
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct StaffMessage {
	pub(in crate::api) id: i64,
	pub(in crate::api) ticket_id: Uuid,
	pub(in crate::api) author_kind: SupportAuthorKind,
	pub(in crate::api) author_user_id: Option<i32>,
	pub(in crate::api) author_name: Option<String>,
	pub(in crate::api) author_account_name: Option<String>,
	pub(in crate::api) channel: SupportChannel,
	pub(in crate::api) content: String,
	pub(in crate::api) internal: bool,
	pub(in crate::api) to_agent: bool,
	pub(in crate::api) macro_id: Option<Uuid>,
	pub(in crate::api) delivery: SupportMessageDelivery,
	pub(in crate::api) draft_state: Option<SupportDraftState>,
	pub(in crate::api) draft_actions: Option<Value>,
	pub(in crate::api) awaiting_choice: bool,
	pub(in crate::api) offers_fix: bool,
	pub(in crate::api) on_discord: bool,
	pub(in crate::api) attachment_ids: Vec<Uuid>,
	pub(in crate::api) created_at: DateTime<FixedOffset>,
	pub(in crate::api) queued_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) edited_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) deleted_at: Option<DateTime<FixedOffset>>,
	pub(in crate::api) maintainer: bool,
	pub(in crate::api) flagged: Option<String>,
	pub(in crate::api) merged_into_id: Option<Uuid>
}

async fn maintainers_of(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<HashSet<i32>, DbErr> {
	let mut projects: Vec<Uuid> = SupportTicketIssues::find()
		.select_only()
		.column(support_issues::Column::ProjectId)
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket.id))
		.into_tuple::<Option<Uuid>>()
		.all(db)
		.await?
		.into_iter()
		.flatten()
		.collect();
	projects.extend(ticket.project_ids.iter().copied());
	if projects.is_empty() {
		return Ok(HashSet::new());
	}
	Ok(SupportProjects::find()
		.filter(support_projects::Column::Id.is_in(projects))
		.all(db)
		.await?
		.into_iter()
		.flat_map(|project| project.maintainer_ids)
		.collect())
}

async fn open_flags(
	db: &impl ConnectionTrait,
	message_ids: Vec<i64>
) -> Result<HashMap<i64, String>, DbErr> {
	if message_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let mut flags = HashMap::new();
	for review in SupportReviews::find()
		.filter(support_reviews::Column::MessageId.is_in(message_ids))
		.filter(support_reviews::Column::Source.eq(SupportReviewSource::Flag))
		.filter(support_reviews::Column::Verdict.is_null())
		.order_by_asc(support_reviews::Column::CreatedAt)
		.all(db)
		.await?
	{
		if let (Some(message_id), Some(kind)) = (review.message_id, review.flag_kind) {
			flags.insert(message_id, kind);
		}
	}
	Ok(flags)
}

pub(in crate::api) async fn staff_messages(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	rows: Vec<support_messages::Model>,
	attachments: &[support_attachments::Model]
) -> SupportResult<Vec<StaffMessage>> {
	let staff_authors: Vec<i32> = rows
		.iter()
		.filter(|row| row.author_kind == SupportAuthorKind::Staff)
		.filter_map(|row| row.author_user_id)
		.collect();
	let maintainers = if staff_authors.is_empty() {
		HashSet::new()
	} else {
		maintainers_of(db, ticket).await?
	};
	let names = user_names(db, staff_authors.iter().copied()).await?;
	let shown = public_name::public_names(db, staff_authors).await?;
	let mut flags = open_flags(db, rows.iter().map(|row| row.id).collect()).await?;
	let merged_into = if rows
		.iter()
		.any(|row| row.author_kind == SupportAuthorKind::System)
	{
		merge_targets(db, ticket.id).await?
	} else {
		HashMap::new()
	};
	let mut files: HashMap<i64, Vec<Uuid>> = HashMap::new();
	for attachment in attachments {
		files
			.entry(attachment.message_id)
			.or_default()
			.push(attachment.id);
	}
	rows.into_iter()
		.map(|row| {
			let maintainer = row.author_kind == SupportAuthorKind::Staff
				&& row
					.author_user_id
					.is_some_and(|id| maintainers.contains(&id));
			let author_account_name = match row.author_kind {
				SupportAuthorKind::Staff =>
					row.author_user_id.and_then(|id| names.get(&id)).cloned(),
				_ => None
			};
			let author_name = match row.author_kind {
				SupportAuthorKind::Staff => row
					.author_user_id
					.and_then(|id| shown.get(&id))
					.cloned()
					.or_else(|| author_account_name.clone()),
				SupportAuthorKind::Agent => ticket.persona.clone(),
				_ => None
			};
			Ok(StaffMessage {
				id: row.id,
				ticket_id: row.ticket_id,
				author_kind: row.author_kind,
				author_user_id: row.author_user_id,
				author_name,
				author_account_name,
				channel: row.channel,
				content: cipher.decrypt(&row.content)?,
				internal: row.internal,
				to_agent: row.to_agent,
				macro_id: row.macro_id,
				delivery: row.delivery,
				draft_state: row.draft_state,
				draft_actions: open_json(cipher, row.draft_actions)?,
				awaiting_choice: row.awaiting_choice,
				offers_fix: row.offers_fix,
				on_discord: row.discord_message_id.is_some(),
				attachment_ids: files.remove(&row.id).unwrap_or_default(),
				created_at: row.created_at,
				queued_at: row.queued_at,
				edited_at: row.edited_at,
				deleted_at: row.deleted_at,
				maintainer,
				flagged: flags.remove(&row.id),
				merged_into_id: merged_into.get(&row.id).copied()
			})
		})
		.collect()
}

pub(in crate::api) async fn staff_message(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	row: support_messages::Model
) -> SupportResult<StaffMessage> {
	let attachments = SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.eq(row.id))
		.all(db)
		.await?;
	staff_messages(db, cipher, ticket, vec![row], &attachments)
		.await?
		.pop()
		.ok_or_else(|| SupportError::internal("message view missing"))
}

pub(in crate::api) fn open_json(
	cipher: &MessageCipher,
	value: Option<Value>
) -> Result<Option<Value>, CipherError> {
	match value {
		Some(Value::String(sealed)) if MessageCipher::key_id_of(&sealed).is_some() =>
			cipher.decrypt_json(&Value::String(sealed)).map(Some),
		other => Ok(other)
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct StaffTicketEvent {
	pub(in crate::api) id: i64,
	pub(in crate::api) kind: String,
	pub(in crate::api) actor_user_id: Option<i32>,
	pub(in crate::api) actor_name: Option<String>,
	pub(in crate::api) data: Value,
	pub(in crate::api) created_at: DateTime<FixedOffset>
}

const MAINTAINER_HIDDEN_EVENTS: &[&str] = &["link", "block"];

pub(in crate::api) async fn staff_events(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	rows: Vec<support_events::Model>,
	redacted: bool
) -> SupportResult<Vec<StaffTicketEvent>> {
	let names = user_names(db, rows.iter().filter_map(|row| row.actor_user_id)).await?;
	rows.into_iter()
		.map(|row| {
			let mut data = row.data;
			if redacted && MAINTAINER_HIDDEN_EVENTS.contains(&row.kind.as_str()) {
				data = Value::Object(Default::default());
			} else if row.kind == "edit"
				&& let Some(previous) = data.get_mut("previous")
				&& let Some(sealed) = previous.as_str()
				&& MessageCipher::key_id_of(sealed).is_some()
			{
				*previous = Value::String(cipher.decrypt(sealed)?);
			}
			Ok(StaffTicketEvent {
				id: row.id,
				actor_name: row.actor_user_id.and_then(|id| names.get(&id)).cloned(),
				kind: row.kind,
				actor_user_id: row.actor_user_id,
				data,
				created_at: row.created_at
			})
		})
		.collect()
}
