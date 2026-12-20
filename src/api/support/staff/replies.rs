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
		SupportDeliveryKind,
		SupportDeliveryStatus,
		SupportTicketStatus
	},
	support_contacts,
	support_deliveries,
	support_messages,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		support::{
			SupportError,
			SupportResult,
			agent::tracked,
			cards::{CARD, Card},
			contacts,
			copy,
			deliveries,
			discord::{self, Say},
			encrypted::open_delivery_components,
			escalation,
			events,
			held,
			kb,
			localized,
			macros,
			messages::{self, NewMessage},
			ownership::{self, Owner},
			persona,
			player::{announce_messages, announce_ticket},
			push::{Audience, PushKind},
			realtime,
			requests,
			solve_check,
			staff::{
				MessagePath,
				TicketPath,
				access::{
					Need,
					NoteGate,
					Ownership,
					StaffGate,
					SupportStaff,
					TicketAccess,
					owner_of,
					ownership_of
				},
				images,
				public_name,
				views::{StaffAttachment, StaffMessage, staff_message}
			},
			tickets
		},
		v0::websocket::structs::ClientBoundPacket
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) const MESSAGE_DELETED: &str = "message_deleted";

pub(in crate::api) struct Reply<'a> {
	pub(in crate::api) author_kind: SupportAuthorKind,
	pub(in crate::api) author_user_id: Option<i32>,
	pub(in crate::api) card: Option<Card>,
	pub(in crate::api) content: &'a str,
	pub(in crate::api) macro_id: Option<Uuid>,
	pub(in crate::api) article_id: Option<Uuid>,
	pub(in crate::api) agent_run_id: Option<Uuid>,
	pub(in crate::api) keep_status: bool,
	pub(in crate::api) offers_fix: bool,
	/// How to send the files asked for with this reply, shown under it on
	/// Discord.
	pub(in crate::api) files_ask: Option<String>
}

pub(in crate::api) struct SentReply {
	pub(in crate::api) ticket: support_tickets::Model,
	pub(in crate::api) message: support_messages::Model,
	pub(in crate::api) user: Option<user::Model>,
	pub(in crate::api) discord_delivery: Option<Uuid>
}

pub(in crate::api) fn next_status(
	status: SupportTicketStatus,
	keep_status: bool
) -> SupportTicketStatus {
	match status {
		SupportTicketStatus::OnHold | SupportTicketStatus::Resolved => status,
		_ if keep_status => status,
		_ => SupportTicketStatus::Pending
	}
}

fn solved_buttons(ticket: &support_tickets::Model, message: &support_messages::Model) -> Value {
	let team = matches!(
		message.author_kind,
		SupportAuthorKind::Staff | SupportAuthorKind::Agent
	);
	if team && message.offers_fix && realtime::status_unsolved(ticket.status) {
		json!([discord::solved_row(ticket.id)])
	} else {
		json!([])
	}
}

async fn macro_article(
	db: &impl ConnectionTrait,
	macro_id: Uuid
) -> SupportResult<Option<Uuid>> {
	let Some(link) = SupportMacros::find_by_id(macro_id)
		.one(db)
		.await?
		.and_then(|found| found.kb_url)
	else {
		return Ok(None);
	};
	let articles = SupportKbArticles::find().all(db).await?;
	Ok(kb::article_for_link(&articles, &link).map(|article| article.id))
}

pub(in crate::api) async fn send_reply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	reply: Reply<'_>
) -> SupportResult<SentReply> {
	let message = insert_reply(db, cipher, &ticket, &reply).await?;
	deliver_held(db, cipher, ticket, message, reply).await
}

async fn insert_reply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	reply: &Reply<'_>
) -> SupportResult<support_messages::Model> {
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	let article_id = match (reply.article_id, reply.macro_id) {
		(Some(id), _) => Some(id),
		(None, Some(macro_id)) if reply.author_kind != SupportAuthorKind::Agent =>
			macro_article(db, macro_id).await?,
		(None, _) => None
	};
	Ok(messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(reply.author_kind),
		author_user_id: reply.author_user_id,
		channel: Some(SupportChannel::Panel),
		content: reply.content,
		macro_id: reply.macro_id,
		article_id,
		agent_run_id: reply.agent_run_id,
		offers_fix: reply.offers_fix,
		..Default::default()
	})
	.await?)
}

pub(in crate::api) async fn deliver_held(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	message: support_messages::Model,
	reply: Reply<'_>
) -> SupportResult<SentReply> {
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	deliver_reply(db, cipher, ticket, contact, message, reply).await
}

async fn deliver_reply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	contact: support_contacts::Model,
	message: support_messages::Model,
	reply: Reply<'_>
) -> SupportResult<SentReply> {
	let agent = reply.author_kind == SupportAuthorKind::Agent;
	let disclose = agent && !ticket.ai_disclosed && !message.internal;
	let (message, content) = if disclose {
		let content = format!(
			"{}\n\n{}",
			localized::answering(ticket.language.as_deref(), persona::name(&ticket)),
			reply.content
		);
		let mut active: support_messages::ActiveModel = message.into();
		active.content = Set(cipher.encrypt(&content));
		(active.update(db).await?, content)
	} else {
		(message, reply.content.to_owned())
	};
	let card = match reply.card.clone() {
		Some(card) => card,
		None if agent => Card::agent(
			persona::name(&ticket),
			disclose.then(|| {
				localized::answering(ticket.language.as_deref(), persona::name(&ticket))
			})
		),
		None => Card::system()
	};
	let discord_delivery = match discord::route(db, &ticket, &contact).await? {
		Some(route) => {
			let text = if disclose { reply.content } else { content.as_str() };
			let text = match &reply.files_ask {
				Some(ask) => format!("{}\n\n{ask}", text.trim_end()),
				None => text.to_owned()
			};
			let components = solved_buttons(&ticket, &message);
			let solved = components.as_array().is_some_and(|rows| !rows.is_empty());
			let mut extra = json!({});
			extra[discord::SOLVED_BUTTONS] = json!(solved);
			let delivery = discord::say(db, cipher, &route.discord_user_id, Say {
				message_id: Some(message.id),
				components,
				card,
				extra,
				..Say::text(Some(ticket.id), &text)
			})
			.await?;
			if solved {
				discord::drop_older_solved_buttons(db, ticket.id, delivery).await?;
			}
			Some(delivery)
		}
		None => None
	};

	let now = Utc::now().fixed_offset();
	let previous = ticket.status;
	let owner_replied = reply.author_kind == SupportAuthorKind::Staff
		&& reply.author_user_id.is_some()
		&& reply.author_user_id == owner_of(&ticket);
	let automatic = reply.author_kind == SupportAuthorKind::Auto;
	let gathering = reply.author_kind == SupportAuthorKind::Agent
		&& ticket.info_gathering_since.is_some();
	let owes_work = ticket.assignment == Some(SupportAssignment::Agent)
		&& tracked::unfinished(db, ticket.id).await?.owes_work();
	let status = next_status(
		previous,
		reply.keep_status || automatic || gathering || owes_work
	);
	let first_response = ticket.first_response_at.is_none() && !automatic;
	let asked = (reply.author_kind == SupportAuthorKind::Agent)
		.then(|| solve_check::mark_asked(&ticket, now))
		.flatten();
	let mut active: support_tickets::ActiveModel = ticket.into();
	if let Some(check) = asked {
		active.solve_check = Set(Some(check));
	}
	if disclose {
		active.ai_disclosed = Set(true);
	}
	active.status = Set(status);
	active.updated_at = Set(now);
	if !automatic {
		active.last_reply_at = Set(Some(now));
		active.pending_since = Set(None);
		active.reminded_at = Set(None);
		active.greeting_hold_at = Set(None);
	}
	if first_response {
		active.first_response_at = Set(Some(now));
	}
	let stops_gathering = owner_replied && active.info_gathering_since.as_ref().is_some();
	if owner_replied {
		active.owner_last_reply_at = Set(Some(now));
		active.info_gathering_since = Set(None);
	}
	let ticket = active.update(db).await?;
	if stops_gathering {
		held::drop_held(db, ticket.id, "gathering_stopped").await?;
	}
	if status != previous {
		events::write(
			db,
			ticket.id,
			reply.author_user_id,
			"status",
			json!({ "from": previous, "to": status, "reason": "reply", "message_id": message.id })
		)
		.await?;
	}
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	Ok(SentReply {
		ticket,
		message,
		user,
		discord_delivery
	})
}

pub(in crate::api) async fn after_reply(state: &ApiState, sent: &SentReply) {
	let runtime = &state.support_runtime;
	runtime.stream().wake();
	runtime.staff_events().ticket_updated(&sent.ticket);
	runtime.staff_events().message(&sent.ticket, &sent.message);
	let Some(user) = &sent.user else {
		return;
	};
	announce_messages(state, user, &sent.ticket, vec![sent.message.clone()]).await;
	announce_ticket(state, user, &sent.ticket).await;
	if sent.discord_delivery.is_none()
		&& sent.message.author_kind != SupportAuthorKind::Auto
		&& realtime::client_connected(state, user.minecraft_uuid).await
		&& let Err(error) =
			tickets::start_pending_clock(&state.database, &sent.ticket).await
	{
		tracing::warn!(error = %error, "couldn't start a support reply clock");
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PostStaffMessage {
	content: String,
	#[serde(default)]
	internal: bool,
	#[serde(default)]
	to_agent: bool,
	macro_id: Option<Uuid>,
	article_id: Option<Uuid>,
	#[serde(default)]
	as_helper: bool,
	#[serde(default)]
	triage: bool,
	#[serde(default)]
	offers_fix: bool,
	#[serde(default)]
	image_ids: Vec<Uuid>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct EditStaffMessage {
	content: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PostedStaffMessage {
	message: StaffMessage,
	attachments: Vec<StaffAttachment>,
	claimed: bool
}

pub(super) fn post_doc(op: TransformOperation) -> TransformOperation {
	op.id("postSupportStaffMessage")
		.summary("Reply on a ticket, or add a note or whisper")
		.description(
			"`internal` adds a note; `to_agent` adds a whisper (always internal). A \
			 public reply goes to the player in game and in the launcher, and on \
			 Discord when their latest message there came from Discord, and moves the \
			 ticket to `pending` unless it's `on_hold` or `resolved`. The first public \
			 reply on an up-for-grabs ticket claims it unless `triage`, `as_helper` or \
			 a triage macro is used. `409 not_owner` when someone else owns the ticket \
			 and `as_helper` isn't set; `409 agent_owner` on an agent-owned ticket, \
			 except a helper reply from a `SUPPORT_DEV` maintainer of the ticket's \
			 project; `409 closed` on a closed ticket. Notes, whispers and helper \
			 replies need `MANAGE_SUPPORT` or `SUPPORT_DEV` on the ticket; other public \
			 replies need `MANAGE_SUPPORT`. A macro's actions apply only on a reply \
			 that isn't a helper reply and comes from `MANAGE_SUPPORT`. `offers_fix` \
			 marks a public reply that offers a fix (the panel's \"Send and ask if \
			 fixed\"): on Discord it carries the It's fixed and I fixed it myself \
			 buttons, and the buttons leave older fix offers on the ticket. Ignored on \
			 notes and whispers. `image_ids` takes up to 4 images uploaded to this \
			 ticket through `POST /admin/support/tickets/{id}/images`; `content` may \
			 be empty when there are images. A reply's images go to the player in \
			 game and on Discord; a note's or whisper's stay with the team. \
			 `attachments` lists the images now on the message. `422 \
			 too_many_images` over 4, `422 image_missing` when an image expired, was \
			 already used or belongs to another ticket."
		)
		.tag("support")
}

pub(super) fn check_content(content: &str, max: usize) -> SupportResult<()> {
	if content.trim().is_empty() {
		return Err(SupportError::invalid("The message is empty"));
	}
	if content.chars().count() > max {
		return Err(SupportError::unprocessable(
			"too_long",
			format!("Messages can be at most {max} characters")
		));
	}
	Ok(())
}

async fn locked_ticket(
	db: &impl ConnectionTrait,
	id: Uuid
) -> SupportResult<support_tickets::Model> {
	SupportTickets::find_by_id(id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)
}

fn check_public(
	staff: &SupportStaff,
	access: TicketAccess,
	ticket: &support_tickets::Model,
	as_helper: bool
) -> SupportResult<()> {
	if !access.manage && !(access.maintainer && as_helper) {
		return Err(SupportError::Forbidden(
			"Without MANAGE_SUPPORT, public replies go out as helper replies"
		));
	}
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	if ownership_of(ticket) == Ownership::Agent && !(as_helper && access.maintainer) {
		return Err(SupportError::conflict(
			"agent_owner",
			"The agent owns this ticket. Take over, or whisper to the agent."
		));
	}
	if let Some(owner) = owner_of(ticket)
		&& owner != staff.user.id
		&& !as_helper
	{
		return Err(SupportError::conflict(
			"not_owner",
			"Someone else owns this ticket. Reply as helper, or ask them to hand it \
			 over."
		));
	}
	Ok(())
}

pub(super) async fn post_message(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<PostStaffMessage>
) -> SupportResult<(StatusCode, Json<PostedStaffMessage>)> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let image_ids = images::check_ids(&body.image_ids)?;
	if image_ids.is_empty() || !body.content.trim().is_empty() {
		check_content(&body.content, settings.support.limits.max_message_chars)?;
	}
	let internal = body.internal || body.to_agent;
	let macro_triage = match body.macro_id {
		Some(id) =>
			SupportMacros::find_by_id(id)
				.one(&state.database)
				.await?
				.ok_or_else(|| SupportError::invalid("That macro doesn't exist"))?
				.triage,
		None => false
	};

	if let Some(id) = body.article_id
		&& SupportKbArticles::find_by_id(id)
			.one(&state.database)
			.await?
			.is_none()
	{
		return Err(SupportError::invalid("That help article doesn't exist"));
	}

	let txn = state.database.begin().await?;
	let ticket = locked_ticket(&txn, path.id).await?;
	let access = staff.require(&txn, &ticket, Need::Note).await?;
	if internal {
		let message = messages::insert(&txn, cipher, NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(SupportAuthorKind::Staff),
			author_user_id: Some(staff.user.id),
			channel: Some(SupportChannel::Panel),
			content: &body.content,
			internal: true,
			to_agent: body.to_agent,
			macro_id: body.macro_id,
			..Default::default()
		})
		.await?;
		let added =
			images::attach(&txn, &state.s3_bucket, &ticket, &message, &image_ids).await?;
		txn.commit().await?;
		state
			.support_runtime
			.staff_events()
			.message(&ticket, &message);
		escalation::after_team_message(&state, staff.user.id, &message).await;
		let message = staff_message(&state.database, cipher, &ticket, message).await?;
		return Ok((
			StatusCode::CREATED,
			Json(PostedStaffMessage {
				message,
				attachments: added.iter().map(StaffAttachment::from).collect(),
				claimed: false
			})
		));
	}

	check_public(&staff, access, &ticket, body.as_helper)?;
	let claims = access.manage
		&& ownership_of(&ticket) == Ownership::UpForGrabs
		&& !body.as_helper
		&& !body.triage
		&& !macro_triage;
	let ticket = if claims {
		let me = staff.user.id;
		ownership::set_owner(
			&txn,
			ticket,
			Owner::Claimed(me),
			Some(me),
			"claim",
			json!({ "auto": true })
		)
		.await?
	} else {
		ticket
	};
	let name = contacts::display_name(&staff.user);
	let shown = public_name::shown_name(&txn, &staff.user).await?;
	let mut reply = Reply {
		author_kind: SupportAuthorKind::Staff,
		author_user_id: Some(staff.user.id),
		card: Some(Card::staff(&shown)),
		content: &body.content,
		macro_id: body.macro_id,
		article_id: body.article_id,
		agent_run_id: None,
		keep_status: false,
		offers_fix: body.offers_fix,
		files_ask: None
	};
	let message = insert_reply(&txn, cipher, &ticket, &reply).await?;
	let added =
		images::attach(&txn, &state.s3_bucket, &ticket, &message, &image_ids).await?;
	if let Some(card) = reply.card.as_mut() {
		card.files = images::card_files(&added);
	}
	let mut sent = deliver_held(&txn, cipher, ticket, message, reply).await?;
	let applied = macros::on_staff_send(
		&txn,
		cipher,
		sent.ticket.clone(),
		body.macro_id,
		staff.user.id,
		access.manage && !body.as_helper
	)
	.await?;
	txn.commit().await?;
	sent.ticket = applied.ticket;
	after_reply(&state, &sent).await;
	requests::announce(&state, &sent.ticket, &applied.requests).await;
	escalation::after_team_message(&state, staff.user.id, &sent.message).await;
	if body.as_helper
		&& let Some(owner) = owner_of(&sent.ticket)
		&& owner != staff.user.id
	{
		state.support_runtime.push().ticket(
			Audience::User(owner),
			PushKind::OwnerReply,
			&sent.ticket,
			Some(copy::helper_replied(&name, sent.ticket.number))
		);
	}
	if body.macro_id.is_some() {
		state
			.support_runtime
			.staff_events()
			.messages(&sent.ticket, &applied.lines);
		if let Some(user) = &sent.user {
			announce_messages(&state, user, &sent.ticket, applied.lines).await;
		}
	}
	let message =
		staff_message(&state.database, cipher, &sent.ticket, sent.message).await?;
	Ok((
		StatusCode::CREATED,
		Json(PostedStaffMessage {
			message,
			attachments: added.iter().map(StaffAttachment::from).collect(),
			claimed: claims
		})
	))
}

pub(super) fn edit_doc(op: TransformOperation) -> TransformOperation {
	op.id("editSupportStaffMessage")
		.summary("Edit a team message")
		.description(
			"Your own replies and notes can be edited at any time; others' need \
			 `ADMINISTRATOR`. The edit is pushed to Discord and in game; if Discord \
			 can't be updated, the ticket gets a `discord_update_failed` event. A reply \
			 still waiting to go out on Discord goes out with the new text."
		)
		.tag("support")
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportStaffMessage")
		.summary("Delete a team message")
		.description(
			"Your own replies and notes can be deleted at any time; others' need \
			 `ADMINISTRATOR`, except agent messages, which `MANAGE_SUPPORT` can delete. \
			 The message is removed on Discord and leaves a placeholder line in game. A \
			 reply still waiting to go out on Discord is dropped. Deleting a pending \
			 agent draft or an agent reply held for link approval discards it: it never \
			 goes out, the actions waiting with it are dropped, its open link approvals \
			 are cancelled, and the ticket gets an `agent_draft` `discarded` event (for \
			 a draft) and a `link_approval` `dropped` event with reason `discarded` (for \
			 a held reply)."
		)
		.tag("support")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
	Edit,
	Delete
}

fn may_change(
	staff: &SupportStaff,
	access: TicketAccess,
	message: &support_messages::Model,
	change: Change
) -> SupportResult<()> {
	let admin = staff.holds(perm::ADMINISTRATOR);
	let allowed = match message.author_kind {
		SupportAuthorKind::Contact | SupportAuthorKind::System => {
			return Err(SupportError::Forbidden(
				"Only team messages can be changed here"
			));
		}
		SupportAuthorKind::Staff if message.author_user_id == Some(staff.user.id) =>
			access.can_note(),
		SupportAuthorKind::Agent if change == Change::Delete => access.manage,
		SupportAuthorKind::Staff | SupportAuthorKind::Agent | SupportAuthorKind::Auto =>
			admin,
	};
	if allowed || admin {
		Ok(())
	} else {
		Err(SupportError::Forbidden("You can't change this message"))
	}
}

fn live_components(delivery: &support_deliveries::Model) -> Value {
	if delivery.payload.get(discord::SOLVED_BUTTONS) == Some(&json!(false)) {
		return json!([]);
	}
	delivery
		.payload
		.get("components")
		.cloned()
		.unwrap_or_else(|| json!([]))
}

fn discord_text(
	cipher: &MessageCipher,
	delivery: &support_deliveries::Model,
	before: &str,
	after: &str
) -> SupportResult<String> {
	let delivered = match delivery.payload.get("content").and_then(Value::as_str) {
		Some(sealed) => cipher.decrypt(sealed)?,
		None => String::new()
	};
	Ok(edited_text(&delivered, before, after))
}

/// An agent's first reply is stored with its AI disclosure on top, but Discord
/// gets that line from the card, so the delivered text can lack it.
fn edited_text(delivered: &str, before: &str, after: &str) -> String {
	if !before.is_empty() && delivered.contains(before) {
		return delivered.replacen(before, after, 1);
	}
	if let Some((line, body)) = before.split_once("\n\n")
		&& !body.is_empty()
		&& delivered.starts_with(body)
	{
		let after = after.strip_prefix(line).unwrap_or(after).trim_start();
		return delivered.replacen(body, after, 1);
	}
	after.to_owned()
}

async fn drop_delivery(
	db: &impl ConnectionTrait,
	message: &support_messages::Model,
	row: support_deliveries::Model
) -> SupportResult<()> {
	if row.status == SupportDeliveryStatus::Sent {
		if let Some(discord_message_id) = discord::sent_as(&row, message) {
			deliveries::enqueue(
				db,
				row.discord_user_id.as_deref(),
				SupportDeliveryKind::Delete,
				json!({ "discord_message_id": discord_message_id }),
				Some(message.ticket_id),
				Some(message.id)
			)
			.await?;
		}
		SupportDeliveries::delete_by_id(row.id).exec(db).await?;
		return Ok(());
	}
	let mut active: support_deliveries::ActiveModel = row.into();
	active.status = Set(SupportDeliveryStatus::Failed);
	active.last_error = Set(Some(MESSAGE_DELETED.to_owned()));
	active.acked_at = Set(Some(Utc::now().fixed_offset()));
	active.update(db).await?;
	Ok(())
}

/// Which pieces go when a message needs fewer of them. Buttons and files can't
/// move to another piece, so the ones without any go first.
fn spare_pieces(bare: &[bool], spare: usize) -> Vec<usize> {
	let mut order: Vec<usize> = (0..bare.len()).collect();
	order.sort_by_key(|&index| !bare[index]);
	order.truncate(spare);
	order
}

async fn push_discord_change(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	message: &support_messages::Model,
	change: Change,
	before: &str,
	after: &str
) -> SupportResult<()> {
	if message.internal {
		return Ok(());
	}
	let rows = SupportDeliveries::find()
		.filter(support_deliveries::Column::MessageId.eq(message.id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(
			Condition::any()
				.add(support_deliveries::Column::Status.is_in([
					SupportDeliveryStatus::Pending,
					SupportDeliveryStatus::Sent
				]))
				.add(
					support_deliveries::Column::LastError
						.is_not_in([discord::RESENT, MESSAGE_DELETED])
				)
		)
		.order_by_asc(support_deliveries::Column::CreatedAt)
		.order_by_asc(support_deliveries::Column::Id)
		.lock_exclusive()
		.all(db)
		.await?;
	if change == Change::Delete {
		for row in rows {
			drop_delivery(db, message, row).await?;
		}
		return Ok(());
	}
	let Some(last) = rows.last() else {
		return Ok(());
	};
	let text = discord_text(cipher, last, before, after)?;
	let sealed = cipher.encrypt(&text);
	let card = Card::from_value(last.payload.get(CARD));
	let discord_user_id = last.discord_user_id.clone();
	let parts = if card.plain { card.parts(&text) } else { 1 };
	let (missed, live): (Vec<_>, Vec<_>) = rows
		.into_iter()
		.partition(|row| row.status == SupportDeliveryStatus::Failed);
	for row in missed {
		let mut payload = row.payload.clone();
		payload["content"] = json!(sealed);
		let mut active: support_deliveries::ActiveModel = row.into();
		active.payload = Set(payload);
		active.update(db).await?;
	}
	let shown = live.len();
	let bare = live
		.iter()
		.map(|row| {
			let rows = open_delivery_components(cipher, Some(&live_components(row)))?;
			Ok(rows.as_array().is_none_or(Vec::is_empty)
				&& Card::from_value(row.payload.get(CARD)).files.is_empty())
		})
		.collect::<SupportResult<Vec<bool>>>()?;
	let spare = spare_pieces(&bare, shown.saturating_sub(parts));
	let mut kept = 0..;
	for (index, row) in live.into_iter().enumerate() {
		if spare.contains(&index) {
			drop_delivery(db, message, row).await?;
			continue;
		}
		let piece = Card {
			part: kept.next().unwrap_or_default(),
			files: Card::from_value(row.payload.get(CARD)).files,
			..card.clone()
		};
		let mut payload = row.payload.clone();
		payload["content"] = json!(sealed);
		payload[CARD] = piece.to_value();
		if row.status == SupportDeliveryStatus::Sent
			&& let Some(discord_message_id) = discord::sent_as(&row, message)
		{
			deliveries::enqueue(
				db,
				row.discord_user_id.as_deref(),
				SupportDeliveryKind::Edit,
				json!({
					"discord_message_id": discord_message_id,
					"content": sealed,
					"components": live_components(&row),
					"card": payload[CARD],
				}),
				Some(message.ticket_id),
				Some(message.id)
			)
			.await?;
		}
		let mut active: support_deliveries::ActiveModel = row.into();
		active.payload = Set(payload);
		active.update(db).await?;
	}
	if shown == 0 {
		return Ok(());
	}
	for part in shown..parts {
		let piece = Card {
			part,
			files: Vec::new(),
			..card.clone()
		};
		deliveries::enqueue(
			db,
			discord_user_id.as_deref(),
			SupportDeliveryKind::Deliver,
			json!({ "content": sealed, "components": [], "card": piece.to_value() }),
			Some(message.ticket_id),
			Some(message.id)
		)
		.await?;
	}
	Ok(())
}

async fn change_message(
	state: &ApiState,
	staff: &SupportStaff,
	path: &MessagePath,
	change: Change,
	content: Option<&str>
) -> SupportResult<(support_tickets::Model, support_messages::Model)> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let ticket = tickets::by_id(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let access = staff.require(&txn, &ticket, Need::Read).await?;
	let message = SupportMessages::find_by_id(path.message_id)
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::DeletedAt.is_null())
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	may_change(staff, access, &message, change)?;
	let discarded = change == Change::Delete
		&& held::discard(&txn, &ticket, &message, Some(staff.user.id)).await?;
	let before = cipher.decrypt(&message.content)?;
	let sealed_before = message.content.clone();
	let now = Utc::now().fixed_offset();
	let mut active: support_messages::ActiveModel = message.into();
	match (change, content) {
		(Change::Edit, Some(content)) => {
			active.content = Set(cipher.encrypt(content));
			active.edited_at = Set(Some(now));
		}
		_ => active.deleted_at = Set(Some(now))
	}
	let updated = active.update(&txn).await?;
	let data = match change {
		Change::Edit => json!({ "message_id": updated.id, "previous": sealed_before }),
		Change::Delete => json!({ "message_id": updated.id, "by": "staff" })
	};
	let kind = match change {
		Change::Edit => "edit",
		Change::Delete => "delete"
	};
	events::write(&txn, ticket.id, Some(staff.user.id), kind, data).await?;
	push_discord_change(
		&txn,
		cipher,
		&updated,
		change,
		&before,
		content.unwrap_or_default()
	)
	.await?;
	txn.commit().await?;
	state.support_runtime.stream().wake();
	state
		.support_runtime
		.staff_events()
		.message(&ticket, &updated);
	if discarded {
		state.support_runtime.staff_events().ticket_updated(&ticket);
		state
			.support_runtime
			.agent_events()
			.wake(&ticket, held::WAKE_DISCARDED);
	}
	if !updated.internal
		&& !updated.awaiting_choice
		&& !discarded
		&& let Some(user) = player_of(state, &ticket).await?
	{
		let (content, deleted) = match change {
			Change::Edit => (content.map(str::to_owned), false),
			Change::Delete => (Some(copy::REMOVED_BY_TEAM.to_owned()), true)
		};
		realtime::to_player(state, user.minecraft_uuid, || {
			ClientBoundPacket::SupportMessageUpdated {
				ticket_id: ticket.id,
				message_id: updated.id,
				content: content.clone(),
				deleted
			}
		})
		.await;
	}
	Ok((ticket, updated))
}

pub(super) async fn retract(
	state: &ApiState,
	staff: &SupportStaff,
	ticket_id: Uuid,
	message_id: i64
) -> SupportResult<()> {
	let path = MessagePath {
		id: ticket_id,
		message_id
	};
	change_message(state, staff, &path, Change::Delete, None).await?;
	Ok(())
}

async fn player_of(
	state: &ApiState,
	ticket: &support_tickets::Model
) -> SupportResult<Option<user::Model>> {
	let Some(contact) = contacts::by_id(&state.database, ticket.contact_id).await? else {
		return Ok(None);
	};
	Ok(match contact.user_id {
		Some(id) => User::find_by_id(id).one(&state.database).await?,
		None => None
	})
}

pub(super) async fn edit_message(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<MessagePath>,
	Json(body): Json<EditStaffMessage>
) -> SupportResult<Json<StaffMessage>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	check_content(&body.content, settings.support.limits.max_message_chars)?;
	let (ticket, updated) =
		change_message(&state, &staff, &path, Change::Edit, Some(&body.content)).await?;
	Ok(Json(
		staff_message(&state.database, cipher, &ticket, updated).await?
	))
}

pub(super) async fn delete_message(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<MessagePath>
) -> SupportResult<StatusCode> {
	change_message(&state, &staff, &path, Change::Delete, None).await?;
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use entities::sea_orm_active_enums::SupportTicketStatus;

	use super::{edited_text, next_status, spare_pieces};

	#[test]
	fn pieces_with_buttons_or_files_go_last() {
		assert_eq!(spare_pieces(&[false, true], 1), [1]);
		assert_eq!(spare_pieces(&[true, true, false], 2), [0, 1]);
		assert!(spare_pieces(&[true, false], 0).is_empty());
	}

	#[test]
	fn public_replies_wait_on_the_player_except_on_hold_and_solved() {
		assert_eq!(
			next_status(SupportTicketStatus::Open, false),
			SupportTicketStatus::Pending
		);
		assert_eq!(
			next_status(SupportTicketStatus::Pending, false),
			SupportTicketStatus::Pending
		);
		assert_eq!(
			next_status(SupportTicketStatus::OnHold, false),
			SupportTicketStatus::OnHold
		);
		assert_eq!(
			next_status(SupportTicketStatus::Resolved, false),
			SupportTicketStatus::Resolved
		);
		assert_eq!(
			next_status(SupportTicketStatus::Open, true),
			SupportTicketStatus::Open
		);
	}

	#[test]
	fn edits_keep_the_file_instructions() {
		let delivered = "send your log\n\nAttach latest.log here";
		assert_eq!(
			edited_text(delivered, "send your log", "send the log"),
			"send the log\n\nAttach latest.log here"
		);
		assert_eq!(
			edited_text(
				delivered,
				"Frost is an AI.\n\nsend your log",
				"Frost is an AI.\n\nsend the log"
			),
			"send the log\n\nAttach latest.log here"
		);
		assert_eq!(edited_text("other", "a", "b"), "b");
	}
}
