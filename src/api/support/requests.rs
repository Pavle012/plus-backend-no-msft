use std::{slice, sync::LazyLock};

use aide::{
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, post_with}
	},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentKind,
		SupportAuthorKind,
		SupportRequestKind,
		SupportRequestStatus,
		SupportTicketStatus
	},
	support_attachments,
	support_contacts,
	support_events,
	support_messages,
	support_requests,
	support_tickets,
	user
};
use regex::Regex;
use schemars::JsonSchema;
use sea_orm::{
	ActiveEnum,
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			attachments,
			contacts,
			copy,
			discord::{self, Say},
			events,
			intake::{self, ContactMessage, Context, Landing},
			kb::articles_base,
			logs::{LogFile, LogKind, MessageLogs, parse},
			macros::{self, Launcher, Os, Setup},
			messages,
			player::{
				self,
				SupportClient,
				SupportPlayer,
				announce_landed,
				announce_messages
			},
			realtime::{self, SupportPacketMessage, SupportPacketRequest},
			rules::{self, LogRead},
			staff::{
				access::{ManageGate, Need, StaffGate},
				views::{open_json, user_names}
			},
			tickets
		},
		v0::websocket::structs::ClientBoundPacket
	},
	utils::encryption::MessageCipher
};

enum Finished {
	Fulfilled(support_requests::Model),
	WrongFile(Option<support_messages::Model>)
}

pub(in crate::api) const EVENT_KIND: &str = "request";
const WANTED: [SupportRequestStatus; 2] =
	[SupportRequestStatus::Open, SupportRequestStatus::Declined];
const MAX_KINDS: usize = 7;
const LOG_KINDS: [SupportRequestKind; 5] = [
	SupportRequestKind::LatestLog,
	SupportRequestKind::CrashReport,
	SupportRequestKind::HsErr,
	SupportRequestKind::LauncherLog,
	SupportRequestKind::ModList
];

static SPARK_LINK: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"https://spark\.lucko\.me/[A-Za-z0-9]{4,64}\b").ok());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum Requester {
	Staff(i32),
	Agent(Uuid),
	System
}

impl Requester {
	pub(in crate::api) fn from_actor(actor: Option<i32>) -> Self {
		actor.map_or(Self::System, Self::Staff)
	}

	fn actor(self) -> Option<i32> {
		match self {
			Self::Staff(id) => Some(id),
			Self::Agent(_) | Self::System => None
		}
	}

	fn run(self) -> Option<Uuid> {
		match self {
			Self::Agent(run) => Some(run),
			Self::Staff(_) | Self::System => None
		}
	}
}

fn kind_name(kind: SupportRequestKind) -> &'static str {
	match kind {
		SupportRequestKind::LatestLog => "latest_log",
		SupportRequestKind::CrashReport => "crash_report",
		SupportRequestKind::LauncherLog => "launcher_log",
		SupportRequestKind::HsErr => "hs_err",
		SupportRequestKind::SparkProfile => "spark_profile",
		SupportRequestKind::Screenshot => "screenshot",
		SupportRequestKind::ModList => "mod_list"
	}
}

fn spark_link(text: &str) -> Option<String> {
	SPARK_LINK
		.as_ref()
		.and_then(|regex| regex.find(text))
		.map(|found| found.as_str().to_owned())
}

pub(in crate::api) async fn add(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	kinds: &[SupportRequestKind],
	by: Requester,
	reason: &str
) -> Result<Vec<support_requests::Model>, DbErr> {
	let mut added = Vec::new();
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(added);
	}
	let mut seen = Vec::new();
	for kind in kinds {
		if seen.contains(kind) {
			continue;
		}
		seen.push(*kind);
		let existing = SupportRequests::find()
			.filter(support_requests::Column::TicketId.eq(ticket.id))
			.filter(support_requests::Column::Kind.eq(*kind))
			.filter(support_requests::Column::Status.is_in(WANTED))
			.order_by_desc(support_requests::Column::CreatedAt)
			.one(db)
			.await?;
		let (row, action) = match existing {
			Some(row) if row.status == SupportRequestStatus::Open => continue,
			Some(row) => {
				let mut active: support_requests::ActiveModel = row.into();
				active.status = Set(SupportRequestStatus::Open);
				(active.update(db).await?, "reopened")
			}
			None => (
				SupportRequests::insert(support_requests::ActiveModel {
					id: Set(Uuid::now_v7()),
					ticket_id: Set(ticket.id),
					kind: Set(*kind),
					requested_by: Set(by.actor()),
					agent_run_id: Set(by.run()),
					status: Set(SupportRequestStatus::Open),
					created_at: Set(Utc::now().fixed_offset()),
					..Default::default()
				})
				.exec_with_returning(db)
				.await?,
				"added"
			)
		};
		events::write(
			db,
			ticket.id,
			by.actor(),
			EVENT_KIND,
			json!({
				"request_id": row.id,
				"kind": row.kind,
				"action": action,
				"reason": reason,
				"agent_run_id": by.run(),
			})
		)
		.await?;
		added.push(row);
	}
	Ok(added)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct StaffRequest {
	#[serde(flatten)]
	request: SupportPacketRequest,
	requested_by: Option<i32>,
	requested_by_name: Option<String>,
	agent: bool
}

async fn staff_views(
	db: &impl ConnectionTrait,
	rows: &[support_requests::Model]
) -> Result<Vec<StaffRequest>, DbErr> {
	let names = user_names(db, rows.iter().filter_map(|row| row.requested_by)).await?;
	Ok(rows
		.iter()
		.map(|row| StaffRequest {
			request: SupportPacketRequest::from(row),
			requested_by: row.requested_by,
			requested_by_name: row.requested_by.and_then(|id| names.get(&id).cloned()),
			agent: row.agent_run_id.is_some()
		})
		.collect())
}

pub(in crate::api) async fn of_ticket(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Vec<StaffRequest>, DbErr> {
	let rows = SupportRequests::find()
		.filter(support_requests::Column::TicketId.eq(ticket_id))
		.order_by_asc(support_requests::Column::CreatedAt)
		.all(db)
		.await?;
	staff_views(db, &rows).await
}

async fn linked_user(
	db: &impl ConnectionTrait,
	contact: &support_contacts::Model
) -> Result<Option<user::Model>, DbErr> {
	match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await,
		None => Ok(None)
	}
}

fn how_to(kind: SupportRequestKind, linked: bool, in_game: bool) -> Option<&'static str> {
	Some(match kind {
		SupportRequestKind::ModList => copy::REQUEST_MOD_LIST,
		SupportRequestKind::Screenshot => copy::REQUEST_SCREENSHOT,
		SupportRequestKind::SparkProfile if !linked => copy::SPARK_MANUAL,
		SupportRequestKind::SparkProfile if in_game => copy::SPARK_SENT_TO_GAME,
		SupportRequestKind::SparkProfile => copy::SPARK_OPEN_GAME,
		SupportRequestKind::LatestLog
		| SupportRequestKind::CrashReport
		| SupportRequestKind::HsErr
		| SupportRequestKind::LauncherLog => return None
	})
}

fn file_ask(kind: SupportRequestKind) -> Option<&'static str> {
	match kind {
		SupportRequestKind::LatestLog => Some(copy::FILE_LATEST_LOG),
		SupportRequestKind::CrashReport => Some(copy::FILE_CRASH_REPORT),
		SupportRequestKind::HsErr => Some(copy::FILE_HS_ERR),
		SupportRequestKind::LauncherLog => Some(copy::FILE_LAUNCHER_LOG),
		_ => None
	}
}

fn os_index(os: Os) -> usize {
	match os {
		Os::Windows => 0,
		Os::Macos => 1,
		Os::Linux => 2
	}
}

fn open_path(os: Os) -> &'static str {
	match os {
		Os::Windows => copy::OPEN_PATH_WINDOWS,
		Os::Macos => copy::OPEN_PATH_MACOS,
		Os::Linux => copy::OPEN_PATH_LINUX
	}
}

fn folder_lines(
	heading: &str,
	setup: Setup,
	oneclient: &[&str; 3],
	vanilla: &[&str; 3]
) -> String {
	let systems = match setup.os {
		Some(os) => vec![os],
		None => Os::ALL.to_vec()
	};
	let mut lines = vec![heading.to_owned()];
	for os in systems {
		let index = os_index(os);
		let paths = if setup.oneclient {
			format!("{}.", oneclient[index])
		} else {
			format!(
				"{}: {}. {}: {}.",
				Launcher::OneClient.label(),
				oneclient[index],
				Launcher::Vanilla.label(),
				vanilla[index]
			)
		};
		let steps = format!("{} {paths}", open_path(os));
		lines.push(match setup.os {
			Some(_) => steps,
			None => format!("**{}:** {steps}", os.label())
		});
	}
	lines.join("\n")
}

fn files_request(kinds: &[SupportRequestKind], setup: Setup) -> Option<String> {
	let asks: Vec<&str> = kinds.iter().filter_map(|kind| file_ask(*kind)).collect();
	let first = asks.first()?;
	let intro = if asks.len() == 1 {
		copy::attach_one(first)
	} else {
		let list: Vec<String> = asks.iter().map(|ask| format!("- {ask}")).collect();
		format!("{}\n{}", copy::ATTACH_THESE, list.join("\n"))
	};
	let mut parts = vec![intro];
	if kinds.iter().any(|kind| {
		matches!(
			kind,
			SupportRequestKind::LatestLog
				| SupportRequestKind::CrashReport
				| SupportRequestKind::HsErr
		)
	}) {
		parts.push(folder_lines(
			copy::OPEN_GAME_FOLDER,
			setup,
			&copy::PATH_GAME_ONECLIENT,
			&copy::PATH_GAME_VANILLA
		));
	}
	if kinds.contains(&SupportRequestKind::LauncherLog) {
		parts.push(folder_lines(
			copy::OPEN_LAUNCHER_LOGS,
			setup,
			&copy::PATH_LAUNCHER_ONECLIENT,
			&copy::PATH_LAUNCHER_VANILLA
		));
	}
	Some(parts.join("\n\n"))
}

fn discord_request(
	kinds: &[SupportRequestKind],
	setup: Setup,
	linked: bool,
	in_game: bool
) -> String {
	let mut parts: Vec<String> = files_request(kinds, setup).into_iter().collect();
	for kind in kinds {
		if *kind == SupportRequestKind::ModList
			&& kinds.contains(&SupportRequestKind::LatestLog)
		{
			continue;
		}
		if let Some(text) = how_to(*kind, linked, in_game) {
			parts.push(text.to_owned());
		}
	}
	parts.join("\n\n")
}

pub(in crate::api) async fn discord_ask(
	state: &ApiState,
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model,
	added: &[support_requests::Model]
) -> SupportResult<Option<String>> {
	if added.is_empty() {
		return Ok(None);
	}
	let cipher = state.support_runtime.cipher()?;
	let user = linked_user(db, contact).await?;
	let in_game = match &user {
		Some(user) => state.realtime.in_game(&user.minecraft_uuid).await,
		None => false
	};
	let summary = open_json(cipher, ticket.log_summary.clone())?;
	let info = open_json(cipher, ticket.client_info.clone())?;
	let setup = macros::setup_of(ticket.source, info.as_ref(), summary.as_ref());
	let kinds: Vec<SupportRequestKind> = added.iter().map(|request| request.kind).collect();
	Ok(Some(discord_request(&kinds, setup, user.is_some(), in_game)))
}

pub(in crate::api) async fn tell_discord(
	state: &ApiState,
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model,
	added: &[support_requests::Model]
) -> SupportResult<()> {
	let Some(route) = discord::route(db, ticket, contact).await? else {
		return Ok(());
	};
	let Some(content) = discord_ask(state, db, ticket, contact, added).await? else {
		return Ok(());
	};
	discord::say(
		db,
		state.support_runtime.cipher()?,
		&route.discord_user_id,
		Say::text(Some(ticket.id), &content)
	)
	.await?;
	state.support_runtime.stream().wake();
	Ok(())
}

pub(in crate::api) async fn announce(
	state: &ApiState,
	ticket: &support_tickets::Model,
	added: &[support_requests::Model]
) {
	let Some(contact) = announce_in_game(state, ticket, added).await else {
		return;
	};
	if let Err(error) =
		tell_discord(state, &state.database, ticket, &contact, added).await
	{
		tracing::warn!(error = %error, "couldn't send a support request to Discord");
	}
}

pub(in crate::api) async fn announce_in_game(
	state: &ApiState,
	ticket: &support_tickets::Model,
	added: &[support_requests::Model]
) -> Option<support_contacts::Model> {
	if added.is_empty() {
		return None;
	}
	state.support_runtime.staff_events().ticket_updated(ticket);
	let db = &state.database;
	let contact = match contacts::by_id(db, ticket.contact_id).await {
		Ok(Some(contact)) => contact,
		Ok(None) => return None,
		Err(error) => {
			tracing::warn!(error = %error, "couldn't load a contact for a support request");
			return None;
		}
	};
	let user = linked_user(db, &contact).await.ok().flatten();
	if let Some(user) = &user {
		for request in added {
			let packet = SupportPacketRequest::from(request);
			realtime::to_player(state, user.minecraft_uuid, || {
				ClientBoundPacket::SupportRequestAdded {
					ticket_id: ticket.id,
					request: packet.clone()
				}
			})
			.await;
		}
	}
	Some(contact)
}

async fn announce_updated(
	state: &ApiState,
	ticket: &support_tickets::Model,
	user: Option<&user::Model>,
	rows: &[support_requests::Model]
) {
	state.support_runtime.staff_events().ticket_updated(ticket);
	let Some(user) = user else {
		return;
	};
	for row in rows {
		realtime::to_player(state, user.minecraft_uuid, || {
			ClientBoundPacket::SupportRequestUpdated {
				ticket_id: row.ticket_id,
				request_id: row.id,
				status: row.status
			}
		})
		.await;
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileFacts {
	Image,
	Log {
		kind: Option<LogKind>,
		mod_list: bool,
		other_launcher: bool
	},
	Other
}

fn kind_from_name(file_name: &str) -> Option<LogKind> {
	let name = file_name.to_ascii_lowercase();
	if name.starts_with("latest") || name.starts_with("debug") {
		return Some(LogKind::GameLog);
	}
	parse("", file_name).kind
}

fn looks_like_log(file_name: &str) -> bool {
	let name = file_name.to_ascii_lowercase();
	[".log", ".txt", ".json"]
		.iter()
		.any(|extension| name.ends_with(extension))
}

fn facts_of(
	attachment: &support_attachments::Model,
	logs: Option<&MessageLogs>
) -> FileFacts {
	if attachment.kind == SupportAttachmentKind::Screenshot {
		return FileFacts::Image;
	}
	let is_log = matches!(
		attachment.kind,
		SupportAttachmentKind::Log | SupportAttachmentKind::CrashReport
	) || looks_like_log(&attachment.file_name);
	if !is_log {
		return FileFacts::Other;
	}
	match logs.and_then(|logs| logs.of(attachment.id)) {
		Some(file) => FileFacts::Log {
			kind: file
				.parsed
				.kind
				.or_else(|| kind_from_name(&attachment.file_name)),
			mod_list: file.parsed.has_mod_list(),
			other_launcher: file.parsed.other_launcher()
		},
		None => FileFacts::Log {
			kind: kind_from_name(&attachment.file_name),
			mod_list: false,
			other_launcher: false
		}
	}
}

fn satisfies(wanted: SupportRequestKind, facts: FileFacts) -> bool {
	match (wanted, facts) {
		(SupportRequestKind::Screenshot, FileFacts::Image) => true,
		(SupportRequestKind::LatestLog, FileFacts::Log { kind, .. }) =>
			kind == Some(LogKind::GameLog),
		(SupportRequestKind::CrashReport, FileFacts::Log { kind, .. }) =>
			kind == Some(LogKind::CrashReport),
		(SupportRequestKind::HsErr, FileFacts::Log { kind, .. }) =>
			kind == Some(LogKind::HsErr),
		(
			SupportRequestKind::LauncherLog,
			FileFacts::Log {
				kind,
				other_launcher,
				..
			}
		) => kind == Some(LogKind::LauncherLog) && !other_launcher,
		(SupportRequestKind::ModList, FileFacts::Log { kind, mod_list, .. }) =>
			mod_list || kind == Some(LogKind::GameLog),
		_ => false
	}
}

fn wrong_file(wanted: SupportRequestKind, facts: FileFacts) -> Option<&'static str> {
	if !LOG_KINDS.contains(&wanted) {
		return None;
	}
	match (wanted, facts) {
		(_, FileFacts::Image) => Some(copy::WRONG_FILE_IMAGE),
		(
			SupportRequestKind::LauncherLog,
			FileFacts::Log {
				kind: Some(LogKind::GameLog | LogKind::CrashReport),
				..
			}
		) => Some(copy::WRONG_FILE_GAME_LOG),
		(
			SupportRequestKind::LauncherLog,
			FileFacts::Log {
				kind: Some(LogKind::LauncherLog),
				other_launcher: true,
				..
			}
		) => Some(copy::WRONG_FILE_OTHER_LAUNCHER),
		(
			SupportRequestKind::LatestLog | SupportRequestKind::CrashReport,
			FileFacts::Log {
				kind: Some(LogKind::LauncherLog),
				..
			}
		) => Some(copy::WRONG_FILE_LAUNCHER_LOG),
		_ => None
	}
}

async fn answered_wrong_file(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	request_id: Uuid
) -> Result<bool, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(EVENT_KIND))
		.all(db)
		.await?
		.iter()
		.any(|event| {
			event.data.get("action").and_then(Value::as_str) == Some("wrong_file")
				&& event.data.get("request_id").and_then(Value::as_str)
					== Some(request_id.to_string().as_str())
		}))
}

async fn mark_fulfilled(
	db: &impl ConnectionTrait,
	request: &support_requests::Model,
	attachment_id: Option<Uuid>,
	spark_url: Option<String>,
	message_id: Option<i64>
) -> Result<Option<support_requests::Model>, DbErr> {
	let updated = SupportRequests::update_many()
		.col_expr(
			support_requests::Column::Status,
			SupportRequestStatus::Fulfilled.as_enum()
		)
		.col_expr(
			support_requests::Column::FulfilledAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.col_expr(
			support_requests::Column::AttachmentId,
			Expr::value(attachment_id)
		)
		.col_expr(support_requests::Column::SparkUrl, Expr::value(spark_url))
		.col_expr(support_requests::Column::MessageId, Expr::value(message_id))
		.filter(support_requests::Column::Id.eq(request.id))
		.filter(support_requests::Column::Status.is_in(WANTED))
		.exec(db)
		.await?;
	if updated.rows_affected == 0 {
		return Ok(None);
	}
	let row = SupportRequests::find_by_id(request.id).one(db).await?;
	if let Some(row) = &row {
		events::write(
			db,
			row.ticket_id,
			None,
			EVENT_KIND,
			json!({
				"request_id": row.id,
				"kind": row.kind,
				"action": "fulfilled",
				"attachment_id": row.attachment_id,
				"message_id": message_id,
			})
		)
		.await?;
	}
	Ok(row)
}

pub(in crate::api) async fn on_message(
	state: &ApiState,
	ticket_id: Uuid,
	message_id: i64,
	logs: Option<&MessageLogs>
) {
	if let Err(error) = match_message(state, ticket_id, message_id, logs).await {
		tracing::warn!(error = %error, "couldn't match a message against support requests");
	}
}

async fn match_message(
	state: &ApiState,
	ticket_id: Uuid,
	message_id: i64,
	logs: Option<&MessageLogs>
) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let wanted = SupportRequests::find()
		.filter(support_requests::Column::TicketId.eq(ticket_id))
		.filter(support_requests::Column::Status.is_in(WANTED))
		.order_by_asc(support_requests::Column::CreatedAt)
		.all(db)
		.await?;
	if wanted.is_empty() {
		return Ok(());
	}
	let Some(message) = SupportMessages::find_by_id(message_id).one(db).await? else {
		return Ok(());
	};
	if message.ticket_id != ticket_id
		|| message.author_kind != SupportAuthorKind::Contact
		|| message.internal
		|| message.awaiting_choice
		|| message.deleted_at.is_some()
	{
		return Ok(());
	}
	let files: Vec<(support_attachments::Model, FileFacts)> = SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.eq(message_id))
		.filter(support_attachments::Column::GoneAt.is_null())
		.order_by_asc(support_attachments::Column::CreatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|attachment| {
			let facts = facts_of(&attachment, logs);
			(attachment, facts)
		})
		.collect();
	let spark = if wanted
		.iter()
		.any(|request| request.kind == SupportRequestKind::SparkProfile)
	{
		spark_link(&cipher.decrypt(&message.content)?)
	} else {
		None
	};
	if files.is_empty() && spark.is_none() {
		return Ok(());
	}
	let txn = db.begin().await?;
	let Some(ticket) = tickets::by_id(&txn, ticket_id).await? else {
		return Ok(());
	};
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(());
	}
	let mut updated = Vec::new();
	for request in &wanted {
		let done = if request.kind == SupportRequestKind::SparkProfile {
			match &spark {
				Some(link) =>
					mark_fulfilled(&txn, request, None, Some(link.clone()), None).await?,
				None => None
			}
		} else {
			match files
				.iter()
				.find(|(_, facts)| satisfies(request.kind, *facts))
			{
				Some((attachment, _)) =>
					mark_fulfilled(&txn, request, Some(attachment.id), None, None).await?,
				None => None
			}
		};
		updated.extend(done);
	}
	let mut line = None;
	if updated.is_empty() {
		'outer: for request in &wanted {
			if request.status != SupportRequestStatus::Open {
				continue;
			}
			for (attachment, facts) in &files {
				let Some(text) = wrong_file(request.kind, *facts) else {
					continue;
				};
				if answered_wrong_file(&txn, ticket.id, request.id).await? {
					continue 'outer;
				}
				events::write(
					&txn,
					ticket.id,
					None,
					EVENT_KIND,
					json!({
						"request_id": request.id,
						"kind": request.kind,
						"action": "wrong_file",
						"attachment_id": attachment.id,
					})
				)
				.await?;
				let row = messages::system_line(&txn, cipher, ticket.id, text).await?;
				if let Some(contact) = contacts::by_id(&txn, ticket.contact_id).await? {
					discord::line(&txn, cipher, &contact, &ticket, text, json!([]))
						.await?;
				}
				line = Some(row);
				break 'outer;
			}
		}
	}
	if updated.is_empty() && line.is_none() {
		return Ok(());
	}
	txn.commit().await?;
	let contact = contacts::by_id(db, ticket.contact_id).await?;
	let user = match &contact {
		Some(contact) => linked_user(db, contact).await?,
		None => None
	};
	announce_updated(state, &ticket, user.as_ref(), &updated).await;
	if let Some(line) = line {
		state.support_runtime.stream().wake();
		state
			.support_runtime
			.staff_events()
			.messages(&ticket, [&line]);
		if let Some(user) = &user {
			announce_messages(state, user, &ticket, vec![line]).await;
		}
	}
	Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RequestPath {
	id: Uuid,
	request_id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TicketPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListQuery {
	status: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
struct RequestList {
	items: Vec<SupportPacketRequest>
}

#[derive(Debug, Serialize, JsonSchema)]
struct StaffRequestList {
	items: Vec<StaffRequest>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AddRequests {
	kinds: Vec<SupportRequestKind>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FulfilBody {
	#[serde(default)]
	attachment_ids: Vec<Uuid>,
	spark_url: Option<String>,
	client_info: Option<Value>
}

#[derive(Debug, Serialize, JsonSchema)]
struct Fulfilled {
	request: SupportPacketRequest,
	message: SupportPacketMessage
}

fn request_closed() -> SupportError {
	SupportError::conflict(
		"request_closed",
		"That request was already answered or withdrawn."
	)
}

fn ticket_closed() -> SupportError {
	SupportError::conflict("closed", "This ticket is closed.")
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportRequests")
		.summary("File requests on the player's tickets")
		.description(
			"Requests on every ticket of the player that isn't closed, Discord tickets \
			 included, oldest first. `status=open` returns the requests that still want \
			 a file: `open` ones and `declined` ones, which can still be sent. Any \
			 other status returns only that status; no status returns all but \
			 `cancelled`."
		)
		.tag("support")
}

fn fulfil_doc(op: TransformOperation) -> TransformOperation {
	op.id("fulfilSupportRequest")
		.summary("Send the file a request asked for")
		.description(
			"Stores one message on the ticket holding the files, or the spark link for \
			 a `spark_profile` request, and marks the request `fulfilled`. When every \
			 file is the wrong kind (a picture for a log, the launcher's log for the \
			 game's or the reverse, a log from another launcher), the message is still \
			 stored, the request stays as it was, and the player gets the wrong-file \
			 line once per request. It counts as a reply from the player but doesn't \
			 change where replies go. The launcher \
			 sends `client_info` for the instance the player picked; it is merged into \
			 the ticket's stored `client_info` key by key, the new value winning. `409 \
			 request_closed` when the request was already fulfilled or cancelled, `409 \
			 closed` on a closed ticket."
		)
		.tag("support")
}

fn decline_doc(op: TransformOperation) -> TransformOperation {
	op.id("declineSupportRequest")
		.summary("Decline a request")
		.description(
			"Marks the request `declined`; it stays on the ticket and can still be \
			 fulfilled. Writes a timeline line and changes no status. `409 \
			 request_closed` when it was already fulfilled or cancelled."
		)
		.tag("support")
}

fn add_doc(op: TransformOperation) -> TransformOperation {
	op.id("addSupportRequests")
		.summary("Ask the player for files")
		.description(
			"Adds a request per kind. A kind that already has an open request is \
			 skipped; a declined one is opened again. Discord contacts get the how-to \
			 in their DM, and the game and the launcher get `SupportRequestAdded`. \
			 Returns the requests added or opened again. `409 closed` on a closed \
			 ticket. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

fn cancel_doc(op: TransformOperation) -> TransformOperation {
	op.id("cancelSupportRequest")
		.summary("Withdraw a request")
		.description(
			"Marks an open or declined request `cancelled`. `409 request_closed` when \
			 it was already fulfilled. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/support/requests", get_with(list, list_doc))
		.api_route(
			"/support/tickets/{id}/requests/{request_id}/fulfil",
			post_with(fulfil, fulfil_doc)
		)
		.api_route(
			"/support/tickets/{id}/requests/{request_id}/decline",
			post_with(decline, decline_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/requests",
			post_with(staff_add, add_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/requests/{request_id}",
			delete_with(staff_cancel, cancel_doc)
		)
}

fn statuses_for(raw: Option<&str>) -> SupportResult<Vec<SupportRequestStatus>> {
	match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
		None => Ok(vec![
			SupportRequestStatus::Open,
			SupportRequestStatus::Declined,
			SupportRequestStatus::Fulfilled,
		]),
		Some("open") => Ok(WANTED.to_vec()),
		Some(raw) => serde_json::from_value(Value::String(raw.to_owned()))
			.map(|status| vec![status])
			.map_err(|_| SupportError::invalid(format!("Unknown status {raw}")))
	}
}

async fn list(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Query(query): Query<ListQuery>
) -> SupportResult<Json<RequestList>> {
	let ready = player::ready(&state, &player).await?;
	let statuses = statuses_for(query.status.as_deref())?;
	let tickets = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(support_tickets::Column::ContactId.eq(ready.contact.id))
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.into_query();
	let items = SupportRequests::find()
		.filter(support_requests::Column::TicketId.in_subquery(tickets))
		.filter(support_requests::Column::Status.is_in(statuses))
		.order_by_asc(support_requests::Column::CreatedAt)
		.all(&state.database)
		.await?
		.iter()
		.map(SupportPacketRequest::from)
		.collect();
	Ok(Json(RequestList { items }))
}

async fn locked_request(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	request_id: Uuid
) -> SupportResult<support_requests::Model> {
	SupportRequests::find_by_id(request_id)
		.filter(support_requests::Column::TicketId.eq(ticket_id))
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)
}

fn checked_spark(url: Option<&str>) -> SupportResult<String> {
	let url = url.map(str::trim).unwrap_or_default();
	match spark_link(url) {
		Some(link) if link == url => Ok(link),
		_ => Err(SupportError::invalid(
			"spark_url must be a https://spark.lucko.me/ link"
		))
	}
}

fn client_info_for(info: Option<Value>, client: SupportClient) -> Option<Value> {
	let mut info = info.filter(Value::is_object)?;
	if let Value::Object(fields) = &mut info {
		fields.insert(
			"source".to_owned(),
			json!(match client {
				SupportClient::Game => "game",
				SupportClient::Launcher => "launcher"
			})
		);
	}
	Some(info)
}

async fn fulfil(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<RequestPath>,
	Json(body): Json<FulfilBody>
) -> SupportResult<(StatusCode, Json<Fulfilled>)> {
	let ready = player::ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	let settings = ready.support();
	player::own_ticket(&state.database, &ready.contact, path.id).await?;
	let peek = SupportRequests::find_by_id(path.request_id)
		.filter(support_requests::Column::TicketId.eq(path.id))
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let spark_url = if peek.kind == SupportRequestKind::SparkProfile {
		if !body.attachment_ids.is_empty() {
			return Err(SupportError::invalid(
				"A spark profile request takes spark_url, not files"
			));
		}
		Some(checked_spark(body.spark_url.as_deref())?)
	} else {
		if body.spark_url.is_some() {
			return Err(SupportError::invalid(
				"spark_url is only for spark_profile requests"
			));
		}
		if body.attachment_ids.is_empty() {
			return Err(SupportError::invalid("Attach at least one file"));
		}
		player::check_files(&body.attachment_ids, settings)?;
		None
	};

	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, ready.contact.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = player::own_ticket(&txn, &contact, path.id).await?;
	let request = locked_request(&txn, ticket.id, path.request_id).await?;
	if !WANTED.contains(&request.status) {
		return Err(request_closed());
	}
	if ticket.status == SupportTicketStatus::Closed {
		return Err(ticket_closed());
	}
	player::refuse_blocked(&contact, &player.user, settings)?;
	let context = Context {
		cipher,
		settings,
		agent: &ready.settings.support_agent,
		contact: &contact,
		user: Some(&player.user),
		alt: None
	};
	let landing = intake::land(&txn, &context, ticket, ContactMessage {
		content: spark_url.as_deref().unwrap_or(""),
		attachments: body.attachment_ids.len().max(1),
		author_user_id: Some(player.user.id),
		channel: player.client.channel(),
		discord_message_id: None,
		idempotency_key: None,
		queued_at: None,
		created_at: None
	})
	.await?;
	let mut landing = match landing {
		Landing::Refused(refusal) => return Err(refusal.into_game_error(settings)),
		Landing::FollowUp(_) => return Err(ticket_closed()),
		landing => landing
	};
	let Some(message) = landing.message().cloned() else {
		return Err(ticket_closed());
	};
	let attached = player::attach(
		&txn,
		&state,
		settings,
		contact.id,
		&message,
		&body.attachment_ids
	)
	.await?;
	landing.add_lines(attached.lines);
	let written = attached.written;
	let outcome = finish_fulfil(
		&txn,
		&state,
		&contact,
		&message,
		&request,
		spark_url,
		client_info_for(body.client_info, player.client)
	)
	.await;
	let finished = match outcome {
		Ok(Some(finished)) => finished,
		Ok(None) => {
			attachments::remove_objects(&state.s3_bucket, &written).await;
			return Err(request_closed());
		}
		Err(error) => {
			attachments::remove_objects(&state.s3_bucket, &written).await;
			return Err(error);
		}
	};
	if let Err(error) = txn.commit().await {
		attachments::remove_objects(&state.s3_bucket, &written).await;
		return Err(error.into());
	}
	attachments::purge_cleanup(&state, &attached.cleanup).await;
	let runtime = &state.support_runtime;
	runtime.stream().wake();
	runtime.staff_events().landing(&landing);
	announce_landed(&state, &player.user, &landing).await;
	rules::spawn_for_landing(&state, &landing);
	let ticket = tickets::by_id(&state.database, message.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let request = match finished {
		Finished::Fulfilled(fulfilled) => {
			announce_updated(
				&state,
				&ticket,
				Some(&player.user),
				slice::from_ref(&fulfilled)
			)
			.await;
			fulfilled
		}
		Finished::WrongFile(line) => {
			if let Some(line) = line {
				runtime.staff_events().messages(&ticket, [&line]);
				announce_messages(&state, &player.user, &ticket, vec![line]).await;
			}
			request
		}
	};
	let message = messages::view_one(
		&state.database,
		cipher,
		&ticket,
		message,
		articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
	)
	.await?;
	Ok((
		StatusCode::CREATED,
		Json(Fulfilled {
			request: SupportPacketRequest::from(&request),
			message
		})
	))
}

async fn attached_logs(
	state: &ApiState,
	files: &[support_attachments::Model]
) -> MessageLogs {
	let mut logs = MessageLogs {
		files: Vec::new(),
		complete: true
	};
	for attachment in files {
		let is_log = matches!(
			attachment.kind,
			SupportAttachmentKind::Log | SupportAttachmentKind::CrashReport
		) || looks_like_log(&attachment.file_name);
		let Some(key) = attachment.s3_key.as_deref().filter(|_| is_log) else {
			continue;
		};
		match rules::read_log(state, key).await {
			LogRead::Read(text) => {
				let parsed = parse(&text, &attachment.file_name);
				logs.files.push(LogFile {
					attachment: attachment.clone(),
					text,
					parsed
				});
			}
			LogRead::Missing => {}
			LogRead::Failed => logs.complete = false
		}
	}
	logs
}

async fn finish_fulfil(
	db: &impl ConnectionTrait,
	state: &ApiState,
	contact: &support_contacts::Model,
	message: &support_messages::Model,
	request: &support_requests::Model,
	spark_url: Option<String>,
	client_info: Option<Value>
) -> SupportResult<Option<Finished>> {
	let cipher = state.support_runtime.cipher()?;
	let is_spark = spark_url.is_some();
	let mut wrong = None;
	let mut attachment_id = None;
	if !is_spark {
		let files = SupportAttachments::find()
			.filter(support_attachments::Column::MessageId.eq(message.id))
			.order_by_asc(support_attachments::Column::CreatedAt)
			.all(db)
			.await?;
		let Some(first) = files.first() else {
			return Err(SupportError::invalid(
				"None of those files could be attached"
			));
		};
		let logs = if LOG_KINDS.contains(&request.kind) {
			Some(attached_logs(state, &files).await)
		} else {
			None
		};
		let facts: Vec<(&support_attachments::Model, FileFacts)> = files
			.iter()
			.map(|attachment| (attachment, facts_of(attachment, logs.as_ref())))
			.collect();
		let picked = facts
			.iter()
			.find(|(_, facts)| satisfies(request.kind, *facts))
			.or_else(|| {
				facts
					.iter()
					.find(|(_, facts)| wrong_file(request.kind, *facts).is_none())
			});
		match picked {
			Some((attachment, _)) => attachment_id = Some(attachment.id),
			None => wrong = Some((first.id, wrong_file(request.kind, facts[0].1)))
		}
	}
	let ticket = tickets::by_id(db, message.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	if let Some((first_id, Some(text))) = wrong {
		let mut line = None;
		let answered = answered_wrong_file(db, ticket.id, request.id).await?;
		events::write(
			db,
			ticket.id,
			None,
			EVENT_KIND,
			json!({
				"request_id": request.id,
				"kind": request.kind,
				"action": "wrong_file",
				"attachment_id": first_id,
				"message_id": message.id,
			})
		)
		.await?;
		if !answered {
			line = Some(messages::system_line(db, cipher, ticket.id, text).await?);
			discord::line(db, cipher, contact, &ticket, text, json!([])).await?;
		}
		merge_client_info(db, cipher, ticket, client_info).await?;
		return Ok(Some(Finished::WrongFile(line)));
	}
	let Some(fulfilled) =
		mark_fulfilled(db, request, attachment_id, spark_url, Some(message.id)).await?
	else {
		return Ok(None);
	};
	let ticket = merge_client_info(db, cipher, ticket, client_info).await?;
	if is_spark {
		discord::line(
			db,
			cipher,
			contact,
			&ticket,
			copy::SPARK_RECEIVED,
			json!([])
		)
		.await?;
	}
	Ok(Some(Finished::Fulfilled(fulfilled)))
}

async fn merge_client_info(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	client_info: Option<Value>
) -> SupportResult<support_tickets::Model> {
	let Some(info) = client_info else {
		return Ok(ticket);
	};
	let merged = match (open_json(cipher, ticket.client_info.clone())?, info) {
		(Some(Value::Object(mut stored)), Value::Object(newer)) => {
			stored.extend(newer);
			Value::Object(stored)
		}
		(_, info) => info
	};
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.client_info = Set(Some(merged));
	Ok(active.update(db).await?)
}

async fn decline(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<RequestPath>
) -> SupportResult<Json<SupportPacketRequest>> {
	let ready = player::ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, ready.contact.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = player::own_ticket(&txn, &contact, path.id).await?;
	let request = locked_request(&txn, ticket.id, path.request_id).await?;
	match request.status {
		SupportRequestStatus::Declined =>
			return Ok(Json(SupportPacketRequest::from(&request))),
		SupportRequestStatus::Open => {}
		SupportRequestStatus::Fulfilled | SupportRequestStatus::Cancelled =>
			return Err(request_closed()),
	}
	if ticket.status == SupportTicketStatus::Closed {
		return Err(ticket_closed());
	}
	let mut active: support_requests::ActiveModel = request.into();
	active.status = Set(SupportRequestStatus::Declined);
	let declined = active.update(&txn).await?;
	events::write(
		&txn,
		ticket.id,
		None,
		EVENT_KIND,
		json!({
			"request_id": declined.id,
			"kind": declined.kind,
			"action": "declined",
			"by": "player",
		})
	)
	.await?;
	let text = copy::request_declined(copy::request_kind_label(kind_name(declined.kind)));
	let line = messages::system_line(&txn, cipher, ticket.id, &text).await?;
	txn.commit().await?;
	state
		.support_runtime
		.staff_events()
		.messages(&ticket, [&line]);
	announce_messages(&state, &player.user, &ticket, vec![line]).await;
	announce_updated(
		&state,
		&ticket,
		Some(&player.user),
		slice::from_ref(&declined)
	)
	.await;
	Ok(Json(SupportPacketRequest::from(&declined)))
}

async fn locked_ticket(
	db: &impl ConnectionTrait,
	id: Uuid
) -> SupportResult<support_tickets::Model> {
	let peek = tickets::by_id(db, id)
		.await?
		.ok_or(SupportError::NotFound)?;
	contacts::lock(db, peek.contact_id).await?;
	SupportTickets::find_by_id(id)
		.filter(support_tickets::Column::ContactId.eq(peek.contact_id))
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::Unavailable)
}

async fn staff_add(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<AddRequests>
) -> SupportResult<(StatusCode, Json<StaffRequestList>)> {
	if body.kinds.is_empty() || body.kinds.len() > MAX_KINDS {
		return Err(SupportError::invalid("kinds takes 1 to 7 request kinds"));
	}
	let txn = state.database.begin().await?;
	let ticket = locked_ticket(&txn, path.id).await?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	if ticket.status == SupportTicketStatus::Closed {
		return Err(ticket_closed());
	}
	let added = add(
		&txn,
		&ticket,
		&body.kinds,
		Requester::Staff(staff.user.id),
		"staff"
	)
	.await?;
	txn.commit().await?;
	announce(&state, &ticket, &added).await;
	Ok((
		StatusCode::CREATED,
		Json(StaffRequestList {
			items: staff_views(&state.database, &added).await?
		})
	))
}

async fn staff_cancel(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<RequestPath>
) -> SupportResult<StatusCode> {
	let txn = state.database.begin().await?;
	let ticket = locked_ticket(&txn, path.id).await?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	let request = locked_request(&txn, ticket.id, path.request_id).await?;
	match request.status {
		SupportRequestStatus::Cancelled => return Ok(StatusCode::NO_CONTENT),
		SupportRequestStatus::Fulfilled => return Err(request_closed()),
		SupportRequestStatus::Open | SupportRequestStatus::Declined => {}
	}
	let mut active: support_requests::ActiveModel = request.into();
	active.status = Set(SupportRequestStatus::Cancelled);
	let cancelled = active.update(&txn).await?;
	events::write(
		&txn,
		ticket.id,
		Some(staff.user.id),
		EVENT_KIND,
		json!({
			"request_id": cancelled.id,
			"kind": cancelled.kind,
			"action": "cancelled",
		})
	)
	.await?;
	txn.commit().await?;
	let user = match contacts::by_id(&state.database, ticket.contact_id).await? {
		Some(contact) => linked_user(&state.database, &contact).await?,
		None => None
	};
	announce_updated(&state, &ticket, user.as_ref(), slice::from_ref(&cancelled)).await;
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use entities::sea_orm_active_enums::SupportRequestKind;

	use super::{FileFacts, LogKind, satisfies, spark_link, wrong_file};
	use crate::api::support::copy;


	fn log(kind: Option<LogKind>, mod_list: bool, other_launcher: bool) -> FileFacts {
		FileFacts::Log {
			kind,
			mod_list,
			other_launcher
		}
	}

	#[test]
	fn files_fulfil_the_matching_requests() {
		let game = log(Some(LogKind::GameLog), true, false);
		assert!(satisfies(SupportRequestKind::LatestLog, game));
		assert!(satisfies(SupportRequestKind::ModList, game));
		assert!(!satisfies(SupportRequestKind::CrashReport, game));
		assert!(satisfies(
			SupportRequestKind::CrashReport,
			log(Some(LogKind::CrashReport), true, false)
		));
		assert!(satisfies(
			SupportRequestKind::HsErr,
			log(Some(LogKind::HsErr), false, false)
		));
		assert!(satisfies(
			SupportRequestKind::LauncherLog,
			log(Some(LogKind::LauncherLog), false, false)
		));
		assert!(!satisfies(
			SupportRequestKind::LauncherLog,
			log(Some(LogKind::LauncherLog), false, true)
		));
		assert!(satisfies(SupportRequestKind::Screenshot, FileFacts::Image));
		assert!(!satisfies(SupportRequestKind::LatestLog, FileFacts::Image));
		assert!(!satisfies(SupportRequestKind::SparkProfile, game));
	}

	#[test]
	fn cheap_wrong_files_get_one_answer() {
		assert_eq!(
			wrong_file(SupportRequestKind::LatestLog, FileFacts::Image),
			Some(copy::WRONG_FILE_IMAGE)
		);
		assert_eq!(
			wrong_file(
				SupportRequestKind::LatestLog,
				log(Some(LogKind::LauncherLog), false, false)
			),
			Some(copy::WRONG_FILE_LAUNCHER_LOG)
		);
		assert_eq!(
			wrong_file(
				SupportRequestKind::LauncherLog,
				log(Some(LogKind::GameLog), true, false)
			),
			Some(copy::WRONG_FILE_GAME_LOG)
		);
		assert_eq!(
			wrong_file(
				SupportRequestKind::LauncherLog,
				log(Some(LogKind::LauncherLog), false, true)
			),
			Some(copy::WRONG_FILE_OTHER_LAUNCHER)
		);
		assert_eq!(
			wrong_file(SupportRequestKind::Screenshot, FileFacts::Other),
			None
		);
		assert_eq!(
			wrong_file(SupportRequestKind::SparkProfile, FileFacts::Image),
			None
		);
	}

	#[test]
	fn spark_links_are_found_in_text() {
		assert_eq!(
			spark_link("here https://spark.lucko.me/AbCd1234 thanks").as_deref(),
			Some("https://spark.lucko.me/AbCd1234")
		);
		assert_eq!(spark_link("https://spark.lucko.me/"), None);
		assert_eq!(spark_link("http://spark.lucko.me/AbCd1234"), None);
	}
}
