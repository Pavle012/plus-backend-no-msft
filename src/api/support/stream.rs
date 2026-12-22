use std::{
	collections::{HashMap, HashSet},
	sync::{
		Mutex,
		atomic::{AtomicU64, Ordering}
	},
	time::Duration
};

use axum::{
	body::Bytes,
	extract::{
		State,
		WebSocketUpgrade,
		ws::{Message, WebSocket}
	},
	response::Response
};
use chrono::{DateTime, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentKind,
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportDeliveryKind,
		SupportDeliveryStatus,
		SupportTicketStatus
	},
	support_attachments,
	support_deliveries,
	support_messages,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveEnum,
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DatabaseTransaction,
	DbBackend,
	DbErr,
	EntityTrait,
	PaginatorTrait,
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
use tokio::{
	sync::{Notify, RwLock, broadcast, oneshot},
	time::{Instant, timeout}
};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			attachments,
			bridge::BridgeToken,
			cards::{self, CARD, COMPONENTS_V2, Card, SUPPRESS_EMBEDS},
			choices,
			contacts,
			copy,
			deliveries,
			discord::{self, Fetched, Say},
			encrypted::open_delivery_components,
			events,
			feed,
			panel,
			rules,
			staff::replies::MESSAGE_DELETED,
			switcher
		}
	},
	utils::encryption::MessageCipher
};

const POLL: Duration = Duration::from_secs(1);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(20);
const MAX_UNANSWERED: u32 = 3;
const FILE_LINK_SECS: u32 = 15 * 60;
const BATCH: u64 = 100;
const MAX_ATTEMPTS: i32 = 10;
const MAX_BACKOFF_SECS: i64 = 300;
const RETRYABLE: &[&str] = &[
	"rate_limited",
	"transient",
	"bot_unavailable",
	"unknown_message"
];
const UNKNOWN_MESSAGE: &str = "unknown_message";
pub(in crate::api) const FORBIDDEN: &str = "forbidden";
pub(super) const DISCLOSES: &str = "discloses";

#[derive(Debug, Clone, Copy, Default)]
pub(in crate::api) struct Presence {
	pub(in crate::api) connected: bool,
	pub(in crate::api) since: Option<DateTime<Utc>>
}

#[derive(Debug, Clone)]
pub(in crate::api) enum AckOutcome {
	Sent { discord_message_id: Option<String> },
	Failed { error: String }
}

pub(in crate::api) struct StreamHub {
	wake: Notify,
	generation: AtomicU64,
	service: Mutex<Presence>,
	bot: Mutex<Presence>,
	server_info: RwLock<Option<ServerInfo>>,
	ephemeral: broadcast::Sender<Value>,
	waiters: Mutex<HashMap<Uuid, oneshot::Sender<AckOutcome>>>
}

impl StreamHub {
	pub(in crate::api) fn new() -> Self {
		Self {
			wake: Notify::new(),
			generation: AtomicU64::new(0),
			service: Mutex::new(Presence::default()),
			bot: Mutex::new(Presence::default()),
			server_info: RwLock::new(None),
			ephemeral: broadcast::channel(256).0,
			waiters: Mutex::new(HashMap::new())
		}
	}

	pub(in crate::api) fn wake(&self) { self.wake.notify_waiters(); }

	pub(in crate::api) fn service(&self) -> Presence {
		self.service
			.lock()
			.map(|presence| *presence)
			.unwrap_or_default()
	}

	pub(in crate::api) fn bot(&self) -> Presence {
		self.bot.lock().map(|bot| *bot).unwrap_or_default()
	}

	pub(in crate::api) fn connected(&self) -> bool { self.service().connected }

	pub(in crate::api) async fn server_info(&self) -> Option<ServerInfo> {
		self.server_info.read().await.clone()
	}

	pub(in crate::api) fn typing(&self, discord_user_id: &str) {
		let _ = self.ephemeral.send(json!({
			"type": "Typing",
			"delivery_id": Uuid::now_v7(),
			"discord_user_id": discord_user_id,
		}));
	}

	pub(in crate::api) fn typing_stopped(&self, discord_user_id: &str) {
		let _ = self.ephemeral.send(json!({
			"type": "TypingStopped",
			"discord_user_id": discord_user_id,
		}));
	}

	pub(in crate::api) fn pointer_config_changed(&self) {
		let _ = self
			.ephemeral
			.send(json!({ "type": "PointerConfigChanged" }));
	}

	pub(in crate::api) fn expect_ack(&self, delivery_id: Uuid) -> AckWaiter<'_> {
		let (sender, receiver) = oneshot::channel();
		if let Ok(mut waiters) = self.waiters.lock() {
			waiters.insert(delivery_id, sender);
		}
		AckWaiter {
			hub: self,
			delivery_id,
			receiver
		}
	}

	fn complete(&self, delivery_id: Uuid, outcome: AckOutcome) {
		let sender = self
			.waiters
			.lock()
			.ok()
			.and_then(|mut waiters| waiters.remove(&delivery_id));
		if let Some(sender) = sender {
			let _ = sender.send(outcome);
		}
	}

	fn set_service(&self, connected: bool) {
		if let Ok(mut presence) = self.service.lock() {
			*presence = Presence {
				connected,
				since: Some(Utc::now())
			};
		}
	}

	fn set_bot(&self, connected: bool) {
		if let Ok(mut presence) = self.bot.lock()
			&& (presence.connected != connected || presence.since.is_none())
		{
			*presence = Presence {
				connected,
				since: Some(Utc::now())
			};
		}
	}
}

pub(in crate::api) struct AckWaiter<'a> {
	hub: &'a StreamHub,
	delivery_id: Uuid,
	receiver: oneshot::Receiver<AckOutcome>
}

impl AckWaiter<'_> {
	pub(in crate::api) async fn wait(mut self, timeout: Duration) -> Option<AckOutcome> {
		self.hub.wake();
		tokio::time::timeout(timeout, &mut self.receiver)
			.await
			.ok()
			.and_then(Result::ok)
	}
}

impl Drop for AckWaiter<'_> {
	fn drop(&mut self) {
		if let Ok(mut waiters) = self.hub.waiters.lock() {
			waiters.remove(&self.delivery_id);
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(in crate::api) struct ServerChannel {
	pub(in crate::api) id: String,
	#[serde(default)]
	pub(in crate::api) name: String,
	#[serde(default)]
	pub(in crate::api) kind: String,
	#[serde(default)]
	pub(in crate::api) parent_id: Option<String>,
	#[serde(default)]
	pub(in crate::api) everyone_can_view: bool
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(in crate::api) struct ServerRole {
	pub(in crate::api) id: String,
	#[serde(default)]
	pub(in crate::api) name: String
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct ServerInfo {
	pub(in crate::api) channels: Vec<ServerChannel>,
	pub(in crate::api) roles: Vec<ServerRole>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(in crate::api) guild_id: Option<String>,
	pub(in crate::api) at: DateTime<Utc>
}

impl ServerInfo {
	pub(in crate::api) fn channel(&self, id: &str) -> Option<&ServerChannel> {
		self.channels.iter().find(|channel| channel.id == id)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "type")]
#[schemars(rename = "SupportBridgeEvent")]
pub(in crate::api) enum ServiceEvent {
	BotStatus {
		connected: bool
	},
	ServerInfo {
		channels: Vec<ServerChannel>,
		roles: Vec<ServerRole>,
		#[serde(default)]
		guild_id: Option<String>
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RefreshedAttachment {
	discord_attachment_id: String,
	url: String
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(rename = "SupportBridgeAck")]
pub(in crate::api) struct Ack {
	delivery_id: Uuid,
	#[serde(default)]
	discord_message_id: Option<String>,
	#[serde(default)]
	error: Option<String>,
	#[serde(default)]
	attachments: Option<Vec<RefreshedAttachment>>
}

#[derive(Debug, Serialize)]
struct StreamItem {
	#[serde(rename = "type")]
	kind: &'static str,
	#[serde(flatten)]
	body: Value
}

pub(super) async fn stream(
	State(state): State<ApiState>,
	_token: BridgeToken,
	ws: WebSocketUpgrade
) -> Response {
	ws.max_message_size(1024 * 1024)
		.on_upgrade(async move |socket| serve(state, socket).await)
}

async fn write(socket: &mut WebSocket, message: Message) -> bool {
	timeout(WRITE_TIMEOUT, socket.send(message))
		.await
		.is_ok_and(|sent| sent.is_ok())
}

async fn serve(state: ApiState, mut socket: WebSocket) {
	let hub = state.support_runtime.stream();
	let generation = hub.generation.fetch_add(1, Ordering::SeqCst) + 1;
	hub.set_service(true);
	let mut ephemeral = hub.ephemeral.subscribe();
	let mut in_flight = HashSet::new();
	let mut last_ping = Instant::now();
	let mut unanswered = 0;
	loop {
		if hub.generation.load(Ordering::SeqCst) != generation {
			break;
		}
		if last_ping.elapsed() >= PING_EVERY {
			if unanswered >= MAX_UNANSWERED
				|| !write(&mut socket, Message::Ping(Bytes::new())).await
			{
				break;
			}
			unanswered += 1;
			last_ping = Instant::now();
		}
		match send_due(&state, &mut socket, &mut in_flight).await {
			Ok(()) => {}
			Err(SendError::Socket) => break,
			Err(SendError::Support(error)) => {
				tracing::warn!(error = %error, "couldn't read support deliveries");
			}
		}
		let wake = hub.wake.notified();
		tokio::select! {
			() = wake => {}
			() = tokio::time::sleep(POLL) => {}
			message = socket.recv() => {
				let Some(Ok(message)) = message else { break };
				unanswered = 0;
				let text = match message {
					Message::Text(text) => text.to_string(),
					Message::Close(_) => break,
					_ => continue,
				};
				if let Err(error) = handle_text(&state, &text, &mut in_flight).await {
					tracing::warn!(error = %error, "couldn't handle a support stream message");
				}
			}
			item = ephemeral.recv() => {
				if let Ok(item) = item
					&& !write(&mut socket, Message::Text(item.to_string().into())).await
				{
					break;
				}
			}
		}
	}
	if hub.generation.load(Ordering::SeqCst) == generation {
		hub.set_service(false);
	}
}

enum SendError {
	Socket,
	Support(SupportError)
}

impl<E: Into<SupportError>> From<E> for SendError {
	fn from(error: E) -> Self { Self::Support(error.into()) }
}

const DUE: &str = "SELECT d.id, d.discord_user_id, d.kind::text AS kind, \
                   d.payload,
	d.message_id, d.ticket_id, d.status::text AS status, d.attempts, d.last_error,
	d.next_attempt_at, d.created_at, d.acked_at
	FROM support_deliveries d
	WHERE d.status = 'pending' AND d.next_attempt_at <= now()
	AND NOT (d.id = ANY($2::uuid[]))
	AND NOT EXISTS (
		SELECT 1 FROM support_deliveries o
		WHERE o.status = 'pending'
		AND o.discord_user_id = d.discord_user_id
		AND (o.created_at, o.id) < (d.created_at, d.id)
	)
	ORDER BY d.created_at, d.id
	LIMIT $1";

async fn send_due(
	state: &ApiState,
	socket: &mut WebSocket,
	in_flight: &mut HashSet<Uuid>
) -> Result<(), SendError> {
	let rows = SupportDeliveries::find()
		.from_raw_sql(Statement::from_sql_and_values(DbBackend::Postgres, DUE, [
			(BATCH as i64).into(),
			in_flight.iter().copied().collect::<Vec<Uuid>>().into()
		]))
		.all(&state.database)
		.await?;
	let cipher = state.support_runtime.cipher()?;
	for row in rows {
		let item = match build_item(state, cipher, &row).await {
			Ok(item) => item,
			Err(error) => {
				tracing::warn!(delivery_id = %row.id, error = %error, "dropping an unreadable support delivery");
				let txn = state.database.begin().await?;
				fail(state, txn, row, "unreadable").await?;
				continue;
			}
		};
		let text = serde_json::to_string(&item).map_err(|error| {
			SendError::Support(SupportError::internal(error.to_string()))
		})?;
		if !write(socket, Message::Text(text.into())).await {
			return Err(SendError::Socket);
		}
		in_flight.insert(row.id);
	}
	Ok(())
}

async fn card_files(state: &ApiState, card: &mut Card) -> SupportResult<Vec<Value>> {
	if card.files.is_empty() {
		return Ok(Vec::new());
	}
	let ids: Vec<Uuid> = card.files.iter().map(|file| file.id).collect();
	let keys: HashMap<Uuid, String> = SupportAttachments::find()
		.filter(support_attachments::Column::Id.is_in(ids))
		.filter(support_attachments::Column::GoneAt.is_null())
		.all(&state.database)
		.await?
		.into_iter()
		.filter_map(|row| Some((row.id, row.s3_key?)))
		.collect();
	let mut files = Vec::new();
	let mut kept = Vec::new();
	for file in std::mem::take(&mut card.files) {
		let Some(key) = keys.get(&file.id) else {
			continue;
		};
		let url = state
			.s3_bucket
			.presign_get(key, FILE_LINK_SECS, None)
			.await?;
		files.push(json!({ "filename": file.name, "url": url }));
		kept.push(file);
	}
	card.files = kept;
	Ok(files)
}

async fn build_item(
	state: &ApiState,
	cipher: &MessageCipher,
	row: &support_deliveries::Model
) -> SupportResult<StreamItem> {
	let payload = &row.payload;
	let content = || -> SupportResult<String> {
		Ok(match payload.get("content").and_then(Value::as_str) {
			Some(value) => cipher.decrypt(value)?,
			None => String::new()
		})
	};
	let message = |card: &Card, mut body: Value| -> SupportResult<Value> {
		let text = content()?;
		let rows = open_delivery_components(cipher, payload.get("components"))?;
		if card.plain {
			body["content"] = json!(cards::plain(card, &text));
			body["components"] = rows;
			body["flags"] = json!(SUPPRESS_EMBEDS);
		} else {
			body["components"] = cards::render(card, &text, &rows);
			body["flags"] = json!(COMPONENTS_V2);
		}
		Ok(body)
	};
	Ok(match row.kind {
		SupportDeliveryKind::Deliver => {
			let mut card = Card::from_value(payload.get(CARD));
			let files = card_files(state, &mut card).await?;
			StreamItem {
				kind: "DeliverMessage",
				body: message(
					&card,
					json!({
						"delivery_id": row.id,
						"discord_user_id": row.discord_user_id,
						"attachments": payload.get("attachments").cloned().unwrap_or_else(|| json!([])),
						"files": files,
						"reply_to": payload.get("reply_to").cloned().unwrap_or(Value::Null),
					})
				)?
			}
		}
		SupportDeliveryKind::Edit => StreamItem {
			kind: "EditMessage",
			body: message(
				&Card::from_value(payload.get(CARD)),
				json!({
					"delivery_id": row.id,
					"discord_user_id": row.discord_user_id,
					"discord_message_id": payload.get("discord_message_id"),
				})
			)?
		},
		SupportDeliveryKind::Delete => StreamItem {
			kind: "DeleteMessage",
			body: json!({
				"delivery_id": row.id,
				"discord_user_id": row.discord_user_id,
				"discord_message_id": payload.get("discord_message_id"),
			})
		},
		SupportDeliveryKind::Refresh => StreamItem {
			kind: "RefreshAttachment",
			body: json!({
				"delivery_id": row.id,
				"dm_channel_id": payload.get("dm_channel_id"),
				"discord_message_id": payload.get("discord_message_id"),
			})
		},
		SupportDeliveryKind::Panel => StreamItem {
			kind: "PostPanel",
			body: json!({
				"delivery_id": row.id,
				"channel_id": payload.get("channel_id"),
				"embeds": payload.get("embeds").cloned().unwrap_or_else(|| json!([])),
				"components": open_delivery_components(cipher, payload.get("components"))?,
				"replaces": payload.get("replaces").cloned().unwrap_or(Value::Null),
			})
		}
	})
}

async fn handle_text(
	state: &ApiState,
	text: &str,
	in_flight: &mut HashSet<Uuid>
) -> SupportResult<()> {
	let value: Value = serde_json::from_str(text)
		.map_err(|_| SupportError::invalid("the stream message isn't JSON"))?;
	if value.get("type").is_some() {
		let event: ServiceEvent = serde_json::from_value(value)
			.map_err(|_| SupportError::invalid("unknown stream event"))?;
		let hub = state.support_runtime.stream();
		match event {
			ServiceEvent::BotStatus { connected } => hub.set_bot(connected),
			ServiceEvent::ServerInfo {
				channels,
				roles,
				guild_id
			} => {
				*hub.server_info.write().await = Some(ServerInfo {
					channels,
					roles,
					guild_id,
					at: Utc::now()
				});
			}
		}
		return Ok(());
	}
	let ack: Ack = serde_json::from_value(value)
		.map_err(|_| SupportError::invalid("malformed delivery ack"))?;
	in_flight.remove(&ack.delivery_id);
	process_ack(state, ack).await
}

async fn process_ack(state: &ApiState, ack: Ack) -> SupportResult<()> {
	let Some(peek) = SupportDeliveries::find_by_id(ack.delivery_id)
		.one(&state.database)
		.await?
	else {
		return Ok(());
	};
	let txn = state.database.begin().await?;
	if let Some(message_id) = peek.message_id {
		SupportMessages::find_by_id(message_id)
			.lock_exclusive()
			.one(&txn)
			.await?;
	}
	let Some(row) = SupportDeliveries::find_by_id(ack.delivery_id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(());
	};
	if row.status == SupportDeliveryStatus::Failed
		&& row.kind == SupportDeliveryKind::Deliver
		&& row.last_error.as_deref() == Some(MESSAGE_DELETED)
		&& ack.error.is_none()
		&& let Some(discord_message_id) = ack.discord_message_id.as_deref()
	{
		deliveries::enqueue(
			&txn,
			row.discord_user_id.as_deref(),
			SupportDeliveryKind::Delete,
			json!({ "discord_message_id": discord_message_id }),
			row.ticket_id,
			row.message_id
		)
		.await?;
		txn.commit().await?;
		state.support_runtime.stream().wake();
		return Ok(());
	}
	if row.status != SupportDeliveryStatus::Pending {
		return Ok(());
	}
	let hub = state.support_runtime.stream();
	match ack.error {
		None => {
			let id = row.id;
			let discord_message_id = ack.discord_message_id.clone();
			sent(state, txn, row, ack).await?;
			hub.complete(id, AckOutcome::Sent { discord_message_id });
		}
		Some(error) => {
			let id = row.id;
			let retry = RETRYABLE.contains(&error.as_str())
				&& !(matches!(
					row.kind,
					SupportDeliveryKind::Refresh | SupportDeliveryKind::Panel
				) && error == UNKNOWN_MESSAGE)
				&& row.attempts + 1 < MAX_ATTEMPTS;
			if retry {
				let attempts = row.attempts + 1;
				let backoff = (1_i64 << attempts.min(9)).min(MAX_BACKOFF_SECS);
				let mut active: support_deliveries::ActiveModel = row.into();
				active.attempts = Set(attempts);
				active.last_error = Set(Some(error));
				active.next_attempt_at =
					Set((Utc::now() + TimeDelta::seconds(backoff)).fixed_offset());
				active.update(&txn).await?;
				txn.commit().await?;
			} else {
				fail(state, txn, row, &error).await?;
				hub.complete(id, AckOutcome::Failed { error });
			}
		}
	}
	Ok(())
}

async fn sent(
	state: &ApiState,
	txn: DatabaseTransaction,
	row: support_deliveries::Model,
	ack: Ack
) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let now = Utc::now().fixed_offset();
	let payload = row.payload.clone();
	let id = row.id;
	let kind = row.kind;
	let ticket_id = row.ticket_id;
	let message_id = row.message_id;
	let discord_user_id = row.discord_user_id.clone();
	let created_at = row.created_at;
	let posted_panel = match kind {
		SupportDeliveryKind::Panel => ack.discord_message_id.clone(),
		_ => None
	};
	let mut active: support_deliveries::ActiveModel = row.into();
	active.status = Set(SupportDeliveryStatus::Sent);
	active.acked_at = Set(Some(now));
	active.last_error = Set(None);
	if kind == SupportDeliveryKind::Deliver
		&& let Some(discord_message_id) = ack.discord_message_id.as_deref()
	{
		let mut kept = payload.clone();
		kept["discord_message_id"] = json!(discord_message_id);
		active.payload = Set(kept);
	}
	let stored = active.update(&txn).await?;

	let mut retry_intake = None;
	let mut follow_up = false;
	match kind {
		SupportDeliveryKind::Deliver => {
			if let Some(discord_user_id) = discord_user_id.as_deref() {
				panel::clear_greeting_after(&txn, discord_user_id, id, created_at).await?;
			}
			if let Some(ticket_id) = ticket_id {
				let disclosed =
					payload.get("welcome_mode").and_then(Value::as_str) == Some("send")
						|| payload.get(DISCLOSES).and_then(Value::as_bool) == Some(true);
				SupportTickets::update_many()
					.col_expr(
						support_tickets::Column::UnreachableAt,
						Expr::value(Option::<DateTime<Utc>>::None)
					)
					.filter(support_tickets::Column::Id.eq(ticket_id))
					.exec(&txn)
					.await?;
				if disclosed {
					SupportTickets::update_many()
						.col_expr(support_tickets::Column::AiDisclosed, Expr::value(true))
						.filter(support_tickets::Column::Id.eq(ticket_id))
						.exec(&txn)
						.await?;
				}
			}
			if let (Some(choice_id), Some(discord_message_id)) = (
				payload
					.get("choice_id")
					.and_then(Value::as_str)
					.and_then(|id| Uuid::parse_str(id).ok()),
				ack.discord_message_id.as_deref()
			) {
				choices::set_prompt(&txn, choice_id, discord_message_id).await?;
			}
			if let (Some(message_id), Some(discord_message_id)) =
				(message_id, ack.discord_message_id.as_deref())
			{
				let taken = SupportMessages::find()
					.filter(
						support_messages::Column::DiscordMessageId.eq(discord_message_id)
					)
					.count(&txn)
					.await?;
				if taken == 0 {
					SupportMessages::update_many()
						.col_expr(
							support_messages::Column::DiscordMessageId,
							Expr::value(discord_message_id)
						)
						.filter(support_messages::Column::Id.eq(message_id))
						.filter(support_messages::Column::DiscordMessageId.is_null())
						.exec(&txn)
						.await?;
				}
				let edited = SupportMessages::find_by_id(message_id)
					.filter(support_messages::Column::DeletedAt.is_null())
					.one(&txn)
					.await?
					.and_then(|message| message.edited_at)
					.is_some_and(|edited_at| edited_at > created_at);
				if edited
					&& let Some(content) =
						stored.payload.get("content").and_then(Value::as_str)
				{
					deliveries::enqueue(
						&txn,
						discord_user_id.as_deref(),
						SupportDeliveryKind::Edit,
						json!({
							"discord_message_id": discord_message_id,
							"content": content,
							"components": stored
								.payload
								.get("components")
								.cloned()
								.unwrap_or_else(|| json!([])),
							"card": stored.payload.get(CARD).cloned().unwrap_or(Value::Null),
						}),
						ticket_id,
						Some(message_id)
					)
					.await?;
					follow_up = true;
				}
			}
			if let (Some(ticket_id), Some(message_id)) = (ticket_id, message_id) {
				let next_piece = SupportDeliveries::find()
					.filter(support_deliveries::Column::MessageId.eq(message_id))
					.filter(
						support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver)
					)
					.filter(
						support_deliveries::Column::Status
							.eq(SupportDeliveryStatus::Pending)
					)
					.order_by_asc(support_deliveries::Column::CreatedAt)
					.order_by_asc(support_deliveries::Column::Id)
					.one(&txn)
					.await?;
				let complete = next_piece.is_none();
				if let Some(next) = next_piece {
					discord::pace_line(&txn, cipher, next).await?;
				}
				let latest_reply = SupportMessages::find()
					.filter(support_messages::Column::TicketId.eq(ticket_id))
					.filter(support_messages::Column::Internal.eq(false))
					.filter(support_messages::Column::DeletedAt.is_null())
					.filter(support_messages::Column::AuthorKind.is_in([
						SupportAuthorKind::Staff,
						SupportAuthorKind::Agent,
						SupportAuthorKind::Auto
					]))
					.order_by_desc(support_messages::Column::Id)
					.one(&txn)
					.await?;
				if complete && latest_reply.is_some_and(|reply| reply.id == message_id) {
					SupportTickets::update_many()
						.col_expr(support_tickets::Column::PendingSince, Expr::value(now))
						.filter(support_tickets::Column::Id.eq(ticket_id))
						.filter(
							support_tickets::Column::Status
								.eq(SupportTicketStatus::Pending)
						)
						.filter(support_tickets::Column::PendingSince.is_null())
						.exec(&txn)
						.await?;
				}
			}
		}
		SupportDeliveryKind::Refresh => {
			let channel_message =
				payload.get("discord_message_id").and_then(Value::as_str);
			for refreshed in ack.attachments.unwrap_or_default() {
				let mut update = SupportAttachments::update_many()
					.col_expr(
						support_attachments::Column::DiscordUrl,
						Expr::value(cipher.encrypt(&refreshed.url))
					)
					.col_expr(
						support_attachments::Column::DiscordUrlExpiresAt,
						Expr::value(
							discord::url_expires_at(&refreshed.url)
								.map(|at| at.fixed_offset())
						)
					)
					.filter(
						support_attachments::Column::DiscordAttachmentId
							.eq(refreshed.discord_attachment_id)
					);
				if let Some(channel_message) = channel_message {
					update = update.filter(
						support_attachments::Column::DiscordMessageId.eq(channel_message)
					);
				}
				update.exec(&txn).await?;
			}
			retry_intake = payload
				.get("intake")
				.and_then(Value::as_str)
				.and_then(|id| Uuid::parse_str(id).ok());
		}
		SupportDeliveryKind::Edit
		| SupportDeliveryKind::Delete
		| SupportDeliveryKind::Panel => {}
	}
	if kind == SupportDeliveryKind::Deliver
		&& payload.get(switcher::SWITCHER).is_none()
		&& let Some(ticket_id) = ticket_id
	{
		let welcome = payload.get("welcome_mode").is_some();
		follow_up |= switcher::after_delivery(&txn, cipher, ticket_id, welcome).await?;
	}
	txn.commit().await?;
	if follow_up {
		state.support_runtime.stream().wake();
	}
	if let Some(posted) = posted_panel {
		panel::record_post(state, &payload, &posted).await;
	}
	if let (Some(attachment_id), Some(discord_user_id)) = (retry_intake, discord_user_id)
	{
		let state = state.clone();
		tokio::spawn(async move {
			if let Err(error) =
				finish_intake(&state, attachment_id, &discord_user_id).await
			{
				tracing::warn!(error = %error, "couldn't finish a Discord attachment intake");
				let given_up = match state.support_runtime.cipher() {
					Ok(cipher) =>
						give_up_intake(
							&state.database,
							cipher,
							attachment_id,
							Some(&discord_user_id)
						)
						.await,
					Err(error) => Err(error)
				};
				match given_up {
					Ok(()) => state.support_runtime.stream().wake(),
					Err(error) => {
						tracing::warn!(error = %error, "couldn't mark a Discord attachment as gone");
					}
				}
			}
		});
	}
	Ok(())
}

async fn fail(
	state: &ApiState,
	txn: DatabaseTransaction,
	row: support_deliveries::Model,
	error: &str
) -> SupportResult<()> {
	let now = Utc::now();
	let payload = row.payload.clone();
	let kind = row.kind;
	let ticket_id = row.ticket_id;
	let discord_user_id = row.discord_user_id.clone();
	let mut active: support_deliveries::ActiveModel = row.clone().into();
	active.status = Set(SupportDeliveryStatus::Failed);
	active.acked_at = Set(Some(now.fixed_offset()));
	active.last_error = Set(Some(error.to_owned()));
	active.update(&txn).await?;
	let cipher = state.support_runtime.cipher()?;

	match kind {
		SupportDeliveryKind::Deliver => {
			if let Some(discord_user_id) = discord_user_id.as_deref() {
				panel::clear_greeting_of(&txn, discord_user_id, row.id).await?;
			}
			if let Some(message_id) = row.message_id {
				fail_pending_pieces(&txn, message_id, error).await?;
			}
			if let Some(ticket) = match ticket_id {
				Some(id) => SupportTickets::find_by_id(id).one(&txn).await?,
				None => None
			} {
				events::write(
					&txn,
					ticket.id,
					None,
					"delivery_failed",
					json!({ "delivery_id": row.id, "error": error, "line": copy::COULDNT_DELIVER }),
				)
				.await?;
				let contact = contacts::by_id(&txn, ticket.contact_id).await?;
				if contact
					.as_ref()
					.is_some_and(|contact| contact.user_id.is_none())
				{
					SupportTickets::update_many()
						.col_expr(
							support_tickets::Column::UnreachableAt,
							Expr::value(now.fixed_offset())
						)
						.filter(support_tickets::Column::Id.eq(ticket.id))
						.exec(&txn)
						.await?;
				}
			}
		}
		SupportDeliveryKind::Refresh => {
			let channel_message =
				payload.get("discord_message_id").and_then(Value::as_str);
			let intake = payload
				.get("intake")
				.and_then(Value::as_str)
				.and_then(|id| Uuid::parse_str(id).ok());
			if let Some(intake) = intake {
				give_up_intake(&txn, cipher, intake, discord_user_id.as_deref()).await?;
			}
			if error == UNKNOWN_MESSAGE
				&& let Some(channel_message) = channel_message
			{
				SupportAttachments::update_many()
					.col_expr(
						support_attachments::Column::GoneAt,
						Expr::value(now.fixed_offset())
					)
					.filter(
						support_attachments::Column::DiscordMessageId.eq(channel_message)
					)
					.filter(
						support_attachments::Column::Storage
							.eq(SupportAttachmentStorage::DiscordRef)
					)
					.filter(support_attachments::Column::GoneAt.is_null())
					.exec(&txn)
					.await?;
			}
		}
		SupportDeliveryKind::Edit | SupportDeliveryKind::Delete => {
			if let Some(ticket_id) = ticket_id {
				events::write(
					&txn,
					ticket_id,
					None,
					"discord_update_failed",
					json!({ "delivery_id": row.id, "error": error, "message_id": row.message_id })
				)
				.await?;
			}
		}
		SupportDeliveryKind::Panel => {}
	}
	txn.commit().await?;
	if let Some(ticket_id) = ticket_id
		&& let Some(ticket) = SupportTickets::find_by_id(ticket_id)
			.one(&state.database)
			.await?
	{
		state.support_runtime.staff_events().ticket_updated(&ticket);
		if kind == SupportDeliveryKind::Deliver {
			feed::delivery_failed(state, &ticket).await;
		}
	}
	Ok(())
}

/// A message is missed as a whole: the pieces after a failed one don't go out,
/// the ticket gets one failure event and the resend covers every piece.
pub(super) async fn fail_pending_pieces(
	db: &impl ConnectionTrait,
	message_id: i64,
	error: &str
) -> Result<(), DbErr> {
	SupportDeliveries::update_many()
		.col_expr(
			support_deliveries::Column::Status,
			SupportDeliveryStatus::Failed.as_enum()
		)
		.col_expr(
			support_deliveries::Column::AckedAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.col_expr(support_deliveries::Column::LastError, Expr::value(error))
		.filter(support_deliveries::Column::MessageId.eq(message_id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(support_deliveries::Column::Status.eq(SupportDeliveryStatus::Pending))
		.exec(db)
		.await?;
	Ok(())
}

async fn give_up_intake(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	attachment_id: Uuid,
	discord_user_id: Option<&str>
) -> SupportResult<()> {
	let Some(attachment) = SupportAttachments::find_by_id(attachment_id)
		.one(db)
		.await?
	else {
		return Ok(());
	};
	if attachment.gone_at.is_some() || attachment.s3_key.is_some() {
		return Ok(());
	}
	let file_name = attachment.file_name.clone();
	let mut active: support_attachments::ActiveModel = attachment.into();
	active.gone_at = Set(Some(Utc::now().fixed_offset()));
	active.update(db).await?;
	if let Some(discord_user_id) = discord_user_id {
		discord::say(
			db,
			cipher,
			discord_user_id,
			Say::text(None, &copy::intake_failed(&file_name))
		)
		.await?;
	}
	Ok(())
}

async fn finish_intake(
	state: &ApiState,
	attachment_id: Uuid,
	discord_user_id: &str
) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let Some(attachment) = SupportAttachments::find_by_id(attachment_id)
		.one(&state.database)
		.await?
	else {
		return Ok(());
	};
	if attachment.gone_at.is_some()
		|| attachment.s3_key.is_some()
		|| attachment.storage != SupportAttachmentStorage::Stored
	{
		return Ok(());
	}
	let Some(url) = cipher.decrypt_opt(attachment.discord_url.as_deref())? else {
		return give_up_intake(
			&state.database,
			cipher,
			attachment_id,
			Some(discord_user_id)
		)
		.await;
	};
	let file = discord::InboundAttachment {
		id: attachment.discord_attachment_id.clone().unwrap_or_default(),
		url: url.clone(),
		file_name: attachment.file_name.clone(),
		size: attachment.size_bytes.max(0) as u64,
		content_type: Some(attachment.content_type.clone())
	};
	let fetched = match discord::download(
		state.support_runtime.discord_fetch(),
		&url,
		attachments::max_file_bytes(&attachment.file_name, &settings.support.limits)
	)
	.await
	{
		Ok(bytes) => discord::prepare_download(file, bytes, &settings.support).await,
		Err(discord::FetchError::TooBig) => Fetched::Reference(file),
		Err(_) => {
			return give_up_intake(
				&state.database,
				cipher,
				attachment_id,
				Some(discord_user_id)
			)
			.await;
		}
	};
	let Some(message) = SupportMessages::find_by_id(attachment.message_id)
		.one(&state.database)
		.await?
	else {
		return Ok(());
	};
	let file_name = attachment.file_name.clone();
	let placeholder_bytes = if attachment.created_at > Utc::now() - TimeDelta::days(1) {
		attachment.size_bytes.max(0) as u64
	} else {
		0
	};
	let stored_log = matches!(&fetched, Fetched::Stored {
		kind: SupportAttachmentKind::Log | SupportAttachmentKind::CrashReport,
		..
	});
	let mut active: support_attachments::ActiveModel = attachment.into();
	match fetched {
		Fetched::Stored { prepared, kind, .. } => {
			let size = prepared.bytes.len() as u64;
			let used = attachments::used_today(&state.database, &message)
				.await?
				.saturating_sub(placeholder_bytes);
			let daily =
				attachments::daily_cap(&file_name, settings.support.limits.daily_ticket_bytes);
			if used + size > daily {
				active.gone_at = Set(Some(Utc::now().fixed_offset()));
				active.update(&state.database).await?;
				let retry_at = attachments::daily_frees_at(
					&state.database,
					message.ticket_id,
					size,
					daily,
					Some(attachment_id)
				)
				.await?;
				let note = copy::daily_bytes(
					daily,
					&file_name,
					&copy::discord_time(retry_at)
				);
				discord::say(
					&state.database,
					cipher,
					discord_user_id,
					Say::text(None, &note)
				)
				.await?;
				return Ok(());
			}
			let key = attachments::stored_key(message.ticket_id, attachment_id);
			state
				.s3_bucket
				.put_object_with_content_type(
					&key,
					&prepared.bytes,
					&prepared.content_type
				)
				.await?;
			active.s3_key = Set(Some(key));
			active.kind = Set(kind);
			active.content_type = Set(prepared.content_type);
			active.size_bytes = Set(size as i64);
			active.redacted = Set(prepared.redacted);
			active.discord_url = Set(None);
			active.discord_url_expires_at = Set(None);
		}
		Fetched::Reference(_) => {
			active.storage = Set(SupportAttachmentStorage::DiscordRef);
		}
		Fetched::WrongType(name) | Fetched::TooBig(name) => {
			active.gone_at = Set(Some(Utc::now().fixed_offset()));
			active.update(&state.database).await?;
			discord::say(
				&state.database,
				cipher,
				discord_user_id,
				Say::text(None, &copy::wrong_types(&[name], 0))
			)
			.await?;
			return Ok(());
		}
		Fetched::Failed(_) | Fetched::OverDaily(_) => {
			active.gone_at = Set(Some(Utc::now().fixed_offset()));
		}
	}
	active.update(&state.database).await?;
	if stored_log {
		rules::spawn(state, &message);
	}
	Ok(())
}
