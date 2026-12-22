use chrono::{DateTime, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAuthorKind,
		SupportChannel,
		SupportChoiceOutcome,
		SupportResolution,
		SupportTicketStatus
	},
	support_attachments,
	support_contacts,
	support_dm_choices,
	support_messages,
	support_screenings,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	NotSet,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	Statement,
	sea_query::{Expr, SimpleExpr}
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::support::{
		agent::{assign, tracked},
		attachments,
		copy,
		discord::{self, Say},
		events,
		guardrails,
		held,
		localized,
		messages::{self, NewMessage},
		persona,
		projects,
		screening,
		settings::{AgentMode, SupportAgentSettings, SupportSettings},
		solve_check,
		sweepers
	},
	utils::encryption::MessageCipher
};

pub(super) const UNSOLVED: [SupportTicketStatus; 3] = [
	SupportTicketStatus::Open,
	SupportTicketStatus::Pending,
	SupportTicketStatus::OnHold
];

pub(super) struct NewTicket {
	pub(super) contact_id: Uuid,
	pub(super) source: SupportChannel,
	pub(super) category: Option<String>,
	pub(super) subject: String,
	pub(super) language: Option<String>,
	pub(super) client_info: Option<Value>,
	pub(super) project_ids: Vec<Uuid>,
	pub(super) previous_ticket_id: Option<Uuid>,
	pub(super) idempotency_key: Option<String>
}

pub(super) async fn insert(
	db: &impl ConnectionTrait,
	ticket: NewTicket
) -> Result<support_tickets::Model, DbErr> {
	let now = Utc::now().fixed_offset();
	let inserted = SupportTickets::insert(support_tickets::ActiveModel {
		id: Set(Uuid::now_v7()),
		contact_id: Set(ticket.contact_id),
		status: Set(SupportTicketStatus::Open),
		category: Set(ticket.category),
		subject: Set(ticket.subject),
		source: Set(ticket.source),
		priority: Set(0),
		language: Set(ticket.language),
		tags: Set(Vec::new()),
		previous_ticket_id: Set(ticket.previous_ticket_id),
		client_info: Set(ticket.client_info),
		project_ids: Set(ticket.project_ids),
		ai_disclosed: Set(false),
		idempotency_key: Set(ticket.idempotency_key),
		up_for_grabs_since: Set(Some(now)),
		created_at: Set(now),
		updated_at: Set(now),
		..Default::default()
	})
	.exec_with_returning(db)
	.await?;
	SupportContacts::update_many()
		.col_expr(
			support_contacts::Column::ActiveTicketId,
			Expr::value(Option::<Uuid>::None)
		)
		.col_expr(
			support_contacts::Column::NewTicketAt,
			Expr::value(Option::<DateTime<Utc>>::None)
		)
		.filter(support_contacts::Column::Id.eq(inserted.contact_id))
		.exec(db)
		.await?;
	Ok(inserted)
}

pub(super) async fn by_id(
	db: &impl ConnectionTrait,
	id: Uuid
) -> Result<Option<support_tickets::Model>, DbErr> {
	SupportTickets::find_by_id(id).one(db).await
}

pub(super) async fn lock(
	db: &impl ConnectionTrait,
	id: Uuid
) -> Result<Option<support_tickets::Model>, DbErr> {
	SupportTickets::find_by_id(id)
		.lock_exclusive()
		.one(db)
		.await
}

pub(super) async fn of_contact(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	id: Uuid
) -> Result<Option<support_tickets::Model>, DbErr> {
	SupportTickets::find_by_id(id)
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.one(db)
		.await
}

fn not_split() -> SimpleExpr {
	Expr::cust(
		"NOT EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = \
		 support_tickets.id AND e.kind = 'merge' AND e.data->>'action' = 'split_from')"
	)
}

pub(super) async fn unsolved_of(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> Result<Vec<support_tickets::Model>, DbErr> {
	SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::Status.is_in(UNSOLVED))
		.order_by_asc(support_tickets::Column::Number)
		.all(db)
		.await
}

pub(super) async fn created_since(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	since: DateTime<Utc>
) -> Result<Vec<support_tickets::Model>, DbErr> {
	SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::CreatedAt.gte(since.fixed_offset()))
		.filter(not_split())
		.order_by_asc(support_tickets::Column::CreatedAt)
		.all(db)
		.await
}

pub(super) async fn last_closed(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> Result<Option<support_tickets::Model>, DbErr> {
	SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::Status.eq(SupportTicketStatus::Closed))
		.order_by_desc(support_tickets::Column::ClosedAt)
		.one(db)
		.await
}

pub(super) async fn waiting_choices(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Vec<support_dm_choices::Model>, DbErr> {
	SupportDmChoices::find()
		.filter(support_dm_choices::Column::TicketId.eq(ticket_id))
		.filter(support_dm_choices::Column::Outcome.is_null())
		.all(db)
		.await
}

/// `picked` is the resolution to close with. Without one the ticket keeps its
/// own.
pub(super) async fn close(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	picked: Option<(SupportResolution, Option<String>)>,
	actor: Option<i32>,
	reason: &str
) -> Result<(support_tickets::Model, Vec<Uuid>), DbErr> {
	let choices = waiting_choices(db, ticket.id)
		.await?
		.into_iter()
		.map(|choice| choice.id)
		.collect();
	held::drop_held(db, ticket.id, "closed").await?;
	let (resolution, detail) = picked
		.clone()
		.or_else(|| Some((ticket.resolution?, ticket.resolution_detail.clone())))
		.unwrap_or((SupportResolution::WontFix, None));
	tracked::finish_all(db, ticket.id, resolution, detail, actor, reason).await?;
	let previous = ticket.status;
	let now = Utc::now().fixed_offset();
	let resolved_at = ticket.resolved_at.unwrap_or(now);
	let mut active: support_tickets::ActiveModel = ticket.into();
	if let Some((resolution, detail)) = picked {
		active.resolution = Set(Some(resolution));
		active.resolution_detail = Set(detail);
		active.resolved_at = Set(Some(resolved_at));
	}
	active.status = Set(SupportTicketStatus::Closed);
	active.closed_at = Set(Some(now));
	active.updated_at = Set(now);
	active.pending_since = Set(None);
	active.greeting_hold_at = Set(None);
	active.solve_check = Set(None);
	active.info_gathering_since = Set(None);
	let closed = active.update(db).await?;
	events::write(
		db,
		closed.id,
		actor,
		"status",
		json!({ "from": previous, "to": SupportTicketStatus::Closed, "reason": reason })
	)
	.await?;
	Ok((closed, choices))
}

/// Resolves for anything but a person choosing to resolve this ticket: a clock,
/// a rule, a filed issue or a sent fix. Answers `Err` with the kept ticket
/// while [`tracked::keep_owed`] finds work owed; `silence` is its flag.
pub(super) async fn auto_resolve(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	resolution: SupportResolution,
	detail: Option<String>,
	actor: Option<i32>,
	reason: &str,
	silence: bool
) -> Result<Result<support_tickets::Model, tracked::Reconciled>, DbErr> {
	match tracked::keep_owed(db, ticket, actor, silence).await? {
		Ok(kept) => Ok(Err(kept)),
		Err(ticket) => resolve(db, ticket, resolution, detail, actor, reason)
			.await
			.map(Ok)
	}
}

/// Resolves whatever is still owed and finishes every tracked issue. Only for a
/// person's own choice, or after the caller checked the issues; anything
/// automatic goes through [`auto_resolve`].
pub(super) async fn resolve(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	resolution: SupportResolution,
	detail: Option<String>,
	actor: Option<i32>,
	reason: &str
) -> Result<support_tickets::Model, DbErr> {
	held::drop_held(db, ticket.id, "resolved").await?;
	tracked::finish_all(db, ticket.id, resolution, detail.clone(), actor, reason).await?;
	let previous = ticket.status;
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(SupportTicketStatus::Resolved);
	active.resolution = Set(Some(resolution));
	active.resolution_detail = Set(detail);
	active.resolved_at = Set(Some(now));
	active.updated_at = Set(now);
	active.pending_since = Set(None);
	active.reminded_at = Set(None);
	active.greeting_hold_at = Set(None);
	active.solve_check = Set(None);
	active.info_gathering_since = Set(None);
	let resolved = active.update(db).await?;
	events::write(
		db,
		resolved.id,
		actor,
		"status",
		json!({
			"from": previous,
			"to": SupportTicketStatus::Resolved,
			"resolution": resolution,
			"reason": reason,
		})
	)
	.await?;
	Ok(resolved)
}

pub(super) fn player_choice(
	ticket: &support_tickets::Model,
	self_resolved: bool
) -> (SupportResolution, Option<String>) {
	if self_resolved {
		return (SupportResolution::SelfResolved, None);
	}
	match ticket.suggested_resolution {
		Some(SupportResolution::ThirdPartyMod) => match ticket
			.resolution_detail
			.clone()
			.filter(|detail| !detail.trim().is_empty())
		{
			Some(detail) => (SupportResolution::ThirdPartyMod, Some(detail)),
			None => (SupportResolution::Fixed, None)
		},
		Some(suggested) => (suggested, None),
		None => (SupportResolution::Fixed, None)
	}
}

#[derive(Clone, Copy)]
pub(super) struct Release<'a> {
	pub(super) cipher: &'a MessageCipher,
	pub(super) daily_bytes: u64
}

impl<'a> Release<'a> {
	pub(super) fn new(cipher: &'a MessageCipher, settings: &SupportSettings) -> Self {
		Self {
			cipher,
			daily_bytes: settings.limits.daily_ticket_bytes
		}
	}
}

pub(super) struct Reopened {
	pub(super) ticket: support_tickets::Model,
	pub(super) released_choices: Vec<support_dm_choices::Model>
}

pub(super) async fn reopen(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	reason: &str,
	decide_choices_as: Option<(SupportChoiceOutcome, Release<'_>)>
) -> Result<Reopened, DbErr> {
	let previous = ticket.status;
	let resolution = ticket.resolution;
	let now = Utc::now().fixed_offset();
	let mut released_choices = Vec::new();
	if let Some((outcome, release)) = decide_choices_as {
		for choice in waiting_choices(db, ticket.id).await? {
			released_choices.push(
				decide_choice(db, release, choice, outcome, Some(ticket.id), None).await?
			);
		}
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(SupportTicketStatus::Open);
	active.resolution = Set(None);
	active.resolution_detail = Set(None);
	active.resolved_at = Set(None);
	active.pending_since = Set(None);
	active.reminded_at = Set(None);
	active.greeting_hold_at = Set(None);
	active.updated_at = Set(now);
	let reopened = active.update(db).await?;
	events::write(
		db,
		reopened.id,
		actor,
		"status",
		json!({
			"from": previous,
			"to": SupportTicketStatus::Open,
			"reason": reason,
			"resolution": resolution,
		})
	)
	.await?;
	Ok(Reopened {
		ticket: reopened,
		released_choices
	})
}

pub(super) async fn awaiting_file_keys(
	db: &impl ConnectionTrait,
	choice_id: Uuid
) -> Result<Vec<String>, DbErr> {
	let ids: Vec<i64> = SupportMessages::find()
		.filter(support_messages::Column::ChoiceId.eq(choice_id))
		.filter(support_messages::Column::AwaitingChoice.eq(true))
		.all(db)
		.await?
		.into_iter()
		.map(|row| row.id)
		.collect();
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	Ok(SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|row| row.s3_key)
		.collect())
}

pub(super) async fn decide_choice(
	db: &impl ConnectionTrait,
	release: Release<'_>,
	choice: support_dm_choices::Model,
	outcome: SupportChoiceOutcome,
	result_ticket_id: Option<Uuid>,
	refusal: Option<String>
) -> Result<support_dm_choices::Model, DbErr> {
	let now = Utc::now().fixed_offset();
	let ticket_id = choice.ticket_id;
	let choice_id = choice.id;
	let over_daily = match result_ticket_id {
		Some(result_ticket_id) =>
			attachments::over_daily_held(
				db,
				choice_id,
				ticket_id,
				result_ticket_id,
				release.daily_bytes
			)
			.await?,
		None => Vec::new()
	};
	let mut active: support_dm_choices::ActiveModel = choice.into();
	active.outcome = Set(Some(outcome));
	active.decided_at = Set(Some(now));
	active.result_ticket_id = Set(result_ticket_id);
	active.refusal = Set(refusal.clone());
	let decided = active.update(db).await?;
	let waiting = SupportMessages::find()
		.filter(support_messages::Column::ChoiceId.eq(choice_id))
		.filter(support_messages::Column::AwaitingChoice.eq(true))
		.order_by_asc(support_messages::Column::Id)
		.all(db)
		.await?;
	for row in waiting {
		let Some(result_ticket_id) = result_ticket_id else {
			SupportMessages::delete_by_id(row.id).exec(db).await?;
			continue;
		};
		let discord_message_id = row.discord_message_id.clone();
		let old_id = row.id;
		let old_ticket_id = row.ticket_id;
		let mut active: support_messages::ActiveModel = row.into();
		active.id = NotSet;
		active.ticket_id = Set(result_ticket_id);
		active.awaiting_choice = Set(false);
		active.discord_message_id = Set(None);
		active.created_at = Set(now);
		let moved = active.insert(db).await?;
		SupportAttachments::update_many()
			.col_expr(
				support_attachments::Column::MessageId,
				Expr::value(moved.id)
			)
			.filter(support_attachments::Column::MessageId.eq(old_id))
			.exec(db)
			.await?;
		move_message_refs(db, old_ticket_id, old_id, result_ticket_id, moved.id).await?;
		SupportMessages::delete_by_id(old_id).exec(db).await?;
		if discord_message_id.is_some() {
			let mut active: support_messages::ActiveModel = moved.into();
			active.discord_message_id = Set(discord_message_id);
			active.update(db).await?;
		}
	}
	if let Some(result_ticket_id) = result_ticket_id
		&& !over_daily.is_empty()
	{
		drop_over_daily(db, release, &decided, result_ticket_id, over_daily).await?;
	}
	events::write(
		db,
		ticket_id,
		None,
		"choice",
		json!({
			"choice_id": choice_id,
			"outcome": outcome,
			"result_ticket_id": result_ticket_id,
			"refusal": refusal,
		})
	)
	.await?;
	Ok(decided)
}

async fn drop_over_daily(
	db: &impl ConnectionTrait,
	release: Release<'_>,
	choice: &support_dm_choices::Model,
	ticket_id: Uuid,
	over_daily: Vec<support_attachments::Model>
) -> Result<(), DbErr> {
	let ids: Vec<Uuid> = over_daily.iter().map(|row| row.id).collect();
	let keys: Vec<String> = over_daily
		.iter()
		.filter_map(|row| row.s3_key.clone())
		.collect();
	SupportAttachments::update_many()
		.col_expr(
			support_attachments::Column::GoneAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.col_expr(
			support_attachments::Column::S3Key,
			Expr::value(Option::<String>::None)
		)
		.filter(support_attachments::Column::Id.is_in(ids))
		.exec(db)
		.await?;
	sweepers::queue_purges(db, &keys).await?;
	let Some(discord_user_id) = SupportContacts::find_by_id(choice.contact_id)
		.one(db)
		.await?
		.and_then(|contact| contact.discord_user_id)
	else {
		return Ok(());
	};
	let mut notes = Vec::new();
	for row in &over_daily {
		let daily = attachments::daily_cap(&row.file_name, release.daily_bytes);
		let retry_at = attachments::daily_frees_at(
			db,
			ticket_id,
			row.size_bytes.max(0) as u64,
			daily,
			None
		)
		.await?;
		notes.push(copy::daily_bytes(
			daily,
			&row.file_name,
			&copy::discord_time(retry_at)
		));
	}
	discord::say(
		db,
		release.cipher,
		&discord_user_id,
		Say::text(Some(ticket_id), &notes.join("\n\n"))
	)
	.await?;
	Ok(())
}

const MOVE_MESSAGE_EVENTS: &str = "UPDATE support_events
	SET ticket_id = $1, data = jsonb_set(data, '{message_id}', to_jsonb($2::bigint))
	WHERE ticket_id = $3 AND kind IN ('edit', 'delete', 'screen')
	AND data->>'message_id' = $4";

const MOVE_ATTACHMENT_EVENTS: &str = "UPDATE support_events SET ticket_id = $1
	WHERE ticket_id = $2 AND kind = 'screen' AND data->>'attachment_id' = ANY($3)";

pub(super) async fn move_message_refs(
	db: &impl ConnectionTrait,
	old_ticket_id: Uuid,
	old_id: i64,
	ticket_id: Uuid,
	new_id: i64
) -> Result<(), DbErr> {
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		MOVE_MESSAGE_EVENTS,
		[
			ticket_id.into(),
			new_id.into(),
			old_ticket_id.into(),
			old_id.to_string().into()
		]
	))
	.await?;
	SupportScreenings::update_many()
		.col_expr(
			support_screenings::Column::ItemId,
			Expr::value(new_id.to_string())
		)
		.col_expr(support_screenings::Column::TicketId, Expr::value(ticket_id))
		.filter(support_screenings::Column::Source.eq(screening::MESSAGE))
		.filter(support_screenings::Column::ItemId.eq(old_id.to_string()))
		.exec(db)
		.await?;
	let attachment_ids: Vec<String> = SupportAttachments::find()
		.select_only()
		.column(support_attachments::Column::Id)
		.filter(support_attachments::Column::MessageId.eq(new_id))
		.into_tuple::<Uuid>()
		.all(db)
		.await?
		.into_iter()
		.map(|id| id.to_string())
		.collect();
	if attachment_ids.is_empty() {
		return Ok(());
	}
	let keys: Vec<String> = attachment_ids
		.iter()
		.flat_map(|id| [id.clone(), format!("summary:{id}"), format!("slice:{id}")])
		.collect();
	SupportScreenings::update_many()
		.col_expr(support_screenings::Column::TicketId, Expr::value(ticket_id))
		.filter(support_screenings::Column::Source.is_in([
			screening::FILE_NAME,
			screening::DIGEST,
			screening::LOG_SLICE
		]))
		.filter(support_screenings::Column::ItemId.is_in(keys))
		.exec(db)
		.await?;
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		MOVE_ATTACHMENT_EVENTS,
		[
			ticket_id.into(),
			old_ticket_id.into(),
			attachment_ids.into()
		]
	))
	.await?;
	Ok(())
}

pub(super) async fn by_idempotency_key(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	key: &str,
	window_secs: u64
) -> Result<Option<support_tickets::Model>, DbErr> {
	let since = Utc::now() - TimeDelta::seconds(window_secs as i64);
	SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::IdempotencyKey.eq(key))
		.filter(support_tickets::Column::CreatedAt.gt(since))
		.one(db)
		.await
}

pub(super) async fn release_idempotency_key(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	key: &str
) -> Result<(), DbErr> {
	SupportTickets::update_many()
		.col_expr(
			support_tickets::Column::IdempotencyKey,
			Expr::value(Option::<String>::None)
		)
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::IdempotencyKey.eq(key))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn start_pending_clock(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<(), DbErr> {
	if ticket.status != SupportTicketStatus::Pending
		|| ticket.pending_since.is_some()
		|| solve_check::unasked(ticket)
	{
		return Ok(());
	}
	SupportTickets::update_many()
		.col_expr(
			support_tickets::Column::PendingSince,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(support_tickets::Column::Id.eq(ticket.id))
		.filter(support_tickets::Column::PendingSince.is_null())
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn released_messages(
	db: &impl ConnectionTrait,
	choice_id: Uuid
) -> Result<Vec<support_messages::Model>, DbErr> {
	SupportMessages::find()
		.filter(support_messages::Column::ChoiceId.eq(choice_id))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.order_by_asc(support_messages::Column::Id)
		.all(db)
		.await
}

pub(super) async fn touch(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	status: Option<SupportTicketStatus>
) -> Result<support_tickets::Model, DbErr> {
	let previous = ticket.status;
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	if let Some(status) = status.filter(|status| *status != previous) {
		active.status = Set(status);
		if status == SupportTicketStatus::Open {
			active.pending_since = Set(None);
			active.reminded_at = Set(None);
			active.greeting_hold_at = Set(None);
		}
	}
	active.updated_at = Set(now);
	let updated = active.update(db).await?;
	if updated.status != previous {
		events::write(
			db,
			updated.id,
			None,
			"status",
			json!({ "from": previous, "to": updated.status, "reason": "contact_reply" })
		)
		.await?;
	}
	Ok(updated)
}

pub(super) struct Opening {
	pub(super) welcome: support_messages::Model,
	pub(super) mode: AgentMode,
	pub(super) first: support_messages::Model,
	pub(super) greeting: Option<support_messages::Model>,
	pub(super) ticket: support_tickets::Model
}

pub(super) struct FirstMessage<'a> {
	pub(super) content: &'a str,
	pub(super) attachments: usize,
	pub(super) author_user_id: Option<i32>,
	pub(super) discord_message_id: Option<String>,
	pub(super) idempotency_key: Option<String>,
	pub(super) channel: SupportChannel
}

pub(super) struct Welcome<'a> {
	pub(super) mode: AgentMode,
	pub(super) persona: Option<&'a str>,
	pub(super) shown: bool
}

pub(super) async fn write_welcome(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model,
	welcome: Welcome<'_>
) -> Result<(support_tickets::Model, support_messages::Model), DbErr> {
	let persona = match (&ticket.persona, welcome.persona) {
		(Some(persona), _) => persona.clone(),
		(None, Some(persona)) => persona.to_owned(),
		(None, None) => persona::chosen(agent, ticket.contact_id, ticket.id).to_owned()
	};
	let disclosed = welcome.shown && welcome.mode == AgentMode::Send;
	let ticket = if ticket.persona.as_deref() != Some(persona.as_str())
		|| (disclosed && !ticket.ai_disclosed)
	{
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.persona = Set(Some(persona.clone()));
		if disclosed {
			active.ai_disclosed = Set(true);
		}
		active.update(db).await?
	} else {
		ticket
	};
	let message = messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::System),
		channel: Some(ticket.source),
		content: &localized::welcome(
			ticket.language.as_deref(),
			&settings.help_url,
			welcome.mode,
			&persona
		),
		..Default::default()
	})
	.await?;
	Ok((ticket, message))
}

pub(super) async fn mark_disclosed(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	if ticket.ai_disclosed {
		return Ok(ticket);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.ai_disclosed = Set(true);
	active.update(db).await
}

pub(super) async fn write_opening(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model,
	first: FirstMessage<'_>
) -> Result<Opening, DbErr> {
	let keyword_project = if ticket.project_ids.is_empty() {
		projects::keyword_project(db, first.content).await?
	} else {
		None
	};
	let ticket = match keyword_project {
		Some(project_id) => {
			let mut active: support_tickets::ActiveModel = ticket.into();
			active.project_ids = Set(vec![project_id]);
			active.update(db).await?
		}
		None => ticket
	};
	let plan = assign::plan_new(db, agent, &ticket).await?;
	let shown = ticket.source != SupportChannel::Discord;
	let (ticket, welcome) = write_welcome(db, cipher, settings, agent, ticket, Welcome {
		mode: plan.welcome,
		persona: None,
		shown
	})
	.await?;
	let first_message = messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::Contact),
		author_user_id: first.author_user_id,
		channel: Some(first.channel),
		content: first.content,
		discord_message_id: first.discord_message_id,
		idempotency_key: first.idempotency_key,
		..Default::default()
	})
	.await?;
	events::write(
		db,
		ticket.id,
		None,
		"status",
		json!({ "to": SupportTicketStatus::Open, "reason": "created", "source": ticket.source })
	)
	.await?;
	if let Some(project_id) = keyword_project {
		projects::write_keyword_event(db, ticket.id, project_id).await?;
	}

	let ticket = assign::take_new(db, plan, ticket).await?;
	let (ticket, greeting) = hold_if_greeting(
		db,
		cipher,
		agent,
		ticket,
		first.content,
		first.attachments
	)
	.await?;
	Ok(Opening {
		welcome,
		mode: plan.welcome,
		first: first_message,
		greeting,
		ticket
	})
}

pub(super) async fn hold_if_greeting(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model,
	content: &str,
	attachments: usize
) -> Result<(support_tickets::Model, Option<support_messages::Model>), DbErr> {
	if guardrails::human_only_category(ticket.category.as_deref(), agent)
		|| !is_greeting_only(content, attachments, agent)
	{
		return Ok((ticket, None));
	}
	let greeting = messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::System),
		channel: Some(ticket.source),
		content: copy::GREETING_ONLY,
		..Default::default()
	})
	.await?;
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(SupportTicketStatus::Pending);
	active.greeting_hold_at = Set(Some(now));
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket.id,
		None,
		"status",
		json!({ "from": SupportTicketStatus::Open, "to": SupportTicketStatus::Pending, "reason": "greeting_only" }),
	)
	.await?;
	Ok((ticket, Some(greeting)))
}

const HANDOFF_WORDS: &[&str] = &[
	"human",
	"person",
	"staff",
	"admin",
	"moderator",
	"refund",
	"chargeback",
	"hacked",
	"stolen",
	"scam",
	"lost",
	"deleted",
	"password",
	"email"
];

pub(super) fn needs_person(content: &str) -> bool {
	let lower = content.to_lowercase();
	lower
		.split(|character: char| !character.is_alphanumeric())
		.any(|word| HANDOFF_WORDS.contains(&word))
}

const GREETING_WORDS: &str =
	"hi hii hey heyy hello helo yo sup hiya howdy good morning evening afternoon there \
	 guys all everyone team bro man dude support help helpp pls plz please i im we need \
	 want have got get a an some the question can could you u someone anyone somebody \
	 anybody me here thanks thank ty hola hallo salut bonjour ola czesc merhaba privet \
	 ayuda hilfe привет помогите";

pub(super) fn is_greeting_only(
	content: &str,
	attachments: usize,
	agent: &SupportAgentSettings
) -> bool {
	attachments == 0
		&& content.trim().chars().count() < 20
		&& content
			.to_lowercase()
			.replace(['\'', '’'], "")
			.split(|character: char| !character.is_alphanumeric())
			.filter(|word| !word.is_empty())
			.all(|word| GREETING_WORDS.split(' ').any(|known| known == word))
		&& !needs_person(content)
		&& !guardrails::needs_staff(content, agent)
}

pub(super) async fn count_unsolved(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> Result<u64, DbErr> {
	SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::Status.is_in(UNSOLVED))
		.count(db)
		.await
}

#[cfg(test)]
mod tests {
	use super::{is_greeting_only, needs_person};
	use crate::api::support::settings::SupportAgentSettings;

	#[test]
	fn short_first_messages_are_held_unless_they_ask_for_a_person() {
		let agent = SupportAgentSettings::default();
		assert!(is_greeting_only("hi", 0, &agent));
		assert!(is_greeting_only("help", 0, &agent));
		assert!(is_greeting_only("Hey, I need help!", 0, &agent));
		assert!(is_greeting_only("👋", 0, &agent));
		assert!(!is_greeting_only("hi my game crash", 0, &agent));
		assert!(!is_greeting_only("my fps dying", 0, &agent));
		assert!(!is_greeting_only("hi", 1, &agent));
		assert!(!is_greeting_only("my account got hacked", 0, &agent));
		assert!(!is_greeting_only("I need a human", 0, &agent));
		assert!(!is_greeting_only("payment", 0, &agent));
		assert!(!is_greeting_only(
			"The game crashes when I open my inventory",
			0,
			&agent
		));
		assert!(needs_person("Can I get a REFUND?"));
		assert!(!needs_person("personally I think"));
	}
}
