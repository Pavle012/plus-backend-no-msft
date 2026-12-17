use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportChannel,
		SupportChoiceOutcome,
		SupportChoiceSource,
		SupportTicketStatus
	},
	support_attachments,
	support_dm_choices,
	support_messages,
	support_queued_messages,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	Set,
	sea_query::Expr
};
use serde_json::json;
use uuid::Uuid;

const PANEL_WINDOW_HOURS: i64 = 24;

use crate::api::{
	ApiState,
	support::{
		SupportResult,
		agent::{assign, handoff::GATHERING_EVENT, pacing},
		copy,
		deliveries::{self, PRIMARY, SECONDARY},
		discord::{self, Say},
		events,
		guardrails,
		incidents,
		intake::{ContactMessage, Context},
		language,
		limits::{self, NewTicketCheck, Refusal},
		messages::{self, NewMessage},
		settings::AgentMode,
		sweepers,
		tickets::{self, NewTicket, Release, Welcome}
	}
};

pub(super) struct Opened {
	pub(super) ticket: support_tickets::Model,
	pub(super) rows: Vec<support_messages::Model>,
	pub(super) displaced: Option<support_tickets::Model>
}

pub(super) struct Refused {
	pub(super) refusal: Refusal,
	pub(super) dropped_keys: Vec<String>
}

pub(super) enum Decided {
	Opened(Box<Opened>),
	Refused(Box<Refused>)
}

#[derive(Default)]
pub(super) struct Settled {
	pub(super) opened: Vec<Opened>,
	pub(super) closed: Vec<support_tickets::Model>,
	pub(super) dropped_keys: Vec<String>
}

pub(super) async fn delete_dropped(state: &ApiState, keys: &[String]) {
	if let Err(error) = sweepers::purge(state, keys).await {
		tracing::warn!(error = %error, "couldn't delete dropped support files from storage");
	}
}

pub(super) async fn waiting_for(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	slot: i16
) -> Result<Option<support_dm_choices::Model>, DbErr> {
	SupportDmChoices::find()
		.filter(support_dm_choices::Column::ContactId.eq(contact_id))
		.filter(support_dm_choices::Column::Slot.eq(slot))
		.filter(support_dm_choices::Column::Outcome.is_null())
		.one(db)
		.await
}

pub(super) struct Held {
	pub(super) message: support_messages::Model
}

pub(super) async fn hold(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	ticket: &support_tickets::Model,
	slot: i16,
	message: ContactMessage<'_>
) -> Result<Held, DbErr> {
	let existing = waiting_for(db, context.contact.id, slot).await?;
	let asked = existing.is_none();
	let choice = match existing {
		Some(choice) => choice,
		None =>
			SupportDmChoices::insert(support_dm_choices::ActiveModel {
				id: Set(Uuid::now_v7()),
				ticket_id: Set(ticket.id),
				contact_id: Set(context.contact.id),
				slot: Set(slot),
				created_at: Set(Utc::now().fixed_offset()),
				source: Set(SupportChoiceSource::Dm),
				..Default::default()
			})
			.exec_with_returning(db)
			.await?,
	};
	let row = messages::insert(db, context.cipher, NewMessage {
		ticket_id: choice.ticket_id,
		author_kind: Some(SupportAuthorKind::Contact),
		author_user_id: message.author_user_id,
		channel: Some(message.channel),
		content: message.content,
		discord_message_id: message.discord_message_id.clone(),
		discord_slot: message.discord_slot,
		awaiting_choice: true,
		choice_id: Some(choice.id),
		..Default::default()
	})
	.await?;
	if asked && let Some(discord_user_id) = context.contact.discord_user_id.as_deref() {
		discord::say(db, context.cipher, slot, discord_user_id, Say {
			ticket_id: Some(ticket.id),
			message_id: None,
			content: &copy::choice_question(ticket.number, &ticket.subject),
			components: deliveries::rows(vec![
				deliveries::button(
					PRIMARY,
					copy::SAME_PROBLEM,
					&discord::same_id(choice.id)
				),
				deliveries::button(
					SECONDARY,
					copy::SOMETHING_NEW,
					&discord::new_id(choice.id)
				),
			]),
			extra: json!({
				"choice_id": choice.id,
				"reply_to": message.discord_message_id,
			})
		})
		.await?;
	}
	Ok(Held { message: row })
}

pub(super) async fn decide_as_new(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	choice: support_dm_choices::Model,
	outcome: SupportChoiceOutcome,
	orphans: &mut Vec<Uuid>
) -> SupportResult<Decided> {
	let refusal = limits::check_new_ticket(
		db,
		context.settings,
		context.contact,
		context.user,
		NewTicketCheck {
			follow_up: outcome == SupportChoiceOutcome::ClosedNew,
			open_cap: true,
			alt: context.alt
		}
	)
	.await?;
	if let Some(refusal) = refusal {
		let slot = choice.slot;
		let dropped_keys = tickets::awaiting_file_keys(db, choice.id).await?;
		sweepers::queue_purges(db, &dropped_keys).await?;
		follow_queued(db, &choice, None).await?;
		tickets::decide_choice(
			db,
			Release::new(context.cipher, context.settings),
			choice,
			outcome,
			None,
			Some(refusal.code().to_owned())
		)
		.await?;
		if let Some(discord_user_id) = context.contact.discord_user_id.as_deref() {
			let text = match (&refusal, outcome) {
				(Refusal::OpenTickets(_), SupportChoiceOutcome::ClosedNew) =>
					refusal.game_text(context.settings),
				_ => refusal.discord_text(context.settings)
			};
			discord::say(
				db,
				context.cipher,
				slot,
				discord_user_id,
				Say::text(None, &text)
			)
			.await?;
		}
		return Ok(Decided::Refused(Box::new(Refused {
			refusal,
			dropped_keys
		})));
	}

	let first = SupportMessages::find()
		.filter(support_messages::Column::ChoiceId.eq(choice.id))
		.filter(support_messages::Column::AwaitingChoice.eq(true))
		.order_by_asc(support_messages::Column::Id)
		.all(db)
		.await?;
	let first_content = match first.first() {
		Some(row) => context.cipher.decrypt(&row.content)?,
		None => String::new()
	};
	let attachments = match first.first() {
		Some(row) => SupportAttachments::find()
			.filter(support_attachments::Column::MessageId.eq(row.id))
			.all(db)
			.await?
			.len(),
		None => 0
	};

	let taken = tickets::take_slot(db, context.contact.id, None).await?;
	orphans.extend(
		taken
			.orphaned_choices
			.into_iter()
			.filter(|id| *id != choice.id)
	);
	let ticket = tickets::insert(db, NewTicket {
		contact_id: context.contact.id,
		source: SupportChannel::Discord,
		category: None,
		subject: messages::subject_for(&first_content, context.agent),
		language: language::for_new_ticket(SupportChannel::Discord, &first_content),
		client_info: None,
		project_ids: Vec::new(),
		previous_ticket_id: None,
		idempotency_key: None,
		slot: taken.slot
	})
	.await?;
	let plan = assign::plan_new(db, context.agent, &ticket).await?;
	let (ticket, welcome) = tickets::write_welcome(
		db,
		context.cipher,
		context.settings,
		context.agent,
		ticket,
		Welcome {
			mode: plan.welcome,
			persona: None,
			shown: false
		}
	)
	.await?;
	follow_queued(db, &choice, Some(ticket.id)).await?;
	let choice_id = choice.id;
	tickets::decide_choice(
		db,
		Release::new(context.cipher, context.settings),
		choice,
		outcome,
		Some(ticket.id),
		None
	)
	.await?;
	events::write(
		db,
		ticket.id,
		None,
		"status",
		json!({ "to": SupportTicketStatus::Open, "reason": "created", "source": SupportChannel::Discord, "choice_id": choice_id }),
	)
	.await?;
	let moved = tickets::released_messages(db, choice_id).await?;
	let ticket = assign::take_new(db, plan, ticket).await?;
	let (ticket, greeting) = if moved.len() == 1 {
		tickets::hold_if_greeting(
			db,
			context.cipher,
			context.agent,
			ticket,
			&first_content,
			attachments
		)
		.await?
	} else {
		(ticket, None)
	};
	if let (Some(user), Some(last)) = (context.user, moved.last()) {
		messages::mark_read(db, ticket.id, user.id, last.id).await?;
	}
	if taken.displaced.is_some() {
		discord::slot_switch(db, context.cipher, context.contact, &ticket).await?;
	}
	if discord::send_welcome(
		db,
		context.cipher,
		context.settings,
		plan.welcome,
		context.contact,
		&ticket,
		&welcome
	)
	.await?
	.is_some()
	{
		incidents::offer_banner(
			db,
			context.cipher,
			context.contact,
			&ticket,
			Some(&first_content)
		)
		.await?;
	}
	if greeting.is_some() {
		discord::line(
			db,
			context.cipher,
			context.contact,
			&ticket,
			copy::GREETING_ONLY,
			json!([])
		)
		.await?;
	}
	let mut rows = vec![welcome];
	rows.extend(moved);
	rows.extend(greeting);
	Ok(Decided::Opened(Box::new(Opened {
		ticket,
		rows,
		displaced: taken.displaced
	})))
}

async fn follow_queued(
	db: &impl ConnectionTrait,
	choice: &support_dm_choices::Model,
	result_ticket_id: Option<Uuid>
) -> Result<(), DbErr> {
	let update = SupportQueuedMessages::update_many()
		.filter(support_queued_messages::Column::ContactId.eq(choice.contact_id))
		.filter(support_queued_messages::Column::TicketId.eq(choice.ticket_id))
		.filter(support_queued_messages::Column::Channel.eq(SupportChannel::Discord))
		.filter(support_queued_messages::Column::DiscordSlot.eq(choice.slot))
		.filter(support_queued_messages::Column::DeletedAt.is_null());
	match result_ticket_id {
		Some(ticket_id) => update.col_expr(
			support_queued_messages::Column::TicketId,
			Expr::value(ticket_id)
		),
		None => update.col_expr(
			support_queued_messages::Column::DeletedAt,
			Expr::value(Utc::now().fixed_offset())
		)
	}
	.exec(db)
	.await?;
	Ok(())
}

pub(super) async fn settle(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	mut orphans: Vec<Uuid>
) -> SupportResult<Settled> {
	let mut settled = Settled::default();
	while let Some(id) = orphans.pop() {
		let Some(choice) = SupportDmChoices::find_by_id(id)
			.filter(support_dm_choices::Column::Outcome.is_null())
			.one(db)
			.await?
		else {
			continue;
		};
		if choice.contact_id != context.contact.id {
			continue;
		}
		match decide_as_new(
			db,
			context,
			choice,
			SupportChoiceOutcome::ClosedNew,
			&mut orphans
		)
		.await?
		{
			Decided::Opened(opened) => {
				if let Some(displaced) = &opened.displaced {
					settled.closed.push(displaced.clone());
				}
				settled.opened.push(*opened);
			}
			Decided::Refused(refused) => settled.dropped_keys.extend(refused.dropped_keys)
		}
	}
	Ok(settled)
}

pub(super) enum Press {
	Same {
		ticket: Box<support_tickets::Model>,
		rows: Vec<support_messages::Model>,
		reply: String
	},
	New(Decided),
	Answer(String)
}

pub(super) async fn press(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	choice_id: Uuid,
	discord_user_id: &str,
	same: bool,
	orphans: &mut Vec<Uuid>
) -> SupportResult<Press> {
	let choice = SupportDmChoices::find_by_id(choice_id).one(db).await?;
	let Some(choice) = choice.filter(|choice| {
		choice.contact_id == context.contact.id
			&& context.contact.discord_user_id.as_deref() == Some(discord_user_id)
	}) else {
		return Ok(Press::Answer(copy::OLDER_BUTTON.to_owned()));
	};
	if let Some(outcome) = choice.outcome {
		return Ok(Press::Answer(
			decided_answer(db, context, &choice, outcome).await?
		));
	}
	if !same {
		return Ok(Press::New(
			decide_as_new(db, context, choice, SupportChoiceOutcome::New, orphans)
				.await?
		));
	}
	let Some(ticket) = tickets::by_id(db, choice.ticket_id).await? else {
		return Ok(Press::Answer(copy::OLDER_BUTTON.to_owned()));
	};
	let choice_id = choice.id;
	tickets::decide_choice(
		db,
		Release::new(context.cipher, context.settings),
		choice,
		SupportChoiceOutcome::Same,
		Some(ticket.id),
		None
	)
	.await?;
	let reopened = tickets::reopen(
		db,
		ticket,
		context.user.map(|user| user.id),
		"same_problem",
		None
	)
	.await?;
	let ticket = start_gathering(db, context, reopened.ticket).await?;
	let mut rows = tickets::released_messages(db, choice_id).await?;
	rows.push(
		messages::system_line(db, context.cipher, ticket.id, copy::YOU_REOPENED).await?
	);
	if let (Some(user), Some(last)) = (
		context.user,
		rows.iter().rev().find(|row| row.author_user_id.is_some())
	) {
		messages::mark_read(db, ticket.id, user.id, last.id).await?;
	}
	let owner = match (ticket.assignee_id, ticket.assignment) {
		(Some(assignee), Some(_)) => User::find_by_id(assignee).one(db).await?,
		_ => None
	};
	let reply = match owner {
		Some(owner) => copy::same_problem_owner(
			ticket.number,
			&owner
				.username
				.unwrap_or_else(|| copy::POLYFROST_TEAM.to_owned())
		),
		None => copy::reopened(ticket.number)
	};
	Ok(Press::Same {
		ticket: Box::new(ticket),
		rows,
		reply
	})
}

async fn start_gathering(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	let now = Utc::now().fixed_offset();
	let person_owned = ticket.assignee_id.is_some()
		&& matches!(
			ticket.assignment,
			Some(SupportAssignment::Claimed | SupportAssignment::Assigned)
		);
	let mode = context
		.agent
		.effective_mode(ticket.category.as_deref(), &ticket.project_ids);
	if !person_owned
		|| ticket.info_gathering_since.is_some()
		|| mode != AgentMode::Send
		|| guardrails::human_only_category(ticket.category.as_deref(), context.agent)
		|| context
			.contact
			.agent_cutoff_until
			.is_some_and(|until| until > now)
		|| pacing::step() >= 3
		|| pacing::exhausted()
	{
		return Ok(ticket);
	}
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.info_gathering_since = Set(Some(now));
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket.id,
		None,
		GATHERING_EVENT,
		json!({ "action": "started", "reason": "same_problem" })
	)
	.await?;
	Ok(ticket)
}

async fn decided_answer(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	choice: &support_dm_choices::Model,
	outcome: SupportChoiceOutcome
) -> SupportResult<String> {
	if choice.result_ticket_id.is_none()
		&& let Some(code) = choice.refusal.as_deref()
		&& let Some(refusal) = limits::replay(
			db,
			context.settings,
			context.contact,
			context.user,
			code,
			choice
				.decided_at
				.map_or_else(Utc::now, |at| at.with_timezone(&Utc))
		)
		.await?
	{
		return Ok(match (&refusal, outcome) {
			(Refusal::OpenTickets(_), SupportChoiceOutcome::ClosedNew) =>
				refusal.game_text(context.settings),
			_ => refusal.discord_text(context.settings)
		});
	}
	let number = match choice.result_ticket_id {
		Some(id) => tickets::by_id(db, id).await?.map(|ticket| ticket.number),
		None => None
	};
	Ok(match outcome {
		SupportChoiceOutcome::Same | SupportChoiceOutcome::New =>
			copy::ALREADY_PICKED.to_owned(),
		SupportChoiceOutcome::ReopenedElsewhere =>
			copy::already_reopened(number.unwrap_or_default()),
		SupportChoiceOutcome::TimeoutNew | SupportChoiceOutcome::ClosedNew => match number
		{
			Some(number) => copy::already_new_ticket(number),
			None => {
				let refusal = limits::check_new_ticket(
					db,
					context.settings,
					context.contact,
					context.user,
					NewTicketCheck {
						follow_up: true,
						open_cap: true,
						alt: context.alt
					}
				)
				.await?;
				match refusal {
					Some(refusal) => refusal.discord_text(context.settings),
					None => copy::ALREADY_PICKED.to_owned()
				}
			}
		}
	})
}

pub(super) async fn expired(
	db: &impl ConnectionTrait,
	timeout_secs: u64
) -> Result<Vec<support_dm_choices::Model>, DbErr> {
	let before = Utc::now() - TimeDelta::seconds(timeout_secs as i64);
	SupportDmChoices::find()
		.filter(support_dm_choices::Column::Outcome.is_null())
		.filter(support_dm_choices::Column::CreatedAt.lt(before.fixed_offset()))
		.order_by_asc(support_dm_choices::Column::CreatedAt)
		.all(db)
		.await
}

fn unused_panel(contact_id: Uuid, slot: i16) -> Condition {
	Condition::all()
		.add(support_dm_choices::Column::ContactId.eq(contact_id))
		.add(support_dm_choices::Column::Slot.eq(slot))
		.add(support_dm_choices::Column::Source.eq(SupportChoiceSource::Panel))
		.add(support_dm_choices::Column::ResultTicketId.is_null())
		.add(support_dm_choices::Column::Refusal.is_null())
}

pub(super) async fn live_panel(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	slot: i16,
	ticket_id: Uuid
) -> Result<Option<support_dm_choices::Model>, DbErr> {
	let since = Utc::now() - TimeDelta::hours(PANEL_WINDOW_HOURS);
	SupportDmChoices::find()
		.filter(unused_panel(contact_id, slot))
		.filter(support_dm_choices::Column::TicketId.eq(ticket_id))
		.filter(support_dm_choices::Column::DecidedAt.gt(since.fixed_offset()))
		.one(db)
		.await
}

pub(super) async fn write_panel(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	slot: i16,
	ticket_id: Uuid
) -> Result<(), DbErr> {
	let now = Utc::now().fixed_offset();
	match SupportDmChoices::find()
		.filter(unused_panel(contact_id, slot))
		.one(db)
		.await?
	{
		Some(row) => {
			let mut active: support_dm_choices::ActiveModel = row.into();
			active.ticket_id = Set(ticket_id);
			active.decided_at = Set(Some(now));
			active.update(db).await?;
		}
		None => {
			SupportDmChoices::insert(support_dm_choices::ActiveModel {
				id: Set(Uuid::now_v7()),
				ticket_id: Set(ticket_id),
				contact_id: Set(contact_id),
				slot: Set(slot),
				created_at: Set(now),
				outcome: Set(Some(SupportChoiceOutcome::New)),
				decided_at: Set(Some(now)),
				source: Set(SupportChoiceSource::Panel),
				..Default::default()
			})
			.exec_without_returning(db)
			.await?;
		}
	}
	Ok(())
}

pub(super) async fn drop_panel(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	slot: i16
) -> Result<(), DbErr> {
	SupportDmChoices::delete_many()
		.filter(unused_panel(contact_id, slot))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn refuse_panel(
	db: &impl ConnectionTrait,
	panel: support_dm_choices::Model,
	code: &str
) -> Result<(), DbErr> {
	let mut active: support_dm_choices::ActiveModel = panel.into();
	active.refusal = Set(Some(code.to_owned()));
	active.update(db).await?;
	Ok(())
}

pub(super) async fn hold_for_panel(
	db: &impl ConnectionTrait,
	context: &Context<'_>,
	panel: &support_dm_choices::Model,
	message: ContactMessage<'_>
) -> Result<support_messages::Model, DbErr> {
	messages::insert(db, context.cipher, NewMessage {
		ticket_id: panel.ticket_id,
		author_kind: Some(SupportAuthorKind::Contact),
		author_user_id: message.author_user_id,
		channel: Some(message.channel),
		content: message.content,
		discord_message_id: message.discord_message_id.clone(),
		discord_slot: message.discord_slot,
		awaiting_choice: true,
		choice_id: Some(panel.id),
		..Default::default()
	})
	.await
}

pub(super) async fn set_prompt(
	db: &impl ConnectionTrait,
	choice_id: Uuid,
	discord_message_id: &str
) -> Result<(), DbErr> {
	if let Some(choice) = SupportDmChoices::find_by_id(choice_id).one(db).await? {
		let mut active: support_dm_choices::ActiveModel = choice.into();
		active.prompt_discord_message_id = Set(Some(discord_message_id.to_owned()));
		active.update(db).await?;
	}
	Ok(())
}
