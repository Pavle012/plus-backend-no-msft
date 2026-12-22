use std::{
	collections::HashMap,
	io::{Cursor, Error as IoError, Write},
	slice
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportDeliveryKind,
		SupportReadVia
	},
	support_attachments,
	support_contacts,
	support_data_exports,
	support_deliveries,
	support_dm_choices,
	support_events,
	support_messages,
	support_pointer_replies,
	support_queued_messages,
	support_regression_cases,
	support_requests,
	support_test_build_installs,
	support_test_build_outcomes,
	support_test_builds,
	support_tickets,
	user
};
use s3::error::S3Error;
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
	Set,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, to_vec_pretty};
use tokio::task::spawn_blocking;
use uuid::Uuid;
use zip::{CompressionMethod, ZipWriter, result::ZipError, write::SimpleFileOptions};

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::{findings, regression, tracked},
			attachments::StoredFile,
			contacts::display_name,
			encrypted::{PointerText, open_sealed_or_plain},
			feed::OWNERSHIP_EVENTS,
			persona,
			read_log::{self, MAX_TICKETS},
			staff::{
				access::StaffGate,
				needs_you::AdminGate,
				public_name::public_names,
				views::user_names
			},
			sweepers::{purge, queue_purges}
		}
	},
	utils::encryption::MessageCipher
};

const TEAM: &str = "Polyfrost team";
const RUNNING: &str = "running";
const READY: &str = "ready";
const FAILED: &str = "failed";
const EXPIRED: &str = "expired";
const KEY_PREFIX: &str = "support/exports/";
const LINK_TTL_SECS: u32 = 60 * 60;
const KEEP_DAYS: i64 = 7;
const KEEP_EXPIRED_DAYS: i64 = 30;
const STALE_RUNNING_HOURS: i64 = 2;
const MAX_REASON_CHARS: usize = 500;
const SWEEP_LIMIT: u64 = 200;
const EXPORT_ROUTE: &str = "POST /admin/support/contacts/{id}/export";
const READY_TITLE: &str = "Export ready";
const FAILED_TITLE: &str = "Export failed";
const NOT_SET_UP: &str = "Message encryption isn't set up on the server.";
const UNREADABLE_DATA: &str = "Couldn't read the contact's tickets and messages.";
const UNREADABLE_FILES: &str = "Couldn't read the stored attachments.";
const ZIP_FAILED: &str = "Couldn't build the zip.";
const UPLOAD_FAILED: &str = "Couldn't save the zip.";
const TIMED_OUT: &str = "It took too long and was stopped.";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ContactPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ExportPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ExportBody {
	reason: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ExportStarted {
	export_id: Uuid
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct ExportUser {
	id: i32,
	username: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ExportView {
	id: Uuid,
	contact_id: Uuid,
	requested_by: Option<i32>,
	requested_by_name: Option<String>,
	reason: String,
	status: String,
	size_bytes: Option<i64>,
	created_at: DateTime<FixedOffset>,
	ready_at: Option<DateTime<FixedOffset>>,
	expires_at: Option<DateTime<FixedOffset>>,
	downloaded_at: Option<DateTime<FixedOffset>>,
	downloaded_by: Option<ExportUser>,
	failure_reason: Option<String>,
	url: Option<String>,
	url_expires_at: Option<DateTime<FixedOffset>>
}

impl ExportView {
	fn of(row: support_data_exports::Model, names: &HashMap<i32, String>) -> Self {
		let expired = row.status == READY
			&& row.expires_at.is_some_and(|at| at <= Utc::now().fixed_offset());
		Self {
			id: row.id,
			contact_id: row.contact_id,
			requested_by: row.requested_by,
			requested_by_name: row.requested_by.and_then(|id| names.get(&id)).cloned(),
			reason: row.reason,
			status: if expired { EXPIRED.to_owned() } else { row.status },
			size_bytes: row.size_bytes,
			created_at: row.created_at,
			ready_at: row.ready_at,
			expires_at: row.expires_at,
			downloaded_at: row.downloaded_at,
			downloaded_by: row.downloaded_by.map(|id| ExportUser {
				id,
				username: names.get(&id).cloned()
			}),
			failure_reason: row.failure_reason,
			url: None,
			url_expires_at: None
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ExportList {
	items: Vec<ExportView>
}

pub(super) fn start_doc(op: TransformOperation) -> TransformOperation {
	op.id("startSupportDataExport")
		.summary("Export everything support holds about a contact")
		.description(
			"Starts a background export for an access request and answers `202` with \
			 `export_id`. `reason` is required, at most 500 characters. The zip holds \
			 `data.json` (the contact, tickets, messages, bot messages sent outside a \
			 ticket thread, edits and deletes, events, requests, test builds, queued \
			 messages, DM choices, regression cases, tracked issues, the agent's \
			 findings and pointer replies by Discord ID, plus the contact's own text \
			 and name kept on pointer replies to someone else's reply to them; internal \
			 notes and whispers name staff as \"Polyfrost team\") and `files/` with the \
			 stored redacted attachments and regression case files. Discord-only files \
			 are listed by name. The admin gets an `alert` push when it's ready. Writes \
			 a read log row with every ticket ID. `ADMINISTRATOR` only."
		)
		.tag("support")
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportDataExport")
		.summary("An export's status and download link")
		.description(
			"`status` is `running`, `ready`, `failed` or `expired`. Once ready, `url` \
			 is a pre-signed download link that works for one hour. The file is deleted \
			 7 days after it's ready (`expires_at`) or when the contact is deleted; the \
			 row then shows `expired` for 30 more days. \
			 `downloaded_by` is the admin who first made a link. A failed export has a \
			 short `failure_reason`. `ADMINISTRATOR` only."
		)
		.tag("support")
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportDataExports")
		.summary("A contact's data exports")
		.description(
			"The contact's exports, newest first, without download links. Expired ones \
			 stay listed as `expired` for 30 days after their file is deleted, failed \
			 ones for 7 days. `ADMINISTRATOR` only."
		)
		.tag("support")
}

fn export_key(id: Uuid) -> String { format!("{KEY_PREFIX}{id}.zip") }

pub(super) async fn start(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate,
	Path(path): Path<ContactPath>,
	Json(body): Json<ExportBody>
) -> SupportResult<(StatusCode, Json<ExportStarted>)> {
	state.support_runtime.cipher()?;
	let reason = body.reason.trim();
	if reason.is_empty() {
		return Err(SupportError::invalid("Give a reason for the export"));
	}
	if reason.chars().count() > MAX_REASON_CHARS {
		return Err(SupportError::unprocessable(
			"too_long",
			"The reason can be at most 500 characters"
		));
	}
	let db = &state.database;
	let contact = SupportContacts::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket_ids: Vec<Uuid> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(support_tickets::Column::ContactId.eq(contact.id))
		.into_tuple()
		.all(db)
		.await?;
	let id = Uuid::now_v7();
	SupportDataExports::insert(support_data_exports::ActiveModel {
		id: Set(id),
		contact_id: Set(contact.id),
		requested_by: Set(Some(staff.user.id)),
		reason: Set(reason.to_owned()),
		status: Set(RUNNING.to_owned()),
		s3_key: Set(None),
		size_bytes: Set(None),
		created_at: Set(Utc::now().fixed_offset()),
		ready_at: Set(None),
		expires_at: Set(None),
		downloaded_at: Set(None),
		downloaded_by: Set(None),
		failure_reason: Set(None)
	})
	.exec_without_returning(db)
	.await?;
	if ticket_ids.is_empty() {
		read_log::record(
			db,
			Some(staff.user.id),
			SupportReadVia::Panel,
			EXPORT_ROUTE,
			Vec::new()
		)
		.await;
	}
	for chunk in ticket_ids.chunks(MAX_TICKETS) {
		read_log::record(
			db,
			Some(staff.user.id),
			SupportReadVia::Panel,
			EXPORT_ROUTE,
			chunk.to_vec()
		)
		.await;
	}
	tracing::info!(
		admin = staff.user.id,
		contact = %contact.id,
		export = %id,
		tickets = ticket_ids.len(),
		"support data export started"
	);
	let worker = state.clone();
	tokio::spawn(async move { run(worker, id).await });
	Ok((StatusCode::ACCEPTED, Json(ExportStarted { export_id: id })))
}

async fn names_of(
	db: &impl ConnectionTrait,
	rows: &[support_data_exports::Model]
) -> SupportResult<HashMap<i32, String>> {
	let ids: Vec<i32> = rows
		.iter()
		.flat_map(|row| [row.requested_by, row.downloaded_by])
		.flatten()
		.collect();
	Ok(user_names(db, ids).await?)
}

pub(super) async fn get(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate,
	Path(path): Path<ExportPath>
) -> SupportResult<Json<ExportView>> {
	let db = &state.database;
	let row = SupportDataExports::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let now = Utc::now().fixed_offset();
	let live = row.status == READY && row.expires_at.is_some_and(|at| at > now);
	let Some(key) = row.s3_key.clone().filter(|_| live) else {
		let names = names_of(db, slice::from_ref(&row)).await?;
		return Ok(Json(ExportView::of(row, &names)));
	};
	let mut queries = HashMap::new();
	queries.insert(
		"response-content-disposition".to_owned(),
		format!("attachment; filename=\"support-export-{}.zip\"", row.id)
	);
	queries.insert(
		"response-content-type".to_owned(),
		"application/zip".to_owned()
	);
	let url = state
		.s3_bucket
		.presign_get(&key, LINK_TTL_SECS, Some(queries))
		.await?;
	let row = if row.downloaded_at.is_none() {
		let mut active: support_data_exports::ActiveModel = row.into();
		active.downloaded_at = Set(Some(now));
		active.downloaded_by = Set(Some(staff.user.id));
		active.update(db).await?
	} else {
		row
	};
	let names = names_of(db, slice::from_ref(&row)).await?;
	let mut view = ExportView::of(row, &names);
	view.url = Some(url);
	view.url_expires_at = Some(now + TimeDelta::seconds(i64::from(LINK_TTL_SECS)));
	Ok(Json(view))
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(_staff): AdminGate,
	Path(path): Path<ContactPath>
) -> SupportResult<Json<ExportList>> {
	let db = &state.database;
	let rows = SupportDataExports::find()
		.filter(support_data_exports::Column::ContactId.eq(path.id))
		.order_by_desc(support_data_exports::Column::CreatedAt)
		.all(db)
		.await?;
	let names = names_of(db, &rows).await?;
	let items = rows
		.into_iter()
		.map(|row| ExportView::of(row, &names))
		.collect();
	Ok(Json(ExportList { items }))
}

struct Built {
	contact: support_contacts::Model,
	requested_by: Option<i32>,
	newest_ticket: Option<Uuid>
}

async fn run(state: ApiState, id: Uuid) {
	match build(&state, id).await {
		Ok(Some(built)) =>
			if let Some(user_id) = built.requested_by {
				state.support_runtime.push().notice(
					user_id,
					READY_TITLE,
					format!(
						"{}'s data is ready to download from their contact sidebar.",
						built.contact.display_name
					),
					target(built.newest_ticket)
				);
			},
		Ok(None) => {}
		Err(Failure { error, reason }) => {
			tracing::warn!(%error, export = %id, "couldn't build a support data export");
			fail(&state, id, reason).await;
		}
	}
}

fn target(ticket: Option<Uuid>) -> String {
	match ticket {
		Some(id) => format!("/support/tickets/{id}"),
		None => "/support/feed".to_owned()
	}
}

async fn fail(state: &ApiState, id: Uuid, reason: &str) {
	let db = &state.database;
	let updated = SupportDataExports::update_many()
		.col_expr(support_data_exports::Column::Status, Expr::value(FAILED))
		.col_expr(
			support_data_exports::Column::FailureReason,
			Expr::value(reason.to_owned())
		)
		.filter(support_data_exports::Column::Id.eq(id))
		.filter(support_data_exports::Column::Status.eq(RUNNING))
		.exec(db)
		.await;
	if !matches!(updated, Ok(ref result) if result.rows_affected > 0) {
		return;
	}
	let Ok(Some(row)) = SupportDataExports::find_by_id(id).one(db).await else {
		return;
	};
	let Ok(Some(contact)) = SupportContacts::find_by_id(row.contact_id).one(db).await
	else {
		return;
	};
	if let Some(user_id) = row.requested_by {
		state.support_runtime.push().notice(
			user_id,
			FAILED_TITLE,
			format!(
				"{}'s data export didn't finish. Start it again from their contact \
				 sidebar.",
				contact.display_name
			),
			"/support/feed".to_owned()
		);
	}
}

fn zipped(data: &Value, files: Vec<(String, Vec<u8>)>) -> Result<Vec<u8>, ZipError> {
	let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
	let options =
		SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
	writer.start_file("data.json", options)?;
	let json = to_vec_pretty(data).map_err(IoError::other)?;
	writer.write_all(&json)?;
	for (name, bytes) in files {
		writer.start_file(name, options)?;
		writer.write_all(&bytes)?;
	}
	Ok(writer.finish()?.into_inner())
}

struct Failure {
	error: SupportError,
	reason: &'static str
}

trait Because<T> {
	fn because(self, reason: &'static str) -> Result<T, Failure>;
}

impl<T, E: Into<SupportError>> Because<T> for Result<T, E> {
	fn because(self, reason: &'static str) -> Result<T, Failure> {
		self.map_err(|error| Failure {
			error: error.into(),
			reason
		})
	}
}

async fn build(state: &ApiState, id: Uuid) -> Result<Option<Built>, Failure> {
	let cipher = state.support_runtime.cipher().because(NOT_SET_UP)?;
	let db = &state.database;
	let Some(row) = SupportDataExports::find_by_id(id)
		.one(db)
		.await
		.because(UNREADABLE_DATA)?
	else {
		return Ok(None);
	};
	let Some(contact) = SupportContacts::find_by_id(row.contact_id)
		.one(db)
		.await
		.because(UNREADABLE_DATA)?
	else {
		return Ok(None);
	};
	let gathered = gather(db, cipher, &contact).await.because(UNREADABLE_DATA)?;
	let mut data = gathered.data;
	let mut files = Vec::with_capacity(gathered.files.len());
	let mut missing = Vec::new();
	for (name, key) in gathered.files {
		match state.s3_bucket.get_object(&key).await {
			Ok(response) if response.status_code() == 200 =>
				files.push((name, response.to_vec())),
			Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => missing.push(name),
			Err(error) => return Err(error).because(UNREADABLE_FILES)
		}
	}
	data["files_missing"] = json!(missing);
	let bytes = spawn_blocking(move || zipped(&data, files))
		.await
		.map_err(|error| SupportError::internal(error.to_string()))
		.because(ZIP_FAILED)?
		.map_err(|error| SupportError::internal(error.to_string()))
		.because(ZIP_FAILED)?;
	let key = export_key(id);
	state
		.s3_bucket
		.put_object_with_content_type(&key, &bytes, "application/zip")
		.await
		.because(UPLOAD_FAILED)?;
	let now = Utc::now().fixed_offset();
	let updated = SupportDataExports::update_many()
		.col_expr(support_data_exports::Column::Status, Expr::value(READY))
		.col_expr(
			support_data_exports::Column::S3Key,
			Expr::value(key.clone())
		)
		.col_expr(
			support_data_exports::Column::SizeBytes,
			Expr::value(i64::try_from(bytes.len()).unwrap_or(i64::MAX))
		)
		.col_expr(support_data_exports::Column::ReadyAt, Expr::value(now))
		.col_expr(
			support_data_exports::Column::ExpiresAt,
			Expr::value(now + TimeDelta::days(KEEP_DAYS))
		)
		.filter(support_data_exports::Column::Id.eq(id))
		.filter(support_data_exports::Column::Status.eq(RUNNING))
		.exec(db)
		.await
		.because(UPLOAD_FAILED)?;
	if updated.rows_affected == 0 {
		queue_purges(db, slice::from_ref(&key))
			.await
			.because(UPLOAD_FAILED)?;
		purge(state, &[key]).await.because(UPLOAD_FAILED)?;
		return Ok(None);
	}
	Ok(Some(Built {
		contact,
		requested_by: row.requested_by,
		newest_ticket: gathered.newest_ticket
	}))
}

struct Gathered {
	data: Value,
	files: Vec<(String, String)>,
	newest_ticket: Option<Uuid>
}

fn safe_name(file_name: &str) -> String {
	file_name
		.chars()
		.map(|character| {
			if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
				character
			} else {
				'_'
			}
		})
		.take(120)
		.collect()
}

fn file_path(attachment: &support_attachments::Model) -> String {
	format!(
		"files/{}-{}",
		attachment.id,
		safe_name(&attachment.file_name)
	)
}

fn queued_files(
	row_id: i64,
	attachments: Value,
	files: &mut Vec<(String, String)>
) -> Value {
	let mut attachments = without_discord_urls(attachments);
	if let Value::Array(items) = &mut attachments {
		for (index, item) in items.iter_mut().enumerate() {
			let Some(stored) = item
				.get("stored")
				.cloned()
				.and_then(|file| serde_json::from_value::<StoredFile>(file).ok())
			else {
				continue;
			};
			let path = format!(
				"files/queued-{row_id}-{index}-{}",
				safe_name(&stored.file_name)
			);
			files.push((path.clone(), stored.s3_key));
			*item = json!({
				"file_name": stored.file_name,
				"kind": stored.kind,
				"size_bytes": stored.size_bytes,
				"redacted": stored.redacted,
				"file": path,
			});
		}
	}
	attachments
}

fn staff_key(key: &str) -> bool {
	key.ends_with("user_id")
		|| key.ends_with("_by")
		|| key.ends_with("by_id")
		|| matches!(key, "assignee_id" | "owner_id" | "requester_id")
}

fn person(contact: Option<i32>, value: &Value) -> &'static str {
	let id = value
		.as_i64()
		.or_else(|| value.get("id").and_then(Value::as_i64));
	if id.is_some() && id == contact.map(i64::from) { "you" } else { TEAM }
}

fn scrub(value: &mut Value, ownership: bool, contact: Option<i32>) {
	match value {
		Value::Object(map) =>
			for (key, inner) in map.iter_mut() {
				let staff = staff_key(key)
					|| (ownership && matches!(key.as_str(), "from" | "to" | "owner"));
				if staff && (inner.is_number() || inner.is_object()) {
					*inner = json!(person(contact, inner));
				} else {
					scrub(inner, ownership, contact);
				}
			},
		Value::Array(items) =>
			for item in items {
				scrub(item, ownership, contact);
			},
		_ => {}
	}
}

fn event_view(
	cipher: &MessageCipher,
	event: support_events::Model,
	number: Option<i64>,
	contact: Option<i32>
) -> SupportResult<Value> {
	let mut data = event.data;
	if let Value::Object(map) = &mut data {
		for field in ["previous", "finding"] {
			if let Some(sealed) = map.get(field).and_then(Value::as_str) {
				let opened = open_sealed_or_plain(cipher, Some(sealed))?;
				map.insert(field.to_owned(), json!(opened));
			}
		}
	}
	let ownership =
		OWNERSHIP_EVENTS.contains(&event.kind.as_str()) || event.kind == "escalate";
	scrub(&mut data, ownership, contact);
	Ok(json!({
		"ticket_number": number,
		"kind": event.kind,
		"by": event.actor_user_id.map(|id| person(contact, &json!(id))),
		"data": data,
		"at": event.created_at,
	}))
}

fn author_of(
	row: &support_messages::Model,
	ticket: Option<&support_tickets::Model>,
	names: &HashMap<i32, String>
) -> Option<String> {
	match row.author_kind {
		SupportAuthorKind::Contact => Some("you".to_owned()),
		SupportAuthorKind::Staff if row.internal || row.to_agent => Some(TEAM.to_owned()),
		SupportAuthorKind::Staff => Some(
			row.author_user_id
				.and_then(|id| names.get(&id).cloned())
				.unwrap_or_else(|| TEAM.to_owned())
		),
		SupportAuthorKind::Agent => ticket.map(|ticket| persona::name(ticket).to_owned()),
		SupportAuthorKind::Auto | SupportAuthorKind::System => None
	}
}

fn without_discord_urls(mut attachments: Value) -> Value {
	if let Value::Array(items) = &mut attachments {
		for item in items {
			if let Value::Object(map) = item
				&& let Some(file) = map.remove("discord")
			{
				map.insert(
					"discord".to_owned(),
					json!({
						"file_name": file.get("file_name"),
						"size_bytes": file.get("size"),
					})
				);
			}
		}
	}
	attachments
}

async fn gather(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model
) -> SupportResult<Gathered> {
	let account = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	let tickets = SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact.id))
		.order_by_asc(support_tickets::Column::Number)
		.all(db)
		.await?;
	let ticket_ids: Vec<Uuid> = tickets.iter().map(|ticket| ticket.id).collect();
	let by_id: HashMap<Uuid, &support_tickets::Model> =
		tickets.iter().map(|ticket| (ticket.id, ticket)).collect();
	let number_of = |id: Uuid| by_id.get(&id).map(|ticket| ticket.number);
	let newest_ticket = tickets
		.iter()
		.max_by_key(|ticket| ticket.created_at)
		.map(|ticket| ticket.id);

	let messages = if ticket_ids.is_empty() {
		Vec::new()
	} else {
		SupportMessages::find()
			.filter(support_messages::Column::TicketId.is_in(ticket_ids.clone()))
			.order_by_asc(support_messages::Column::Id)
			.all(db)
			.await?
	};
	let message_ids: Vec<i64> = messages.iter().map(|message| message.id).collect();
	let attachments = if message_ids.is_empty() {
		Vec::new()
	} else {
		SupportAttachments::find()
			.filter(support_attachments::Column::MessageId.is_in(message_ids))
			.order_by_asc(support_attachments::Column::CreatedAt)
			.all(db)
			.await?
	};
	let staff_ids: Vec<i32> = messages
		.iter()
		.filter(|row| row.author_kind == SupportAuthorKind::Staff)
		.filter_map(|row| row.author_user_id)
		.collect();
	let names: HashMap<i32, String> = if staff_ids.is_empty() {
		HashMap::new()
	} else {
		let mut names: HashMap<i32, String> = User::find()
			.filter(user::Column::Id.is_in(staff_ids.clone()))
			.all(db)
			.await?
			.into_iter()
			.map(|user| (user.id, display_name(&user)))
			.collect();
		names.extend(public_names(db, staff_ids).await?);
		names
	};

	let mut files = Vec::new();
	let mut by_message: HashMap<i64, Vec<Value>> = HashMap::new();
	for attachment in &attachments {
		let stored = attachment.storage == SupportAttachmentStorage::Stored
			&& attachment.gone_at.is_none();
		let path = match (&attachment.s3_key, stored) {
			(Some(key), true) => {
				let path = file_path(attachment);
				files.push((path.clone(), key.clone()));
				Some(path)
			}
			_ => None
		};
		by_message
			.entry(attachment.message_id)
			.or_default()
			.push(json!({
				"file_name": attachment.file_name,
				"kind": attachment.kind,
				"size_bytes": attachment.size_bytes,
				"from_discord": attachment.storage == SupportAttachmentStorage::DiscordRef,
				"redacted": attachment.redacted,
				"gone_at": attachment.gone_at,
				"file": path,
				"created_at": attachment.created_at,
			}));
	}

	let mut message_views = Vec::with_capacity(messages.len());
	for row in &messages {
		let ticket = by_id.get(&row.ticket_id).copied();
		message_views.push(json!({
			"ticket_number": number_of(row.ticket_id),
			"author_kind": row.author_kind,
			"author": author_of(row, ticket, &names),
			"internal": row.internal,
			"to_agent": row.to_agent,
			"channel": row.channel,
			"content": cipher.decrypt(&row.content)?,
			"delivery": row.delivery,
			"draft_state": row.draft_state,
			"created_at": row.created_at,
			"edited_at": row.edited_at,
			"deleted_at": row.deleted_at,
			"attachments": by_message.remove(&row.id).unwrap_or_default(),
		}));
	}

	let mut delivered_to = Condition::any();
	if let Some(discord_id) = &contact.discord_user_id {
		delivered_to = delivered_to
			.add(support_deliveries::Column::DiscordUserId.eq(discord_id.clone()));
	}
	if !ticket_ids.is_empty() {
		delivered_to = delivered_to
			.add(support_deliveries::Column::TicketId.is_in(ticket_ids.clone()));
	}
	let bot_messages: Vec<Value> = if delivered_to.is_empty() {
		Vec::new()
	} else {
		SupportDeliveries::find()
			.filter(delivered_to)
			.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
			.filter(support_deliveries::Column::MessageId.is_null())
			.order_by_asc(support_deliveries::Column::CreatedAt)
			.all(db)
			.await?
			.into_iter()
			.map(|delivery| {
				let content =
					match delivery.payload.get("content").and_then(Value::as_str) {
						Some(sealed) => cipher.decrypt(sealed)?,
						None => String::new()
					};
				Ok(json!({
					"ticket_number": delivery.ticket_id.and_then(number_of),
					"content": content,
					"status": delivery.status,
					"created_at": delivery.created_at,
				}))
			})
			.collect::<SupportResult<_>>()?
	};

	let events = if ticket_ids.is_empty() {
		Vec::new()
	} else {
		SupportEvents::find()
			.filter(support_events::Column::TicketId.is_in(ticket_ids.clone()))
			.order_by_asc(support_events::Column::Id)
			.all(db)
			.await?
	};
	let mut event_views = Vec::with_capacity(events.len());
	for event in events {
		let number = number_of(event.ticket_id);
		event_views.push(event_view(cipher, event, number, contact.user_id)?);
	}

	let requests: Vec<Value> = if ticket_ids.is_empty() {
		Vec::new()
	} else {
		SupportRequests::find()
			.filter(support_requests::Column::TicketId.is_in(ticket_ids.clone()))
			.order_by_asc(support_requests::Column::CreatedAt)
			.all(db)
			.await?
			.into_iter()
			.map(|request| {
				json!({
					"ticket_number": number_of(request.ticket_id),
					"kind": request.kind,
					"status": request.status,
					"asked_by": if request.agent_run_id.is_some() { "agent" } else { TEAM },
					"spark_url": request.spark_url,
					"created_at": request.created_at,
					"fulfilled_at": request.fulfilled_at,
				})
			})
			.collect()
	};

	let test_builds: Vec<Value> = if ticket_ids.is_empty() {
		Vec::new()
	} else {
		SupportTestBuilds::find()
			.filter(support_test_builds::Column::TicketId.is_in(ticket_ids.clone()))
			.filter(support_test_builds::Column::SentAt.is_not_null())
			.order_by_asc(support_test_builds::Column::CreatedAt)
			.all(db)
			.await?
			.into_iter()
			.map(|build| {
				json!({
					"id": build.id,
					"ticket_number": number_of(build.ticket_id),
					"label": build.label,
					"file_name": build.file_name,
					"target_version": build.target_version,
					"sent_at": build.sent_at,
					"expires_at": build.expires_at,
				})
			})
			.collect()
	};

	let installs: Vec<Value> = SupportTestBuildInstalls::find()
		.filter(support_test_build_installs::Column::ContactId.eq(contact.id))
		.order_by_asc(support_test_build_installs::Column::UpdatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|install| {
			json!({
				"test_build_id": install.test_build_id,
				"action": install.action,
				"reason": install.reason,
				"instance_name": install.instance_name,
				"at": install.updated_at,
			})
		})
		.collect();

	let outcomes: Vec<Value> = SupportTestBuildOutcomes::find()
		.filter(support_test_build_outcomes::Column::ContactId.eq(contact.id))
		.order_by_asc(support_test_build_outcomes::Column::CreatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|outcome| {
			json!({
				"test_build_id": outcome.test_build_id,
				"ticket_number": number_of(outcome.ticket_id),
				"outcome": outcome.outcome,
				"previous_outcome": outcome.previous_outcome,
				"channel": outcome.channel,
				"created_at": outcome.created_at,
				"updated_at": outcome.updated_at,
			})
		})
		.collect();

	let mut regression_cases = Vec::new();
	for case in SupportRegressionCases::find()
		.filter(support_regression_cases::Column::ContactId.eq(contact.id))
		.order_by_asc(support_regression_cases::Column::CreatedAt)
		.all(db)
		.await?
	{
		let (messages, stored) = regression::opened(cipher, &case)?;
		let mut paths = HashMap::new();
		let mut case_files = Vec::with_capacity(stored.len());
		for file in stored {
			let path = format!(
				"files/regression-{}-{}-{}",
				case.id.simple(),
				file.id.simple(),
				safe_name(&file.file_name)
			);
			case_files.push(json!({
				"file_name": file.file_name,
				"kind": file.kind,
				"size_bytes": file.size_bytes,
				"file": path,
			}));
			files.push((path.clone(), file.s3_key));
			paths.insert(file.id, path);
		}
		let messages: Vec<Value> = messages
			.into_iter()
			.map(|message| {
				json!({
					"content": message.content,
					"at": message.at,
					"files": message
						.attachments
						.iter()
						.filter_map(|id| paths.get(id))
						.collect::<Vec<_>>(),
				})
			})
			.collect();
		regression_cases.push(json!({
			"ticket_number": case.ticket_id.and_then(number_of),
			"messages": messages,
			"files": case_files,
			"client_info": case.client_info,
			"log_summary": case.log_summary,
			"expected": case.expected,
			"created_at": case.created_at,
			"expires_at": case.expires_at,
		}));
	}

	let mut queued = Vec::new();
	for row in SupportQueuedMessages::find()
		.filter(support_queued_messages::Column::ContactId.eq(contact.id))
		.order_by_asc(support_queued_messages::Column::Id)
		.all(db)
		.await?
	{
		let opening = match &row.opening {
			Some(sealed) => Some(cipher.decrypt_json(sealed)?),
			None => None
		};
		queued.push(json!({
			"ticket_number": row.ticket_id.and_then(number_of),
			"channel": row.channel,
			"content": cipher.decrypt(&row.content)?,
			"attachments": queued_files(row.id, row.attachments, &mut files),
			"opening": opening,
			"created_at": row.created_at,
			"edited_at": row.edited_at,
			"deleted_at": row.deleted_at,
		}));
	}

	let choices: Vec<Value> = SupportDmChoices::find()
		.filter(support_dm_choices::Column::ContactId.eq(contact.id))
		.order_by_asc(support_dm_choices::Column::CreatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|choice| {
			json!({
				"ticket_number": number_of(choice.ticket_id),
				"outcome": choice.outcome,
				"result_ticket_number": choice.result_ticket_id.and_then(number_of),
				"refusal": choice.refusal,
				"created_at": choice.created_at,
				"decided_at": choice.decided_at,
			})
		})
		.collect();

	let mut pointer = Vec::new();
	let mut pointer_replied_to = Vec::new();
	if let Some(discord_id) = &contact.discord_user_id {
		for row in SupportPointerReplies::find()
			.filter(
				support_pointer_replies::Column::AuthorDiscordUserId
					.eq(discord_id.clone())
			)
			.order_by_asc(support_pointer_replies::Column::CreatedAt)
			.all(db)
			.await?
		{
			pointer.push(json!({
				"channel_id": row.channel_id,
				"message_id": row.message_id,
				"content": cipher.decrypt_opt(row.content.as_deref())?,
				"mode": row.mode,
				"status": row.status,
				"open_pressed_at": row.open_pressed_at,
				"not_a_question_at": row.not_a_question_at,
				"created_at": row.created_at,
			}));
		}
		for row in SupportPointerReplies::find()
			.filter(
				support_pointer_replies::Column::RepliedToAuthorDiscordUserId
					.eq(discord_id.clone())
			)
			.order_by_asc(support_pointer_replies::Column::CreatedAt)
			.all(db)
			.await?
		{
			let text = PointerText::open(cipher, &row)?;
			pointer_replied_to.push(json!({
				"channel_id": row.channel_id,
				"content": text.replied_to_content,
				"author_name": text.replied_to_author_name,
				"author_names": text.replied_to_author_names,
				"created_at": row.created_at,
			}));
		}
	}

	let mut ticket_views = Vec::with_capacity(tickets.len());
	for ticket in &tickets {
		ticket_views.push(json!({
				"number": ticket.number,
				"subject": ticket.subject,
				"status": ticket.status,
				"category": ticket.category,
				"source": ticket.source,
				"resolution": ticket.resolution,
				"resolution_detail": ticket.resolution_detail,
				"language": ticket.language,
				"tags": ticket.tags,
				"rating": ticket.rating,
				"client_info": ticket.client_info,
				"log_summary": ticket.log_summary,
			"agent_notes": open_sealed_or_plain(cipher, ticket.agent_notes.as_deref())?,
			"tracked_issues": tracked::of_ticket(db, cipher, ticket.id).await?,
			"created_at": ticket.created_at,
			"first_response_at": ticket.first_response_at,
			"resolved_at": ticket.resolved_at,
			"closed_at": ticket.closed_at,
		}));
	}
	let findings: Vec<Value> = findings::of_contact(db, cipher, contact.id)
		.await?
		.into_iter()
		.map(|finding| {
			json!({
				"ticket_number": finding.ticket_id.and_then(number_of),
				"key": finding.key,
				"finding": finding.finding,
				"created_at": finding.created_at,
			})
		})
		.collect();

	let mut contact_view = Map::new();
	contact_view.insert("display_name".to_owned(), json!(contact.display_name));
	contact_view.insert("discord_user_id".to_owned(), json!(contact.discord_user_id));
	contact_view.insert(
		"discord_username".to_owned(),
		json!(contact.discord_username)
	);
	contact_view.insert("guild_joined_at".to_owned(), json!(contact.guild_joined_at));
	contact_view.insert(
		"minecraft_name".to_owned(),
		json!(account.as_ref().and_then(|user| user.username.clone()))
	);
	contact_view.insert(
		"minecraft_uuid".to_owned(),
		json!(account.as_ref().map(|user| user.minecraft_uuid))
	);
	contact_view.insert("blocked_until".to_owned(), json!(contact.blocked_until));
	contact_view.insert("block_reason".to_owned(), json!(contact.block_reason));
	contact_view.insert("link_notice".to_owned(), json!(contact.link_notice));
	contact_view.insert("created_at".to_owned(), json!(contact.created_at));

	Ok(Gathered {
		data: json!({
			"exported_at": Utc::now().fixed_offset(),
			"contact": contact_view,
			"tickets": ticket_views,
			"messages": message_views,
			"bot_messages": bot_messages,
			"events": event_views,
			"requests": requests,
			"test_builds": test_builds,
			"test_build_installs": installs,
			"test_build_outcomes": outcomes,
			"regression_cases": regression_cases,
			"findings": findings,
			"queued_messages": queued,
			"dm_choices": choices,
			"pointer_replies": pointer,
			"pointer_replied_to": pointer_replied_to,
		}),
		files,
		newest_ticket
	})
}

pub(in crate::api::support) async fn keys_for(
	db: &impl ConnectionTrait,
	contact_ids: &[Uuid]
) -> Result<Vec<String>, DbErr> {
	if contact_ids.is_empty() {
		return Ok(Vec::new());
	}
	let keys: Vec<Option<String>> = SupportDataExports::find()
		.select_only()
		.column(support_data_exports::Column::S3Key)
		.filter(support_data_exports::Column::ContactId.is_in(contact_ids.to_vec()))
		.into_tuple()
		.all(db)
		.await?;
	Ok(keys.into_iter().flatten().collect())
}

pub(in crate::api::support) async fn sweep(state: &ApiState) -> SupportResult<bool> {
	let db = &state.database;
	let now = Utc::now().fixed_offset();
	SupportDataExports::update_many()
		.col_expr(support_data_exports::Column::Status, Expr::value(FAILED))
		.col_expr(
			support_data_exports::Column::FailureReason,
			Expr::value(TIMED_OUT)
		)
		.filter(support_data_exports::Column::Status.eq(RUNNING))
		.filter(
			support_data_exports::Column::CreatedAt
				.lte(now - TimeDelta::hours(STALE_RUNNING_HOURS))
		)
		.exec(db)
		.await?;
	let expired: Vec<(Uuid, String)> = SupportDataExports::find()
		.select_only()
		.columns([
			support_data_exports::Column::Id,
			support_data_exports::Column::S3Key
		])
		.filter(support_data_exports::Column::ExpiresAt.lte(now))
		.filter(support_data_exports::Column::S3Key.is_not_null())
		.limit(SWEEP_LIMIT)
		.into_tuple()
		.all(db)
		.await?;
	let gone = SupportDataExports::find()
		.filter(
			support_data_exports::Column::ExpiresAt
				.lte(now - TimeDelta::days(KEEP_EXPIRED_DAYS))
				.or(support_data_exports::Column::Status.eq(FAILED).and(
					support_data_exports::Column::CreatedAt
						.lte(now - TimeDelta::days(KEEP_DAYS))
				))
		)
		.limit(SWEEP_LIMIT)
		.all(db)
		.await?;
	if expired.is_empty() && gone.is_empty() {
		return Ok(false);
	}
	let mut keys: Vec<String> = expired.iter().map(|(_, key)| key.clone()).collect();
	keys.extend(gone.iter().filter_map(|row| row.s3_key.clone()));
	queue_purges(db, &keys).await?;
	if !expired.is_empty() {
		SupportDataExports::update_many()
			.col_expr(
				support_data_exports::Column::S3Key,
				Expr::value(Option::<String>::None)
			)
			.filter(
				support_data_exports::Column::Id
					.is_in(expired.iter().map(|(id, _)| *id).collect::<Vec<_>>())
			)
			.exec(db)
			.await?;
	}
	if !gone.is_empty() {
		SupportDataExports::delete_many()
			.filter(
				support_data_exports::Column::Id
					.is_in(gone.iter().map(|row| row.id).collect::<Vec<_>>())
			)
			.exec(db)
			.await?;
	}
	purge(state, &keys).await?;
	Ok(false)
}
