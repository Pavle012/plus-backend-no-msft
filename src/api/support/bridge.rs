use std::{net::IpAddr, time::Duration};

use aide::{
	axum::{
		ApiRouter,
		routing::{ApiMethodDocs, get_with, post_with}
	},
	generate::GenContext,
	openapi::{Operation, SecurityRequirement},
	operation::OperationInput,
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{FromRequestParts, Query, State},
	http::{StatusCode, request::Parts},
	routing::get
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportChannel,
		SupportChoiceOutcome,
		SupportTestBuildOutcome,
		SupportTicketStatus
	},
	support_attachments,
	support_contacts,
	support_dm_choices,
	support_messages,
	support_queued_messages,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DatabaseTransaction,
	DbBackend,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	Statement,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	api_tokens::{OPENAPI_SECURITY_NAME, SCOPE_SUPPORT_BRIDGE, TOKEN_HEADER},
	rate_limit::{ClientAddress, address_key},
	support::{
		SupportError,
		SupportResult,
		agent::{assign, fanout},
		attachments,
		choices::{self, Decided, Opened, Press, Settled},
		contacts::{self, DiscordContact},
		copy,
		deliveries,
		discord::{self, DiscordSource, InboundAttachment, Intake},
		events,
		incidents::{self, Pressed},
		intake::{self, ContactMessage, Context, FollowUp, Landing},
		language,
		limits::{self, AltFacts, NewTicketCheck, Refusal},
		link,
		outcomes,
		player::{announce_landed, announce_messages, announce_solved, announce_ticket},
		queue,
		realtime,
		rules,
		slots::SLOTS,
		solve_check::{self, Choice},
		stream,
		tickets
	},
	v0::websocket::structs::ClientBoundPacket
};

pub(in crate::api) struct BridgeToken;

impl OperationInput for BridgeToken {
	fn operation_input(_ctx: &mut GenContext, operation: &mut Operation) {
		operation.security.push(SecurityRequirement::from([(
			OPENAPI_SECURITY_NAME.to_owned(),
			Vec::new()
		)]));
	}
}

impl FromRequestParts<ApiState> for BridgeToken {
	type Rejection = SupportError;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState
	) -> Result<Self, SupportError> {
		let key = parts
			.headers
			.get(TOKEN_HEADER)
			.and_then(|value| value.to_str().ok())
			.ok_or(SupportError::Forbidden(
				"Send the bridge token as X-Api-Token"
			))?
			.to_owned();
		let Ok(ClientAddress(ip)) = ClientAddress::from_request_parts(parts, state).await;
		let ip = ip.unwrap_or(IpAddr::from([0, 0, 0, 0]));
		let resolved = state
			.api_tokens
			.resolve(&key, address_key(ip))
			.await
			.ok_or(SupportError::Forbidden("Invalid or revoked API token"))?;
		if !resolved.has_scope(SCOPE_SUPPORT_BRIDGE) {
			return Err(SupportError::Forbidden(
				"This token can't use the support bridge"
			));
		}
		Ok(Self)
	}
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct BotReply {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) content: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) components: Option<Value>,
	#[serde(skip_serializing_if = "is_false")]
	pub(super) update: bool,
	#[serde(skip_serializing_if = "is_false")]
	pub(super) ephemeral: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) followup: Option<String>
}

fn is_false(value: &bool) -> bool { !*value }

impl BotReply {
	pub(super) fn text(content: impl Into<String>) -> Self {
		Self {
			content: Some(content.into()),
			..Default::default()
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Inbound {
	slot: i16,
	discord_user_id: String,
	name: String,
	#[serde(default)]
	global_name: Option<String>,
	#[serde(default)]
	avatar: Option<String>,
	dm_channel_id: String,
	discord_message_id: String,
	#[serde(default)]
	content: String,
	#[serde(default)]
	attachments: Vec<InboundAttachment>,
	#[serde(default)]
	guild_joined_at: Option<DateTime<Utc>>,
	#[serde(default)]
	locale: Option<String>
}

#[derive(Debug, Default, Serialize, JsonSchema)]
struct InboundResult {
	ticket_id: Option<Uuid>,
	reply: Option<BotReply>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Interaction {
	slot: i16,
	discord_user_id: String,
	dm_channel_id: String,
	discord_message_id: String,
	custom_id: String,
	#[serde(default)]
	values: Vec<String>,
	#[serde(default)]
	locale: Option<String>,
	#[serde(default)]
	guild_joined_at: Option<DateTime<Utc>>
}

#[derive(Debug, Default, Serialize, JsonSchema)]
struct InteractionResult {
	reply: Option<BotReply>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DiscordEdit {
	slot: i16,
	discord_message_id: String,
	content: String
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DiscordDelete {
	slot: i16,
	discord_message_id: String
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SlotQuery {
	slot: i16
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
struct OpenChannel {
	discord_user_id: String,
	dm_channel_id: String,
	last_discord_message_id: Option<String>
}

fn doc(
	id: &'static str,
	summary: &'static str,
	description: &'static str
) -> impl FnOnce(TransformOperation) -> TransformOperation {
	move |op| {
		let op = op.id(id).summary(summary).tag("support-bridge");
		if description.is_empty() {
			op
		} else {
			op.description(description)
		}
	}
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/support/bridge/discord/inbound",
			post_with(
				inbound,
				doc(
					"supportBridgeInbound",
					"A DM to one of the support bots",
					"`ticket_id` is null when the DM didn't reach a ticket; `reply` \
					 then says why. A retry with a stored `discord_message_id` returns \
					 the same result."
				)
			)
		)
		.api_route(
			"/support/bridge/discord/interaction",
			post_with(
				interaction,
				doc(
					"supportBridgeInteraction",
					"A button press in a support bot's DM",
					"`reply.update` means edit the pressed message's components instead \
					 of replying. `reply.followup` is a private line to send after that \
					 edit. `values` carries a select menu's picked options."
				)
			)
		)
		.api_route(
			"/support/bridge/discord/edit",
			post_with(edit, doc("supportBridgeEdit", "A player edited a DM", ""))
		)
		.api_route(
			"/support/bridge/discord/delete",
			post_with(
				delete,
				doc("supportBridgeDelete", "A player deleted a DM", "")
			)
		)
		.api_route(
			"/support/bridge/discord/open-channels",
			get_with(
				open_channels,
				doc(
					"supportBridgeOpenChannels",
					"DM channels to replay after a bot reconnects",
					""
				)
			)
		)
		.route("/support/bridge/discord/stream", get(stream::stream))
		.api_route_docs(
			"/support/bridge/discord/stream",
			ApiMethodDocs::new("get", {
				let mut operation = Operation::default();
				_ = doc(
					"supportBridgeStream",
					"The bot service's delivery stream",
					"A websocket for the Discord bot service. Only the newest \
					 connection is served. The server sends JSON items with a `type`: \
					 `DeliverMessage`, `EditMessage`, `DeleteMessage`, \
					 `RefreshAttachment` and `PostPanel` carry a `delivery_id` and \
					 `slot`, and each needs an ack. `Typing` and `PointerConfigChanged` \
					 need none. The service answers each delivery with a \
					 `SupportBridgeAck`, `{delivery_id, discord_message_id?, error?, \
					 attachments?}`. `error` is a short code: `rate_limited`, \
					 `transient`, `bot_unavailable` and `unknown_message` are retried, \
					 and anything else, such as `forbidden`, is final. It also sends \
					 `SupportBridgeEvent` items, `BotStatus` and `ServerInfo`, which \
					 carry a `type`. Needs an API token with the `support_bridge` scope \
					 in `X-Api-Token`."
				)(TransformOperation::new(&mut operation))
				.response_with::<{ StatusCode::SWITCHING_PROTOCOLS.as_u16() }, (), _>(
					|res| {
						res.description(
							"Communication continues over the WebSocket protocol"
						)
					}
				);
				operation.security.push(SecurityRequirement::from([(
					OPENAPI_SECURITY_NAME.to_owned(),
					Vec::new()
				)]));
				operation
			})
		)
}

fn check_slot(slot: i16) -> SupportResult<()> {
	if SLOTS.contains(&slot) {
		Ok(())
	} else {
		Err(SupportError::invalid("slot must be 1, 2 or 3"))
	}
}

async fn may_reply(state: &ApiState, discord_user_id: &str, interval_secs: u64) -> bool {
	let replies = state.support_runtime.replies();
	let now = Utc::now();
	if let Some(last) = replies.get(discord_user_id).await
		&& (now - last).num_seconds() < interval_secs as i64
	{
		return false;
	}
	replies.insert(discord_user_id.to_owned(), now).await;
	true
}

async fn once(state: &ApiState, key: String) -> bool {
	let notices = state.support_runtime.notices();
	if notices.contains_key(&key) {
		return false;
	}
	notices.insert(key, ()).await;
	true
}

fn refusal_reply(refusal: &Refusal, state: &ApiState, discord_user_id: &str) -> BotReply {
	let settings = state.settings.get();
	let text = refusal.discord_text(&settings.support);
	match refusal {
		Refusal::AltAccount | Refusal::AltUnsolved => BotReply {
			content: Some(text),
			components: Some(json!([discord::link_row(discord_user_id)])),
			update: false,
			..Default::default()
		},
		_ => BotReply::text(text)
	}
}

async fn already_stored(
	db: &impl ConnectionTrait,
	discord_message_id: &str
) -> SupportResult<Option<Option<Uuid>>> {
	if let Some(message) = SupportMessages::find()
		.filter(support_messages::Column::DiscordMessageId.eq(discord_message_id))
		.one(db)
		.await?
	{
		return Ok(Some(Some(message.ticket_id)));
	}
	Ok(SupportQueuedMessages::find()
		.filter(support_queued_messages::Column::DiscordMessageId.eq(discord_message_id))
		.one(db)
		.await?
		.map(|queued| queued.ticket_id))
}

struct Who {
	contact: support_contacts::Model,
	user: Option<user::Model>
}

async fn who(
	db: &impl ConnectionTrait,
	discord_user_id: &str,
	name: Option<&str>,
	create: bool
) -> SupportResult<Option<Who>> {
	Ok(contacts::resolve_discord(db, discord_user_id, name, create)
		.await?
		.map(|resolved| {
			let user = resolved.user().cloned();
			Who {
				contact: resolved.into_contact(),
				user
			}
		}))
}

async fn inbound(
	State(state): State<ApiState>,
	_token: BridgeToken,
	Json(body): Json<Inbound>
) -> SupportResult<Json<InboundResult>> {
	check_slot(body.slot)?;
	state.support_runtime.cipher()?;
	if let Some(ticket_id) =
		already_stored(&state.database, &body.discord_message_id).await?
	{
		return Ok(Json(InboundResult {
			ticket_id,
			reply: None
		}));
	}
	let all = state.settings.get();
	let settings = &all.support;
	let name = body.global_name.as_deref().unwrap_or(&body.name);
	let _ = (&body.avatar, &body.locale);

	let txn = state.database.begin().await?;
	let who = who(&txn, &body.discord_user_id, Some(name), true)
		.await?
		.ok_or_else(|| SupportError::internal("couldn't create a support contact"))?;
	contacts::record_discord_facts(
		&txn,
		&body.discord_user_id,
		Some(&body.name),
		body.guild_joined_at
	)
	.await?;
	contacts::record_dm_channel(&txn, &who.contact, body.slot, &body.dm_channel_id)
		.await?;
	if who
		.contact
		.panel_greeting
		.as_ref()
		.and_then(|greeting| greeting.get("slot"))
		.and_then(Value::as_i64)
		== Some(i64::from(body.slot))
	{
		SupportContacts::update_many()
			.col_expr(
				support_contacts::Column::PanelGreeting,
				Expr::value(Option::<Value>::None)
			)
			.filter(support_contacts::Column::Id.eq(who.contact.id))
			.exec(&txn)
			.await?;
	}
	txn.commit().await?;
	let contact = contacts::by_id(&state.database, who.contact.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let user = who.user;
	let discord_user_id = body.discord_user_id.as_str();
	let interval = settings.limits.discord_reply_interval_secs;

	if let Some(block) = contacts::block_of(&contact, user.as_ref()) {
		let key = format!(
			"block:{}:{}",
			contact.id,
			contact
				.blocked_until
				.map(|at| at.timestamp())
				.unwrap_or_default()
		);
		let reply = once(&state, key)
			.await
			.then(|| BotReply::text(block.message(&settings.privacy_contact)));
		return Ok(Json(InboundResult {
			ticket_id: None,
			reply
		}));
	}
	if body.content.chars().count() > settings.limits.max_message_chars {
		let reply = may_reply(&state, discord_user_id, interval)
			.await
			.then(|| BotReply::text(copy::too_long(settings.limits.max_message_chars)));
		return Ok(Json(InboundResult {
			ticket_id: None,
			reply
		}));
	}
	if body.content.trim().is_empty() && body.attachments.is_empty() {
		return Ok(Json(InboundResult::default()));
	}

	let intake = discord::fetch_files(
		state.support_runtime.discord_fetch(),
		settings,
		&body.attachments
	)
	.await;
	let source = DiscordSource {
		slot: body.slot,
		discord_user_id,
		dm_channel_id: &body.dm_channel_id,
		discord_message_id: &body.discord_message_id
	};
	let landed = land_discord(
		&state,
		&contact,
		user.as_ref(),
		AltFacts {
			guild_joined_at: body.guild_joined_at
		},
		&source,
		&body.content,
		intake,
		None
	)
	.await?;
	if let Some(queued) = landed.queued {
		let reply = match queued {
			Queued::Full { wait, oldest } =>
				once(&state, format!("queue_full:{}:{oldest}", contact.id))
					.await
					.then(|| {
						BotReply::text(copy::queue_full(
							settings.queue.max_per_contact,
							&copy::plain_wait(wait.as_secs())
						))
					}),
			Queued::Held { first } => first.then(|| BotReply::text(copy::QUEUE_NOTICE))
		};
		return Ok(Json(InboundResult {
			ticket_id: landed.ticket_id,
			reply
		}));
	}
	let reply = match landed.refusal {
		Some(refusal) => may_reply(&state, discord_user_id, interval)
			.await
			.then(|| refusal_reply(&refusal, &state, discord_user_id)),
		None if !landed.notes.is_empty() =>
			Some(BotReply::text(landed.notes.join("\n\n"))),
		None => None
	};
	Ok(Json(InboundResult {
		ticket_id: landed.ticket_id,
		reply
	}))
}

pub(super) struct DiscordLanded {
	pub(super) ticket_id: Option<Uuid>,
	pub(super) refusal: Option<Refusal>,
	pub(super) notes: Vec<String>,
	pub(super) queued: Option<Queued>
}

pub(super) enum Queued {
	Held { first: bool },
	Full { wait: Duration, oldest: i64 }
}

pub(super) fn slot_moved(follow_up: &FollowUp) -> bool {
	let slot = follow_up.opening.ticket.slot;
	slot.is_some()
		&& (follow_up.displaced.is_some()
			|| follow_up
				.previous
				.as_ref()
				.is_some_and(|previous| previous.slot == slot))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn land_discord(
	state: &ApiState,
	contact: &support_contacts::Model,
	user: Option<&user::Model>,
	alt: AltFacts,
	source: &DiscordSource<'_>,
	content: &str,
	intake: Intake,
	queued_at: Option<DateTime<FixedOffset>>
) -> SupportResult<DiscordLanded> {
	let cipher = state.support_runtime.cipher()?;
	let all = state.settings.get();
	let settings = &all.support;
	let txn = state.database.begin().await?;
	let locked = contacts::lock(&txn, contact.id)
		.await?
		.ok_or(SupportError::Unavailable)?;
	if let Some(ticket_id) = already_stored(&txn, source.discord_message_id).await? {
		return Ok(DiscordLanded {
			ticket_id,
			refusal: None,
			notes: Vec::new(),
			queued: None
		});
	}
	let contact = &locked;
	let context = Context {
		cipher,
		settings,
		agent: &all.support_agent,
		contact,
		user,
		alt: Some(alt)
	};
	let message = ContactMessage {
		content,
		attachments: intake.count(),
		author_user_id: user.map(|user| user.id),
		channel: SupportChannel::Discord,
		discord_message_id: Some(source.discord_message_id.to_owned()),
		discord_slot: Some(source.slot),
		idempotency_key: None,
		queued_at,
		created_at: None
	};

	discord::resend_missed(&txn, cipher, contact, source.slot).await?;
	let in_slot = tickets::in_slot(&txn, contact.id, source.slot).await?;
	let last_closed = match &in_slot {
		Some(_) => None,
		None => tickets::last_closed_in_slot(&txn, contact.id, source.slot).await?
	};
	let target = in_slot.as_ref().or(last_closed.as_ref()).map(|ticket| ticket.id);
	let waiting = SupportQueuedMessages::find()
		.filter(support_queued_messages::Column::ContactId.eq(contact.id))
		.filter(support_queued_messages::Column::DeletedAt.is_null())
		.order_by_asc(support_queued_messages::Column::Id)
		.all(&txn)
		.await?;
	let rate = limits::message_rate(&txn, contact.id).await?;
	if !waiting.is_empty() || rate.over(settings) {
		let in_this_slot = |row: &&support_queued_messages::Model| {
			row.channel == SupportChannel::Discord && row.discord_slot == Some(source.slot)
		};
		let pending_opening = waiting
			.iter()
			.filter(in_this_slot)
			.any(|row| row.ticket_id.is_none());
		let target = if pending_opening { None } else { target };
		let opening_waits = pending_opening
			|| waiting
				.iter()
				.filter(in_this_slot)
				.any(|row| row.opens_ticket && row.ticket_id == target);
		let landing_on = in_slot.as_ref().or(last_closed.as_ref());
		let opens_ticket = !opening_waits
			&& intake::opens_ticket(landing_on, content, message.attachments);
		if opens_ticket
			&& let Some(refusal) = intake::refuse_opening(
				&txn,
				&context,
				landing_on,
				content,
				message.attachments
			)
			.await?
		{
			txn.commit().await?;
			state.support_runtime.stream().wake();
			return Ok(DiscordLanded {
				ticket_id: None,
				refusal: Some(refusal),
				notes: Vec::new(),
				queued: None
			});
		}
		if waiting.len() as u64 >= u64::from(settings.queue.max_per_contact) {
			let frees = limits::rate_frees_at(&txn, contact.id, settings).await?;
			txn.commit().await?;
			state.support_runtime.stream().wake();
			return Ok(DiscordLanded {
				ticket_id: None,
				refusal: None,
				notes: Vec::new(),
				queued: Some(Queued::Full {
					wait: (frees - Utc::now()).to_std().unwrap_or_default(),
					oldest: waiting.first().map(|row| row.id).unwrap_or_default()
				})
			});
		}
		let entries = queue::discord_entries(
			&state.s3_bucket,
			contact.id,
			source.dm_channel_id,
			intake
		)
		.await?;
		let inserted =
			SupportQueuedMessages::insert(support_queued_messages::ActiveModel {
				contact_id: Set(contact.id),
				ticket_id: Set(target),
				channel: Set(SupportChannel::Discord),
				discord_message_id: Set(Some(source.discord_message_id.to_owned())),
				discord_slot: Set(Some(source.slot)),
				content: Set(cipher.encrypt(content)),
				attachments: Set(queue::seal_entries(cipher, &entries)),
				created_at: Set(Utc::now().fixed_offset()),
				opens_ticket: Set(opens_ticket),
				..Default::default()
			})
			.exec_without_returning(&txn)
			.await;
		let committed = match inserted {
			Ok(_) => txn.commit().await,
			Err(error) => Err(error)
		};
		if let Err(error) = committed {
			attachments::remove_objects(
				&state.s3_bucket,
				&queue::entry_keys(&entries)
			)
			.await;
			return Err(error.into());
		}
		state.support_runtime.stream().wake();
		return Ok(DiscordLanded {
			ticket_id: target,
			refusal: None,
			notes: Vec::new(),
			queued: Some(Queued::Held {
				first: waiting.is_empty()
			})
		});
	}

	if let Some(ticket) = &in_slot
		&& ticket.status == SupportTicketStatus::Resolved
		&& let Some(panel) =
			choices::live_panel(&txn, contact.id, source.slot, ticket.id).await?
	{
		return land_on_panel(state, txn, &context, panel, source, message, intake).await;
	}

	let mut held_ticket = None;
	if let Some(ticket) = &in_slot
		&& intake::holds_for_choice(
			&txn,
			contact.id,
			ticket,
			source.slot,
			content,
			message.attachments
		)
		.await?
	{
		held_ticket = Some(ticket.clone());
	}
	if let Some(ticket) = held_ticket {
		let held = choices::hold(&txn, &context, &ticket, source.slot, message).await?;
		let stored = discord::store_files(
			&txn,
			&state.s3_bucket,
			cipher,
			settings,
			&held.message,
			source,
			intake
		)
		.await?;
		if let Err(error) = txn.commit().await {
			attachments::remove_objects(&state.s3_bucket, &stored.written).await;
			return Err(error.into());
		}
		state.support_runtime.stream().wake();
		return Ok(DiscordLanded {
			ticket_id: Some(ticket.id),
			refusal: None,
			notes: stored.notes,
			queued: None
		});
	}

	let mut landing = match in_slot.or(last_closed) {
		Some(ticket) => intake::land(&txn, &context, ticket, message).await?,
		None => intake::open_in_slot(&txn, &context, source.slot, message).await?
	};
	if let Landing::Refused(refusal) = landing {
		txn.commit().await?;
		state.support_runtime.stream().wake();
		return Ok(DiscordLanded {
			ticket_id: None,
			refusal: Some(refusal),
			notes: Vec::new(),
			queued: None
		});
	}
	let mut notes = Vec::new();
	let mut written = Vec::new();
	if let Some(row) = landing.message().cloned() {
		let stored = discord::store_files(
			&txn,
			&state.s3_bucket,
			cipher,
			settings,
			&row,
			source,
			intake
		)
		.await?;
		notes = stored.notes;
		written = stored.written;
	}
	let finished = async {
		let mut orphans = Vec::new();
		let ticket_id = match &mut landing {
			Landing::Added(added) => {
				if added.reopened {
					discord::line(
						&txn,
						cipher,
						contact,
						&added.ticket,
						&copy::reopened(added.ticket.number),
						json!([])
					)
					.await?;
				}
				added.ticket.id
			}
			Landing::FollowUp(follow_up) => {
				orphans.append(&mut follow_up.orphaned_choices);
				let opening = &follow_up.opening;
				if slot_moved(follow_up) {
					discord::slot_switch(&txn, cipher, contact, &opening.ticket).await?;
				}
				if discord::send_welcome(
					&txn,
					cipher,
					settings,
					opening.mode,
					contact,
					&opening.ticket,
					&opening.welcome
				)
				.await?
				.is_some()
				{
					incidents::offer_banner(
						&txn,
						cipher,
						contact,
						&opening.ticket,
						Some(content)
					)
					.await?;
				}
				if opening.greeting.is_some() {
					discord::line(
						&txn,
						cipher,
						contact,
						&opening.ticket,
						copy::GREETING_ONLY,
						json!([])
					)
					.await?;
				}
				opening.ticket.id
			}
			Landing::Refused(_) =>
				return Err(SupportError::internal("refusal already handled")),
		};
		let settled = choices::settle(&txn, &context, orphans).await?;
		txn.commit().await?;
		Ok::<_, SupportError>((ticket_id, settled))
	}
	.await;
	let (ticket_id, settled) = match finished {
		Ok(done) => done,
		Err(error) => {
			attachments::remove_objects(&state.s3_bucket, &written).await;
			return Err(error);
		}
	};
	state.support_runtime.stream().wake();
	choices::delete_dropped(state, &settled.dropped_keys).await;
	state.support_runtime.staff_events().landing(&landing);
	state.support_runtime.staff_events().settled(&settled);
	if let Some(user) = user {
		announce_landed(state, user, &landing).await;
		announce_settled(state, user, &settled).await;
	}
	rules::spawn_for_landing(state, &landing);
	rules::spawn_for_settled(state, &settled);
	Ok(DiscordLanded {
		ticket_id: Some(ticket_id),
		refusal: None,
		notes,
		queued: None
	})
}

async fn land_on_panel(
	state: &ApiState,
	txn: DatabaseTransaction,
	context: &Context<'_>,
	panel: support_dm_choices::Model,
	source: &DiscordSource<'_>,
	message: ContactMessage<'_>,
	intake: Intake
) -> SupportResult<DiscordLanded> {
	if let Some(refusal) = limits::check_new_ticket(
		&txn,
		context.settings,
		context.contact,
		context.user,
		NewTicketCheck {
			follow_up: false,
			open_cap: true,
			alt: context.alt
		}
	)
	.await?
	{
		choices::refuse_panel(&txn, panel, refusal.code()).await?;
		txn.commit().await?;
		return Ok(DiscordLanded {
			ticket_id: None,
			refusal: Some(refusal),
			notes: Vec::new(),
			queued: None
		});
	}
	let held = choices::hold_for_panel(&txn, context, &panel, message).await?;
	let stored = discord::store_files(
		&txn,
		&state.s3_bucket,
		context.cipher,
		context.settings,
		&held,
		source,
		intake
	)
	.await?;
	let finished = async {
		let mut orphans = Vec::new();
		let decided = choices::decide_as_new(
			&txn,
			context,
			panel,
			SupportChoiceOutcome::New,
			&mut orphans
		)
		.await?;
		let settled = choices::settle(&txn, context, orphans).await?;
		txn.commit().await?;
		Ok::<_, SupportError>((decided, settled))
	}
	.await;
	let (decided, settled) = match finished {
		Ok(done) => done,
		Err(error) => {
			attachments::remove_objects(&state.s3_bucket, &stored.written).await;
			return Err(error);
		}
	};
	state.support_runtime.stream().wake();
	choices::delete_dropped(state, &settled.dropped_keys).await;
	state.support_runtime.staff_events().settled(&settled);
	rules::spawn_for_settled(state, &settled);
	let ticket_id = match decided {
		Decided::Opened(opened) => {
			let ticket_id = opened.ticket.id;
			announce_opened(state, context.user, *opened, None).await?;
			Some(ticket_id)
		}
		Decided::Refused(refused) => {
			choices::delete_dropped(state, &refused.dropped_keys).await;
			None
		}
	};
	if let Some(user) = context.user {
		announce_settled(state, user, &settled).await;
	}
	Ok(DiscordLanded {
		ticket_id,
		refusal: None,
		notes: stored.notes,
		queued: None
	})
}

pub(super) async fn announce_opened(
	state: &ApiState,
	user: Option<&user::Model>,
	mut opened: Opened,
	locale: Option<&str>
) -> SupportResult<()> {
	if let Some(updated) =
		language::apply_interaction_locale(&state.database, opened.ticket.id, locale)
			.await?
	{
		opened.ticket = updated;
	}
	state
		.support_runtime
		.staff_events()
		.ticket_created(&opened.ticket);
	rules::spawn_for_rows(state, opened.ticket.id, &opened.rows);
	if let Some(user) = user {
		if let Some(displaced) = &opened.displaced {
			announce_ticket(state, user, displaced).await;
		}
		announce_messages(state, user, &opened.ticket, opened.rows.clone()).await;
		announce_ticket(state, user, &opened.ticket).await;
	}
	Ok(())
}

pub(super) async fn announce_settled(
	state: &ApiState,
	user: &user::Model,
	settled: &Settled
) {
	for closed in &settled.closed {
		announce_ticket(state, user, closed).await;
	}
	for opened in &settled.opened {
		announce_messages(state, user, &opened.ticket, opened.rows.clone()).await;
		announce_ticket(state, user, &opened.ticket).await;
	}
}

enum Button {
	Category {
		ticket_id: Uuid,
		category: String
	},
	Link {
		discord_user_id: String
	},
	Solved {
		ticket_id: Uuid,
		self_resolved: bool
	},
	Rate {
		ticket_id: Uuid,
		up: bool
	},
	Same {
		choice_id: Uuid
	},
	New {
		choice_id: Uuid
	},
	Incident {
		ticket_id: Uuid,
		incident_id: Uuid,
		mine: bool
	},
	TestBuild {
		build_id: Uuid,
		outcome: SupportTestBuildOutcome
	}
}

fn parse_button(custom_id: &str, values: &[String]) -> Option<Button> {
	let mut parts = custom_id.splitn(3, ':');
	let kind = parts.next()?;
	let first = parts.next()?;
	let rest = parts.next();
	let uuid = || Uuid::parse_str(first).ok();
	Some(match kind {
		"cat" => Button::Category {
			ticket_id: uuid()?,
			category: rest.or(values.first().map(String::as_str))?.to_owned()
		},
		"link" => Button::Link {
			discord_user_id: first.to_owned()
		},
		"solved" => Button::Solved {
			ticket_id: uuid()?,
			self_resolved: match rest {
				None | Some("fixed") => false,
				Some("self") => true,
				_ => return None
			}
		},
		"rate" => Button::Rate {
			ticket_id: uuid()?,
			up: match rest? {
				"up" => true,
				"down" => false,
				_ => return None
			}
		},
		"same" => Button::Same { choice_id: uuid()? },
		"new" => Button::New { choice_id: uuid()? },
		_ => {
			if let Some((build_id, outcome)) = outcomes::parse_button(kind, first, rest) {
				return Some(Button::TestBuild { build_id, outcome });
			}
			let (ticket_id, incident_id, mine) =
				incidents::parse_button(kind, first, rest)?;
			Button::Incident {
				ticket_id,
				incident_id,
				mine
			}
		}
	})
}

fn in_play(ticket: &support_tickets::Model, contact_id: Uuid, slot: i16) -> bool {
	ticket.contact_id == contact_id
		&& ticket.slot == Some(slot)
		&& ticket.status != SupportTicketStatus::Closed
}

fn older() -> SupportResult<Json<InteractionResult>> {
	Ok(Json(InteractionResult {
		reply: Some(BotReply::text(copy::OLDER_BUTTON))
	}))
}

async fn interaction(
	State(state): State<ApiState>,
	_token: BridgeToken,
	Json(body): Json<Interaction>
) -> SupportResult<Json<InteractionResult>> {
	check_slot(body.slot)?;
	let cipher = state.support_runtime.cipher()?;
	let _ = (&body.dm_channel_id, &body.discord_message_id);
	contacts::record_discord_facts(
		&state.database,
		&body.discord_user_id,
		None,
		body.guild_joined_at
	)
	.await?;
	let Some(button) = parse_button(&body.custom_id, &body.values) else {
		return older();
	};
	let all = state.settings.get();
	let settings = &all.support;

	if let Button::Link { discord_user_id } = &button {
		if *discord_user_id != body.discord_user_id {
			return Ok(Json(InteractionResult::default()));
		}
		if let Some(DiscordContact::Linked { .. }) =
			contacts::resolve_discord(&state.database, discord_user_id, None, false)
				.await?
		{
			return Ok(Json(InteractionResult {
				reply: Some(BotReply::text(copy::ALREADY_LINKED))
			}));
		}
		let url = link::discord_link_url(
			&state.support_runtime,
			discord_user_id,
			Some(body.slot)
		)
		.await;
		return Ok(Json(InteractionResult {
			reply: Some(BotReply {
				content: Some(copy::LINK_BUTTON_PROMPT.to_owned()),
				components: Some(json!([{
					"type": 1,
					"components": [deliveries::link_button(copy::OPEN_LINK, &url)],
				}])),
				update: false,
				..Default::default()
			})
		}));
	}

	let Some(who) = who(&state.database, &body.discord_user_id, None, false).await?
	else {
		return older();
	};
	let contact = who.contact;
	let user = who.user;
	if let Button::Incident {
		ticket_id,
		incident_id,
		mine
	} = button
	{
		return match incidents::press(
			&state,
			contact.id,
			body.slot,
			ticket_id,
			incident_id,
			mine
		)
		.await?
		{
			Pressed::Older => older(),
			Pressed::Reply(text) => Ok(Json(InteractionResult {
				reply: Some(BotReply::text(text))
			}))
		};
	}
	if let Button::TestBuild { build_id, outcome } = button {
		let reply = outcomes::press(&state, &contact, body.slot, build_id, outcome).await?;
		return Ok(Json(InteractionResult { reply: Some(reply) }));
	}
	let context = Context {
		cipher,
		settings,
		agent: &all.support_agent,
		contact: &contact,
		user: user.as_ref(),
		alt: body
			.guild_joined_at
			.or_else(|| {
				contact
					.guild_joined_at
					.map(|joined| joined.with_timezone(&Utc))
			})
			.map(|joined| AltFacts {
				guild_joined_at: Some(joined)
			})
	};

	if let Button::Same { choice_id } | Button::New { choice_id } = &button {
		let same = matches!(button, Button::Same { .. });
		let txn = state.database.begin().await?;
		let Some(locked) = contacts::lock(&txn, contact.id).await? else {
			return older();
		};
		let context = Context {
			contact: &locked,
			..context
		};
		let mut orphans = Vec::new();
		let pressed = choices::press(
			&txn,
			&context,
			*choice_id,
			&body.discord_user_id,
			same,
			&mut orphans
		)
		.await?;
		let settled = choices::settle(&txn, &context, orphans).await?;
		txn.commit().await?;
		state.support_runtime.stream().wake();
		choices::delete_dropped(&state, &settled.dropped_keys).await;
		state.support_runtime.staff_events().settled(&settled);
		rules::spawn_for_settled(&state, &settled);
		let reply = match pressed {
			Press::Answer(text) => Some(BotReply::text(text)),
			Press::Same {
				ticket,
				rows,
				reply
			} => {
				let ticket = language::apply_interaction_locale(
					&state.database,
					ticket.id,
					body.locale.as_deref()
				)
				.await?
				.map(Box::new)
				.unwrap_or(ticket);
				state.support_runtime.staff_events().ticket_updated(&ticket);
				state
					.support_runtime
					.staff_events()
					.messages(&ticket, &rows);
				rules::spawn_for_rows(&state, ticket.id, &rows);
				if let Some(user) = &user {
					announce_messages(&state, user, &ticket, rows).await;
					announce_ticket(&state, user, &ticket).await;
				}
				Some(BotReply::text(reply))
			}
			Press::New(Decided::Opened(mut opened)) => {
				if let Some(updated) = language::apply_interaction_locale(
					&state.database,
					opened.ticket.id,
					body.locale.as_deref()
				)
				.await?
				{
					opened.ticket = updated;
				}
				state
					.support_runtime
					.staff_events()
					.ticket_created(&opened.ticket);
				rules::spawn_for_rows(&state, opened.ticket.id, &opened.rows);
				if let Some(user) = &user {
					if let Some(displaced) = &opened.displaced {
						announce_ticket(&state, user, displaced).await;
					}
					announce_messages(&state, user, &opened.ticket, opened.rows.clone())
						.await;
					announce_ticket(&state, user, &opened.ticket).await;
				}
				None
			}
			Press::New(Decided::Refused(refused)) => {
				choices::delete_dropped(&state, &refused.dropped_keys).await;
				None
			}
		};
		if let Some(user) = &user {
			announce_settled(&state, user, &settled).await;
		}
		return Ok(Json(InteractionResult { reply }));
	}

	let ticket_id = match &button {
		Button::Category { ticket_id, .. }
		| Button::Solved { ticket_id, .. }
		| Button::Rate { ticket_id, .. } => *ticket_id,
		_ => return older()
	};
	let Some(ticket) = tickets::by_id(&state.database, ticket_id).await? else {
		return older();
	};
	if !in_play(&ticket, contact.id, body.slot) {
		return older();
	}
	if let Some(updated) = language::apply_interaction_locale(
		&state.database,
		ticket.id,
		body.locale.as_deref()
	)
	.await?
	{
		state
			.support_runtime
			.staff_events()
			.ticket_updated(&updated);
	}
	let txn = state.database.begin().await?;
	if contacts::lock(&txn, contact.id).await?.is_none() {
		return older();
	}
	let Some(ticket) = SupportTickets::find_by_id(ticket.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.filter(|ticket| in_play(ticket, contact.id, body.slot))
	else {
		return older();
	};

	match button {
		Button::Category { category, .. } => {
			if !settings.has_category(&category) {
				return older();
			}
			let previous = ticket.category.clone();
			let mut active: support_tickets::ActiveModel = ticket.into();
			active.category = Set(Some(category.clone()));
			active.updated_at = Set(Utc::now().fixed_offset());
			let ticket = active.update(&txn).await?;
			events::write(
				&txn,
				ticket.id,
				user.as_ref().map(|user| user.id),
				"category",
				json!({ "from": previous, "to": category, "by": "contact" })
			)
			.await?;
			let unowned = ticket.assignment.is_none();
			let ticket =
				assign::on_category_pick(&txn, &all.support_agent, ticket).await?;
			let bannered =
				incidents::offer_banner(&txn, cipher, &contact, &ticket, None).await?;
			txn.commit().await?;
			if bannered {
				state.support_runtime.stream().wake();
			}
			state.support_runtime.staff_events().ticket_updated(&ticket);
			if ticket.assignment == Some(SupportAssignment::Agent) {
				if unowned {
					state
						.support_runtime
						.agent_events()
						.wake(&ticket, "category_pick");
				} else {
					fanout::release_if_off(&state, ticket.id).await;
				}
			}
			rules::spawn_for_first_message(&state, ticket.id);
			if let Some(user) = &user {
				announce_ticket(&state, user, &ticket).await;
			}
			let mut rows =
				discord::category_components(settings, ticket.id, Some(&category));
			if contact.user_id.is_none() {
				rows.push(discord::link_row(&body.discord_user_id));
			}
			Ok(Json(InteractionResult {
				reply: Some(BotReply {
					content: None,
					components: Some(Value::Array(rows)),
					update: true,
					followup: Some(copy::category_picked(copy::category_label(&category))),
					..Default::default()
				})
			}))
		}
		Button::Solved { self_resolved, .. } => {
			if !realtime::status_unsolved(ticket.status) {
				return Ok(Json(InteractionResult::default()));
			}
			let solved = solve_check::press(
				&txn,
				cipher,
				&all,
				&contact,
				ticket,
				user.as_ref().map(|user| user.id),
				Choice::of(self_resolved)
			)
			.await?;
			txn.commit().await?;
			announce_solved(&state, user.as_ref(), &solved).await;
			Ok(Json(InteractionResult::default()))
		}
		Button::Rate { up, .. } => {
			if ticket.status != SupportTicketStatus::Resolved {
				return older();
			}
			let rating: i16 = if up { 1 } else { -1 };
			let mut active: support_tickets::ActiveModel = ticket.clone().into();
			active.rating = Set(Some(rating));
			let rated = active.update(&txn).await?;
			events::write(
				&txn,
				ticket.id,
				user.as_ref().map(|user| user.id),
				"rating",
				json!({ "rating": rating })
			)
			.await?;
			txn.commit().await?;
			state.support_runtime.staff_events().ticket_updated(&rated);
			Ok(Json(InteractionResult {
				reply: Some(BotReply::text(copy::RATING_THANKS))
			}))
		}
		Button::Link { .. }
		| Button::Same { .. }
		| Button::New { .. }
		| Button::Incident { .. }
		| Button::TestBuild { .. } => older()
	}
}

async fn owner_user(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> SupportResult<Option<user::Model>> {
	let Some(contact) = contacts::by_id(db, ticket.contact_id).await? else {
		return Ok(None);
	};
	Ok(match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	})
}

async fn contact_message(
	db: &impl ConnectionTrait,
	discord_message_id: &str
) -> SupportResult<Option<support_messages::Model>> {
	Ok(SupportMessages::find()
		.filter(support_messages::Column::DiscordMessageId.eq(discord_message_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.one(db)
		.await?)
}

async fn edit(
	State(state): State<ApiState>,
	_token: BridgeToken,
	Json(body): Json<DiscordEdit>
) -> SupportResult<StatusCode> {
	check_slot(body.slot)?;
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	if body.content.chars().count() > settings.support.limits.max_message_chars {
		return Err(SupportError::unprocessable(
			"too_long",
			copy::too_long(settings.support.limits.max_message_chars)
		));
	}
	let txn = state.database.begin().await?;
	let mut found = contact_message(&txn, &body.discord_message_id).await?;
	if found.is_none() {
		let queued = SupportQueuedMessages::update_many()
			.col_expr(
				support_queued_messages::Column::Content,
				Expr::value(cipher.encrypt(&body.content))
			)
			.col_expr(
				support_queued_messages::Column::EditedAt,
				Expr::value(Utc::now().fixed_offset())
			)
			.filter(
				support_queued_messages::Column::DiscordMessageId
					.eq(body.discord_message_id.as_str())
			)
			.filter(support_queued_messages::Column::DeletedAt.is_null())
			.exec(&txn)
			.await?;
		if queued.rows_affected > 0 {
			txn.commit().await?;
			return Ok(StatusCode::NO_CONTENT);
		}
		found = contact_message(&txn, &body.discord_message_id).await?;
	}
	let message = found.ok_or(SupportError::NotFound)?;
	let previous = message.content.clone();
	let ticket_id = message.ticket_id;
	let mut active: support_messages::ActiveModel = message.into();
	active.content = Set(cipher.encrypt(&body.content));
	active.edited_at = Set(Some(Utc::now().fixed_offset()));
	let updated = active.update(&txn).await?;
	events::write(
		&txn,
		ticket_id,
		updated.author_user_id,
		"edit",
		json!({ "message_id": updated.id, "previous": previous })
	)
	.await?;
	let ticket = tickets::by_id(&txn, ticket_id).await?;
	txn.commit().await?;
	if let Some(ticket) = &ticket {
		state
			.support_runtime
			.staff_events()
			.message(ticket, &updated);
	}
	if let Some(ticket) = ticket
		&& !updated.awaiting_choice
		&& let Some(user) = owner_user(&state.database, &ticket).await?
	{
		realtime::to_player(&state, user.minecraft_uuid, || {
			ClientBoundPacket::SupportMessageUpdated {
				ticket_id,
				message_id: updated.id,
				content: Some(body.content.clone()),
				deleted: false
			}
		})
		.await;
	}
	Ok(StatusCode::NO_CONTENT)
}

async fn delete(
	State(state): State<ApiState>,
	_token: BridgeToken,
	Json(body): Json<DiscordDelete>
) -> SupportResult<StatusCode> {
	check_slot(body.slot)?;
	let now = Utc::now().fixed_offset();
	let txn = state.database.begin().await?;
	let mut found = contact_message(&txn, &body.discord_message_id).await?;
	if found.is_none() {
		let queued = SupportQueuedMessages::update_many()
			.col_expr(support_queued_messages::Column::DeletedAt, Expr::value(now))
			.filter(
				support_queued_messages::Column::DiscordMessageId
					.eq(body.discord_message_id.as_str())
			)
			.exec(&txn)
			.await?;
		if queued.rows_affected > 0 {
			txn.commit().await?;
			return Ok(StatusCode::NO_CONTENT);
		}
		found = contact_message(&txn, &body.discord_message_id).await?;
	}
	let message = found.ok_or(SupportError::NotFound)?;
	let ticket_id = message.ticket_id;
	let mut active: support_messages::ActiveModel = message.into();
	active.deleted_at = Set(Some(now));
	let updated = active.update(&txn).await?;
	SupportAttachments::update_many()
		.col_expr(support_attachments::Column::GoneAt, Expr::value(now))
		.filter(support_attachments::Column::MessageId.eq(updated.id))
		.filter(
			support_attachments::Column::Storage.eq(SupportAttachmentStorage::DiscordRef)
		)
		.filter(support_attachments::Column::GoneAt.is_null())
		.exec(&txn)
		.await?;
	events::write(
		&txn,
		ticket_id,
		updated.author_user_id,
		"delete",
		json!({ "message_id": updated.id, "by": "contact" })
	)
	.await?;
	let ticket = tickets::by_id(&txn, ticket_id).await?;
	txn.commit().await?;
	if let Some(ticket) = &ticket {
		state
			.support_runtime
			.staff_events()
			.message(ticket, &updated);
	}
	if let Some(ticket) = ticket
		&& !updated.awaiting_choice
		&& let Some(user) = owner_user(&state.database, &ticket).await?
	{
		realtime::to_player(&state, user.minecraft_uuid, || {
			ClientBoundPacket::SupportMessageUpdated {
				ticket_id,
				message_id: updated.id,
				content: None,
				deleted: true
			}
		})
		.await;
	}
	Ok(StatusCode::NO_CONTENT)
}

const OPEN_CHANNELS: &str = "SELECT c.discord_user_id AS discord_user_id,
	c.discord_dm_channels ->> $1 AS dm_channel_id,
	(SELECT m.discord_message_id FROM support_messages m
		JOIN support_tickets t2 ON t2.id = m.ticket_id
		WHERE t2.contact_id = c.id AND m.discord_slot = $2
		AND m.author_kind = 'contact' AND m.channel = 'discord'
		AND m.discord_message_id IS NOT NULL
		ORDER BY m.created_at DESC, m.id DESC LIMIT 1) AS last_discord_message_id
	FROM support_contacts c
	WHERE c.discord_user_id IS NOT NULL
	AND c.discord_dm_channels ->> $1 IS NOT NULL
	AND EXISTS (
		SELECT 1 FROM support_tickets t
		WHERE t.contact_id = c.id AND t.slot = $2 AND t.status <> 'closed'
	)";

async fn open_channels(
	State(state): State<ApiState>,
	_token: BridgeToken,
	Query(query): Query<SlotQuery>
) -> SupportResult<Json<Vec<OpenChannel>>> {
	check_slot(query.slot)?;
	let rows = OpenChannel::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		OPEN_CHANNELS,
		[query.slot.to_string().into(), query.slot.into()]
	))
	.all(&state.database)
	.await?;
	Ok(Json(rows))
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{Button, parse_button};
	use crate::api::support::discord::{
		category_id,
		category_select_id,
		rating_id,
		solved_id
	};

	#[test]
	fn button_ids_round_trip() {
		let ticket = Uuid::now_v7();
		assert!(matches!(
			parse_button(&category_id(ticket, "crash"), &[]),
			Some(Button::Category { ticket_id, category }) if ticket_id == ticket && category == "crash"
		));
		assert!(matches!(
			parse_button(&rating_id(ticket, false), &[]),
			Some(Button::Rate { up: false, .. })
		));
		assert!(matches!(
			parse_button(&solved_id(ticket, true), &[]),
			Some(Button::Solved { ticket_id, self_resolved: true }) if ticket_id == ticket
		));
		assert!(matches!(
			parse_button(&solved_id(ticket, false), &[]),
			Some(Button::Solved {
				self_resolved: false,
				..
			})
		));
		assert!(parse_button(&format!("solved:{}:maybe", ticket.simple()), &[]).is_none());
		assert!(matches!(
			parse_button("link:123", &[]),
			Some(Button::Link { .. })
		));
		assert!(parse_button("cat:not-a-uuid:crash", &[]).is_none());
		assert!(parse_button("whatever", &[]).is_none());
		assert!(matches!(
			parse_button(&category_select_id(ticket), &["bug".to_owned()]),
			Some(Button::Category { ticket_id, category }) if ticket_id == ticket && category == "bug"
		));
		assert!(parse_button(&category_select_id(ticket), &[]).is_none());
	}
}
