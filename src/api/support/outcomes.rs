use std::{
	collections::{HashMap, HashSet},
	time::Duration
};

use aide::{
	axum::{ApiRouter, routing::put_with},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportChannel,
		SupportChoiceOutcome,
		SupportTestBuildOutcome,
		SupportTicketStatus
	},
	support_contacts,
	support_events,
	support_messages,
	support_test_build_asks,
	support_test_build_installs,
	support_test_build_outcomes,
	support_test_builds,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	TransactionTrait,
	sea_query::{Expr, OnConflict}
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		settings::Settings,
		support::{
			SupportError,
			SupportPacketTestBuild,
			SupportResult,
			bridge::BotReply,
			cards::{self, Card},
			contacts,
			copy,
			deliveries::{self, SECONDARY, SUCCESS},
			discord::{self, Say},
			events,
			intake::{self, ContactMessage, Context, Landing},
			messages,
			player::{
				self,
				SupportPlayer,
				announce_landed,
				announce_messages,
				announce_ticket
			},
			push::{Audience, PushKind},
			releases,
			rules,
			snooze,
			staff::{access::owner_of, views::user_names},
			test_builds::{self, EVENT},
			tickets::{self, Release}
		}
	},
	utils::encryption::MessageCipher
};

const BUTTON_PREFIX: &str = "tbo";
const WAKE_REASON: &str = "test_build_outcome";
pub(super) const ASK_AFTER: TimeDelta = TimeDelta::hours(24);
const ASK_EVERY: Duration = Duration::from_secs(5 * 60);
const ASK_BATCH: u64 = 100;
const QUESTION: &str = "Did the test build fix it?";
const FIXED: &str = "Fixed";
const STILL_BROKEN: &str = "Still broken";
const NEW_PROBLEM: &str = "New problem";
const YOU_SAID_FIXED: &str = "You said the test build fixed it";
const YOU_SAID_STILL_BROKEN: &str = "You said the test build is still broken";
const YOU_SAID_NEW_PROBLEM: &str = "You said the test build caused a new problem";
const WHAT_HAPPENED: &str = "What happened?";
const WHAT_IS_NEW: &str = "What's the new problem?";
const OLDER_BUTTON: &str = "That button is from an older ticket.";
const ALREADY_RELEASED: &str = "The fix for this test build is already out.";
const FIX_OUT: &str = "The fix is out now, so this question is closed.";
const PICKED: &str = "\u{2705}";
const BAD_BUILD: &str = "This test build has a problem, so there's nothing to answer.";

const OUTCOMES: [SupportTestBuildOutcome; 3] = [
	SupportTestBuildOutcome::Fixed,
	SupportTestBuildOutcome::StillBroken,
	SupportTestBuildOutcome::NewProblem
];

fn code(outcome: SupportTestBuildOutcome) -> &'static str {
	match outcome {
		SupportTestBuildOutcome::Fixed => "fixed",
		SupportTestBuildOutcome::StillBroken => "still_broken",
		SupportTestBuildOutcome::NewProblem => "new_problem"
	}
}

fn label(outcome: SupportTestBuildOutcome) -> &'static str {
	match outcome {
		SupportTestBuildOutcome::Fixed => FIXED,
		SupportTestBuildOutcome::StillBroken => STILL_BROKEN,
		SupportTestBuildOutcome::NewProblem => NEW_PROBLEM
	}
}

fn reopens(outcome: SupportTestBuildOutcome) -> bool {
	outcome != SupportTestBuildOutcome::Fixed
}

fn line_text(
	player: &str,
	build_label: &str,
	outcome: SupportTestBuildOutcome
) -> String {
	format!(
		"{player} says the test build {build_label}: {}",
		label(outcome).to_lowercase()
	)
}

fn own_line_text(outcome: SupportTestBuildOutcome) -> &'static str {
	match outcome {
		SupportTestBuildOutcome::Fixed => YOU_SAID_FIXED,
		SupportTestBuildOutcome::StillBroken => YOU_SAID_STILL_BROKEN,
		SupportTestBuildOutcome::NewProblem => YOU_SAID_NEW_PROBLEM
	}
}

pub(super) async fn own_lines(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<HashMap<i64, &'static str>, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(EVENT))
		.filter(Expr::cust("support_events.data->>'action' = 'outcome'"))
		.filter(Expr::cust("support_events.data->>'message_id' IS NOT NULL"))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|event| {
			let message_id = event.data.get("message_id")?.as_i64()?;
			let outcome = from_value(event.data.get("outcome")?.clone()).ok()?;
			Some((message_id, own_line_text(outcome)))
		})
		.collect())
}

fn thanks(uploader: &str, outcome: SupportTestBuildOutcome) -> String {
	let thanks = format!("Thanks. We told {uploader}.");
	match outcome {
		SupportTestBuildOutcome::Fixed => thanks,
		SupportTestBuildOutcome::StillBroken => format!("{thanks}\n{WHAT_HAPPENED}"),
		SupportTestBuildOutcome::NewProblem => format!("{thanks}\n{WHAT_IS_NEW}")
	}
}

fn file_stem(file_name: &str) -> &str {
	match file_name.rsplit_once('.') {
		Some((stem, _)) if !stem.is_empty() => stem,
		_ => file_name
	}
}

fn question(build: &support_test_builds::Model, uploader: &str) -> String {
	format!(
		"{QUESTION}\n-# {}, sent by {uploader}",
		file_stem(&build.file_name)
	)
}

async fn uploader_name(
	db: &impl ConnectionTrait,
	build: &support_test_builds::Model
) -> Result<String, DbErr> {
	Ok(match build.uploaded_by {
		Some(id) => user_names(db, [id]).await?.remove(&id),
		None => None
	}
	.unwrap_or_else(|| copy::TEST_BUILD_TEAM.to_owned()))
}

pub(super) fn button_id(build_id: Uuid, outcome: SupportTestBuildOutcome) -> String {
	format!("{BUTTON_PREFIX}:{}:{}", build_id.simple(), code(outcome))
}

pub(super) fn parse_button(
	kind: &str,
	first: &str,
	rest: Option<&str>
) -> Option<(Uuid, SupportTestBuildOutcome)> {
	if kind != BUTTON_PREFIX {
		return None;
	}
	let outcome = OUTCOMES
		.into_iter()
		.find(|outcome| Some(code(*outcome)) == rest)?;
	Some((Uuid::parse_str(first).ok()?, outcome))
}

fn components(build_id: Uuid, picked: Option<SupportTestBuildOutcome>) -> Value {
	deliveries::rows(
		OUTCOMES
			.into_iter()
			.map(|outcome| {
				let id = button_id(build_id, outcome);
				if picked == Some(outcome) {
					let mut button = deliveries::button(SUCCESS, label(outcome), &id);
					button["emoji"] = json!({ "name": PICKED });
					button
				} else {
					deliveries::button(SECONDARY, label(outcome), &id)
				}
			})
			.collect()
	)
}

pub(super) async fn record_download(
	db: &impl ConnectionTrait,
	build_id: Uuid
) -> Result<(), DbErr> {
	SupportTestBuildAsks::insert(support_test_build_asks::ActiveModel {
		test_build_id: Set(build_id),
		first_downloaded_at: Set(Utc::now().fixed_offset()),
		asked_at: Set(None)
	})
	.on_conflict(
		OnConflict::column(support_test_build_asks::Column::TestBuildId)
			.do_nothing()
			.to_owned()
	)
	.do_nothing()
	.exec(db)
	.await?;
	Ok(())
}

pub(super) async fn of_builds(
	db: &impl ConnectionTrait,
	build_ids: &[Uuid]
) -> Result<HashMap<Uuid, SupportTestBuildOutcome>, DbErr> {
	if build_ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(SupportTestBuildOutcomes::find()
		.filter(
			support_test_build_outcomes::Column::TestBuildId.is_in(build_ids.to_vec())
		)
		.order_by_asc(support_test_build_outcomes::Column::UpdatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.test_build_id, row.outcome))
		.collect())
}

pub(super) async fn rows_of(
	db: &impl ConnectionTrait,
	build_ids: &[Uuid]
) -> Result<Vec<support_test_build_outcomes::Model>, DbErr> {
	if build_ids.is_empty() {
		return Ok(Vec::new());
	}
	SupportTestBuildOutcomes::find()
		.filter(
			support_test_build_outcomes::Column::TestBuildId.is_in(build_ids.to_vec())
		)
		.order_by_desc(support_test_build_outcomes::Column::UpdatedAt)
		.all(db)
		.await
}

pub(super) async fn asks_of(
	db: &impl ConnectionTrait,
	build_ids: &[Uuid]
) -> Result<HashMap<Uuid, support_test_build_asks::Model>, DbErr> {
	if build_ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(SupportTestBuildAsks::find()
		.filter(support_test_build_asks::Column::TestBuildId.is_in(build_ids.to_vec()))
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.test_build_id, row))
		.collect())
}

pub(super) async fn move_contact(
	db: &impl ConnectionTrait,
	from: Uuid,
	to: Uuid
) -> Result<(), DbErr> {
	SupportTestBuildOutcomes::delete_many()
		.filter(support_test_build_outcomes::Column::ContactId.eq(from))
		.filter(
			support_test_build_outcomes::Column::TestBuildId.in_subquery(
				SupportTestBuildOutcomes::find()
					.select_only()
					.column(support_test_build_outcomes::Column::TestBuildId)
					.filter(support_test_build_outcomes::Column::ContactId.eq(to))
					.into_query()
			)
		)
		.exec(db)
		.await?;
	SupportTestBuildOutcomes::update_many()
		.col_expr(support_test_build_outcomes::Column::ContactId, Expr::value(to))
		.filter(support_test_build_outcomes::Column::ContactId.eq(from))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn move_tickets(
	db: &impl ConnectionTrait,
	ticket_ids: &[Uuid],
	to: Uuid
) -> Result<(), DbErr> {
	if ticket_ids.is_empty() {
		return Ok(());
	}
	SupportTestBuildOutcomes::delete_many()
		.filter(support_test_build_outcomes::Column::TicketId.is_in(ticket_ids.to_vec()))
		.filter(support_test_build_outcomes::Column::ContactId.ne(to))
		.filter(
			support_test_build_outcomes::Column::TestBuildId.in_subquery(
				SupportTestBuildOutcomes::find()
					.select_only()
					.column(support_test_build_outcomes::Column::TestBuildId)
					.filter(support_test_build_outcomes::Column::ContactId.eq(to))
					.into_query()
			)
		)
		.exec(db)
		.await?;
	SupportTestBuildOutcomes::update_many()
		.col_expr(support_test_build_outcomes::Column::ContactId, Expr::value(to))
		.filter(support_test_build_outcomes::Column::TicketId.is_in(ticket_ids.to_vec()))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn reached(
	db: &impl ConnectionTrait,
	build_ids: &[Uuid]
) -> Result<HashSet<Uuid>, DbErr> {
	if build_ids.is_empty() {
		return Ok(HashSet::new());
	}
	Ok(SupportTestBuildInstalls::find()
		.select_only()
		.column(support_test_build_installs::Column::TestBuildId)
		.distinct()
		.filter(
			support_test_build_installs::Column::TestBuildId.is_in(build_ids.to_vec())
		)
		.into_tuple::<Uuid>()
		.all(db)
		.await?
		.into_iter()
		.collect())
}

pub(super) struct Answered {
	ticket: support_tickets::Model,
	build: support_test_builds::Model,
	line: Option<support_messages::Model>,
	text: String,
	user: Option<user::Model>,
	uploader: String,
	outcome: SupportTestBuildOutcome,
	released: Vec<support_messages::Model>,
	follow_up: Option<FollowedUp>,
	answered_follow_up: Option<Uuid>
}

struct FollowedUp {
	landing: Landing
}

impl Answered {
	fn follow_up_ticket_id(&self) -> Option<Uuid> {
		match self.follow_up.as_ref().map(|follow_up| &follow_up.landing) {
			Some(Landing::FollowUp(follow_up)) => Some(follow_up.opening.ticket.id),
			Some(Landing::Added(added)) if added.ticket.id != self.ticket.id =>
				Some(added.ticket.id),
			Some(_) => None,
			None => self.answered_follow_up
		}
	}

	fn landed(&self) -> &support_tickets::Model {
		match self.follow_up.as_ref().map(|follow_up| &follow_up.landing) {
			Some(Landing::Added(added)) => &added.ticket,
			Some(Landing::FollowUp(follow_up)) => &follow_up.opening.ticket,
			_ => &self.ticket
		}
	}
}

async fn follow_up(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	contact: &support_contacts::Model,
	user: Option<&user::Model>,
	ticket: support_tickets::Model,
	text: &str,
	channel: SupportChannel
) -> SupportResult<FollowedUp> {
	if let Some(user) = user {
		player::refuse_blocked(contact, user, &settings.support)?;
	}
	let context = Context {
		cipher,
		settings: &settings.support,
		agent: &settings.support_agent,
		contact,
		user,
		alt: None
	};
	let landing = intake::land(db, &context, ticket, ContactMessage {
		content: text,
		attachments: 0,
		author_user_id: contact.user_id,
		channel,
		discord_message_id: None,
		idempotency_key: None,
		queued_at: None,
		created_at: None
	})
	.await?;
	let landing = match landing {
		Landing::Refused(refusal) if channel == SupportChannel::Discord =>
			return Err(SupportError::refused(
				refusal.code(),
				refusal.press_text(&settings.support),
				refusal.retry_after()
			)),
		Landing::Refused(refusal) =>
			return Err(refusal.into_game_error(&settings.support)),
		landing => landing
	};
	Ok(FollowedUp { landing })
}

pub(super) async fn answer(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	contact: &support_contacts::Model,
	build_id: Uuid,
	outcome: SupportTestBuildOutcome,
	channel: SupportChannel
) -> SupportResult<Answered> {
	let peek = SupportTestBuilds::find_by_id(build_id)
		.filter(support_test_builds::Column::SentAt.is_not_null())
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = releases::lock_ticket(db, peek.ticket_id)
		.await?
		.filter(|ticket| ticket.contact_id == contact.id)
		.ok_or(SupportError::NotFound)?;
	let build = SupportTestBuilds::find_by_id(build_id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if build.released_at.is_some() {
		return Err(SupportError::conflict("released", ALREADY_RELEASED));
	}
	if build.bad {
		return Err(SupportError::conflict("bad", BAD_BUILD));
	}
	let uploader = uploader_name(db, &build).await?;
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	let text = line_text(&contact.display_name, &build.label, outcome);
	let previous = SupportTestBuildOutcomes::find_by_id((build.id, contact.id))
		.one(db)
		.await?;
	if let Some(row) = previous.as_ref().filter(|row| row.outcome == outcome) {
		let answered_follow_up = row.follow_up_ticket_id.filter(|_| reopens(outcome));
		return Ok(Answered {
			ticket,
			build,
			line: None,
			text,
			user,
			uploader,
			outcome,
			released: Vec::new(),
			follow_up: None,
			answered_follow_up
		});
	}
	let now = Utc::now().fixed_offset();
	let previous_outcome = previous.as_ref().map(|row| row.outcome);
	let earlier_follow_up = previous.as_ref().and_then(|row| row.follow_up_ticket_id);
	match previous {
		Some(row) => {
			let mut active: support_test_build_outcomes::ActiveModel = row.into();
			active.previous_outcome = Set(previous_outcome);
			active.outcome = Set(outcome);
			active.channel = Set(channel);
			active.ticket_id = Set(ticket.id);
			active.updated_at = Set(now);
			active.update(db).await?;
		}
		None => {
			SupportTestBuildOutcomes::insert(support_test_build_outcomes::ActiveModel {
				test_build_id: Set(build.id),
				contact_id: Set(contact.id),
				ticket_id: Set(ticket.id),
				outcome: Set(outcome),
				channel: Set(channel),
				created_at: Set(now),
				updated_at: Set(now),
				previous_outcome: Set(None),
				follow_up_ticket_id: Set(None)
			})
			.exec_without_returning(db)
			.await?;
		}
	}
	SupportTestBuildAsks::update_many()
		.col_expr(support_test_build_asks::Column::AskedAt, Expr::value(now))
		.filter(support_test_build_asks::Column::TestBuildId.eq(build.id))
		.filter(support_test_build_asks::Column::AskedAt.is_null())
		.exec(db)
		.await?;
	let followed_up = if reopens(outcome) && ticket.status == SupportTicketStatus::Closed
	{
		let target = match earlier_follow_up {
			Some(id) => tickets::by_id(db, id)
				.await?
				.filter(|found| found.contact_id == contact.id),
			None => None
		};
		Some(
			follow_up(
				db,
				cipher,
				settings,
				contact,
				user.as_ref(),
				target.unwrap_or_else(|| ticket.clone()),
				&text,
				channel
			)
			.await?
		)
	} else {
		None
	};
	if let Some(Landing::FollowUp(created)) =
		followed_up.as_ref().map(|done| &done.landing)
	{
		SupportTestBuildOutcomes::update_many()
			.col_expr(
				support_test_build_outcomes::Column::FollowUpTicketId,
				Expr::value(created.opening.ticket.id)
			)
			.filter(support_test_build_outcomes::Column::TestBuildId.eq(build.id))
			.filter(support_test_build_outcomes::Column::ContactId.eq(contact.id))
			.exec(db)
			.await?;
	}
	let (line, line_ticket) = match followed_up.as_ref().map(|done| &done.landing) {
		Some(Landing::Added(added)) => (added.message.clone(), added.ticket.id),
		Some(Landing::FollowUp(follow_up)) =>
			(follow_up.opening.first.clone(), follow_up.opening.ticket.id),
		_ => (
			messages::system_line(db, cipher, ticket.id, &text).await?,
			ticket.id
		)
	};
	let mut data = json!({
		"action": "outcome",
		"message_id": line.id,
		"test_build_id": build.id,
		"label": build.label,
		"outcome": outcome,
		"previous": previous_outcome,
		"channel": channel,
	});
	if reopens(outcome) && followed_up.is_none() {
		data["wake"] = json!(WAKE_REASON);
	}
	events::write(db, line_ticket, contact.user_id, EVENT, data).await?;
	let mut released = Vec::new();
	let ticket = if reopens(outcome) {
		match ticket.status {
			SupportTicketStatus::Resolved => {
				let reopened = tickets::reopen(
					db,
					ticket,
					contact.user_id,
					"contact_reply",
					Some((
						SupportChoiceOutcome::ReopenedElsewhere,
						Release::new(cipher, &settings.support)
					))
				)
				.await?;
				for choice in &reopened.released_choices {
					released.extend(tickets::released_messages(db, choice.id).await?);
				}
				reopened.ticket
			}
			SupportTicketStatus::Closed => ticket,
			status => {
				let next = match status {
					SupportTicketStatus::OnHold if ticket.incident_id.is_some() => None,
					_ => Some(SupportTicketStatus::Open)
				};
				let ticket = snooze::end_on_reply(db, ticket).await?;
				tickets::touch(db, ticket, next).await?
			}
		}
	} else {
		ticket
	};
	Ok(Answered {
		ticket,
		build,
		line: Some(line),
		text,
		user,
		uploader,
		outcome,
		released,
		follow_up: followed_up,
		answered_follow_up: None
	})
}

pub(super) async fn after(state: &ApiState, answered: &Answered) {
	let Some(line) = &answered.line else {
		return;
	};
	let runtime = &state.support_runtime;
	let ticket = answered.landed();
	match &answered.follow_up {
		Some(follow_up) => {
			runtime.stream().wake();
			runtime.staff_events().landing(&follow_up.landing);
			if let Some(user) = &answered.user {
				announce_landed(state, user, &follow_up.landing).await;
			}
			rules::spawn_for_landing(state, &follow_up.landing);
		}
		None => {
			runtime.staff_events().ticket_updated(ticket);
			runtime.staff_events().message(ticket, line);
			runtime.staff_events().messages(ticket, &answered.released);
			if let Some(user) = &answered.user {
				let mut rows = answered.released.clone();
				rows.push(line.clone());
				announce_messages(state, user, ticket, rows).await;
				announce_ticket(state, user, ticket).await;
			}
			rules::spawn_for_rows(state, ticket.id, &answered.released);
			if reopens(answered.outcome) {
				runtime.stream().wake();
				runtime.agent_events().wake(ticket, WAKE_REASON);
			}
		}
	}
	runtime
		.staff_events()
		.test_build_updated(&answered.ticket, &answered.build);
	test_builds::announce_updated(state, answered.build.id).await;
	let uploader = answered.build.uploaded_by;
	if let Some(uploader) = uploader {
		runtime.push().ticket(
			Audience::User(uploader),
			PushKind::TestBuildResult,
			ticket,
			Some(answered.text.clone())
		);
	}
	if reopens(answered.outcome)
		&& let Some(owner) = owner_of(ticket).filter(|owner| Some(*owner) != uploader)
	{
		runtime.push().ticket(
			Audience::User(owner),
			PushKind::OwnerReply,
			ticket,
			Some(answered.text.clone())
		);
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BuildPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OutcomeBody {
	outcome: SupportTestBuildOutcome
}

#[derive(Debug, Serialize, JsonSchema)]
struct OutcomeAnswer {
	#[serde(flatten)]
	build: SupportPacketTestBuild,
	follow_up_ticket_id: Option<Uuid>
}

fn outcome_doc(op: TransformOperation) -> TransformOperation {
	op.id("putSupportTestBuildOutcome")
		.summary("Answer \"Did the test build fix it?\"")
		.description(
			"`outcome` is `fixed`, `still_broken` or `new_problem`. Stored per player \
			 and build; sending another answer changes it. A new answer adds a system \
			 line and a `test_build` event to the ticket and tells the uploader. \
			 `still_broken` and `new_problem` count as a reply: the ticket goes back to \
			 `open`, except an `on_hold` ticket in an incident. On a closed ticket they \
			 start a follow-up ticket, like any reply after `closed`, with the same \
			 limits. Sending the same answer again changes nothing. Answers the build \
			 in the test-builds shape, with `outcome` set, plus `follow_up_ticket_id`: \
			 the follow-up ticket this answer started or went into, else `null`. Sending \
			 the same answer again returns the same follow-up. Only for builds on \
			 the player's own tickets. `409 released` once the build's fix has shipped, \
			 `409 bad` once it's marked bad."
		)
		.tag("support")
}

async fn put_outcome(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<BuildPath>,
	Json(body): Json<OutcomeBody>
) -> SupportResult<Json<OutcomeAnswer>> {
	let ready = player::ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let answered = answer(
		&txn,
		cipher,
		&ready.settings,
		&ready.contact,
		path.id,
		body.outcome,
		player.client.channel()
	)
	.await?;
	txn.commit().await?;
	after(&state, &answered).await;
	let build = test_builds::view(&state, answered.build.clone())
		.await?
		.ok_or(SupportError::NotFound)?;
	Ok(Json(OutcomeAnswer {
		build,
		follow_up_ticket_id: answered.follow_up_ticket_id()
	}))
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/support/test-builds/{id}/outcome",
		put_with(put_outcome, outcome_doc)
	)
}

pub(super) async fn press(
	state: &ApiState,
	contact: &support_contacts::Model,
	build_id: Uuid,
	outcome: SupportTestBuildOutcome
) -> SupportResult<BotReply> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let Some(build) = SupportTestBuilds::find_by_id(build_id).one(db).await? else {
		return Ok(BotReply::text(OLDER_BUTTON));
	};
	let Some(ticket) = tickets::by_id(db, build.ticket_id)
		.await?
		.filter(|ticket| ticket.contact_id == contact.id)
	else {
		return Ok(BotReply::text(OLDER_BUTTON));
	};
	let card = Card::system().on_ticket(&ticket);
	let txn = db.begin().await?;
	let answered = match answer(
		&txn,
		cipher,
		&state.settings.get(),
		contact,
		build_id,
		outcome,
		SupportChannel::Discord
	)
	.await
	{
		Ok(answered) => answered,
		Err(SupportError::Conflict {
			code: "released", ..
		}) =>
			return Ok(BotReply {
				content: Some(FIX_OUT.to_owned()),
				ephemeral: true,
				..Default::default()
			}),
		Err(SupportError::Refused { message, .. }) =>
			return Ok(BotReply {
				content: Some(message),
				ephemeral: true,
				..Default::default()
			}),
		Err(SupportError::Conflict { message, .. }) =>
			return Ok(cards::replace(&card, &message, &json!([]))),
		Err(SupportError::NotFound) => return Ok(BotReply::text(OLDER_BUTTON)),
		Err(error) => return Err(error)
	};
	let thanked = answered
		.line
		.as_ref()
		.and(contact.discord_user_id.as_deref());
	if let Some(discord_user_id) = thanked {
		let text = thanks(&answered.uploader, outcome);
		let landed = answered.landed();
		discord::say(&txn, cipher, discord_user_id, Say::text(Some(landed.id), &text))
			.await?;
	}
	txn.commit().await?;
	if thanked.is_some() {
		state.support_runtime.stream().wake();
	}
	after(state, &answered).await;
	Ok(cards::replace(
		&card,
		&question(&answered.build, &answered.uploader),
		&components(build_id, Some(outcome))
	))
}

pub(in crate::api) fn spawn_outcome_asker(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(ASK_EVERY);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			if let Err(error) = ask_due(&state).await {
				tracing::warn!(%error, "couldn't ask about test builds");
			}
		}
	});
}

async fn ask_due(state: &ApiState) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let cutoff = (Utc::now() - ASK_AFTER).fixed_offset();
	let mut after: Option<(DateTime<FixedOffset>, Uuid)> = None;
	let mut sent = false;
	loop {
		let mut select = SupportTestBuildAsks::find()
			.select_only()
			.column(support_test_build_asks::Column::FirstDownloadedAt)
			.column(support_test_build_asks::Column::TestBuildId)
			.filter(support_test_build_asks::Column::AskedAt.is_null())
			.filter(support_test_build_asks::Column::FirstDownloadedAt.lte(cutoff));
		if let Some((at, id)) = after {
			select = select.filter(
				Condition::any()
					.add(support_test_build_asks::Column::FirstDownloadedAt.gt(at))
					.add(
						Condition::all()
							.add(support_test_build_asks::Column::FirstDownloadedAt.eq(at))
							.add(support_test_build_asks::Column::TestBuildId.gt(id))
					)
			);
		}
		let due: Vec<(DateTime<FixedOffset>, Uuid)> = select
			.order_by_asc(support_test_build_asks::Column::FirstDownloadedAt)
			.order_by_asc(support_test_build_asks::Column::TestBuildId)
			.limit(ASK_BATCH)
			.into_tuple()
			.all(&state.database)
			.await?;
		for &(_, build_id) in &due {
			match ask(state, cipher, build_id).await {
				Ok(asked) => sent |= asked,
				Err(error) => {
					tracing::warn!(%error, %build_id, "couldn't ask about a test build");
				}
			}
		}
		if due.len() < ASK_BATCH as usize {
			break;
		}
		after = due.last().copied();
	}
	if sent {
		state.support_runtime.stream().wake();
	}
	Ok(())
}

async fn ask_route(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model
) -> Result<Option<discord::Route>, DbErr> {
	if ticket.status != SupportTicketStatus::Closed {
		return discord::route(db, ticket, contact).await;
	}
	let Some(discord_user_id) = contact.discord_user_id.clone() else {
		return Ok(None);
	};
	Ok(discord::routes_to_discord(db, ticket.id)
		.await?
		.then_some(discord::Route { discord_user_id }))
}

async fn ask(
	state: &ApiState,
	cipher: &MessageCipher,
	build_id: Uuid
) -> SupportResult<bool> {
	let db = &state.database;
	let Some(peek) = SupportTestBuilds::find_by_id(build_id).one(db).await? else {
		return Ok(false);
	};
	let txn = db.begin().await?;
	let ticket = releases::lock_ticket(&txn, peek.ticket_id).await?;
	let Some(row) = SupportTestBuildAsks::find_by_id(build_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.filter(|row| row.asked_at.is_none())
	else {
		return Ok(false);
	};
	let build = SupportTestBuilds::find_by_id(build_id).one(&txn).await?;
	let contact = match &ticket {
		Some(ticket) => contacts::by_id(&txn, ticket.contact_id).await?,
		None => None
	};
	let mut asked = false;
	if let (Some(build), Some(ticket), Some(contact)) = (build, ticket, contact) {
		let answered = SupportTestBuildOutcomes::find_by_id((build.id, contact.id))
			.one(&txn)
			.await?
			.is_some();
		let askable = !build.bad
			&& build.released_at.is_none()
			&& build.expires_at > Utc::now()
			&& !answered
			&& contact.discord_user_id.is_some();
		if askable {
			let Some(route) = ask_route(&txn, &ticket, &contact).await? else {
				return Ok(false);
			};
			let text = question(&build, &uploader_name(&txn, &build).await?);
			discord::say(&txn, cipher, &route.discord_user_id, Say {
				components: components(build.id, None),
				..Say::text(Some(ticket.id), &text)
			})
			.await?;
			asked = true;
		}
	}
	let mut active: support_test_build_asks::ActiveModel = row.into();
	active.asked_at = Set(Some(Utc::now().fixed_offset()));
	active.update(&txn).await?;
	txn.commit().await?;
	Ok(asked)
}
