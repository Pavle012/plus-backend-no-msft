use std::{collections::HashMap, slice, str, time::Duration};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with}
	},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Path, State},
	http::{HeaderMap, HeaderValue, StatusCode, header},
	response::{IntoResponse, Response}
};
use chrono::{DateTime, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentKind,
		SupportAttachmentStorage,
		SupportAuthorKind
	},
	support_attachments,
	support_messages,
	support_uploads
};
use s3::{Bucket, error::S3Error};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	sea_query::{Alias, Expr}
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		contacts,
		copy,
		player::{SupportClient, SupportPlayer, own_ticket},
		queue::{self, Entry},
		redaction,
		settings::{SupportLimitSettings, SupportSettings},
		staff::attachments::{image_type, stored_bytes},
		sweepers
	}
};

const UPLOAD_TTL: Duration = Duration::from_secs(60 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);
const MAX_FILE_NAME: usize = 200;
const ACCEPTED: &[&str] = &[
	"log", "txt", "json", "png", "jpg", "webp", "gif", "mp4", "mov", "webm"
];
const VIDEOS: &[&str] = &["mp4", "mov", "webm"];
pub(super) const MAX_VIDEO_BYTES: u64 = 50 * 1024 * 1024;
pub(super) const STAFF_UPLOADS: &str = "support/staff-uploads/";

#[derive(Debug, Deserialize, JsonSchema)]
struct UploadRequest {
	kind: SupportAttachmentKind,
	file_name: String,
	content_type: String,
	size_bytes: i64,
	redaction_version: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
struct UploadResponse {
	id: Uuid,
	upload_url: String,
	headers: HashMap<String, String>
}

fn upload_doc(op: TransformOperation) -> TransformOperation {
	op.id("createSupportAttachment")
		.summary("Get a pre-signed upload for a file")
		.description(
			"PUT the file to `upload_url` with `headers`, then pass `id` in \
			 `attachment_ids`. Uploads unused after an hour are deleted. `422 too_big` \
			 for files over the stored-file cap."
		)
		.tag("support")
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AttachmentPath {
	id: Uuid
}

fn content_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportPlayerImage")
		.summary("An image on one of your tickets")
		.description(
			"Serves a stored PNG, JPEG, GIF or WebP image from a message on one of your \
			 tickets, from you or the team. Message attachments carry this path as \
			 `url` when they can be shown. Team notes, deleted team messages, files \
			 that aren't images and files kept only on Discord answer `404`; `410 \
			 gone` once the file is gone."
		)
		.tag("support")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/support/attachments", post_with(create_upload, upload_doc))
		.api_route(
			"/support/attachments/{id}/content",
			get_with(player_content, content_doc)
		)
}

async fn player_content(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<AttachmentPath>
) -> SupportResult<Response> {
	let db = &state.database;
	let contact = contacts::for_user(db, &player.user).await?;
	let attachment = SupportAttachments::find_by_id(path.id)
		.one(db)
		.await?
		.filter(|attachment| attachment.storage == SupportAttachmentStorage::Stored)
		.ok_or(SupportError::NotFound)?;
	let message = SupportMessages::find_by_id(attachment.message_id)
		.one(db)
		.await?
		.filter(|message| !message.internal && !message.awaiting_choice)
		.filter(|message| {
			message.deleted_at.is_none()
				|| message.author_kind == SupportAuthorKind::Contact
		})
		.ok_or(SupportError::NotFound)?;
	own_ticket(db, &contact, message.ticket_id).await?;
	if attachment.gone_at.is_some() {
		return Err(SupportError::gone("gone", "This file is no longer available"));
	}
	let bytes = stored_bytes(&state, &attachment).await?;
	let content_type = image_type(&bytes).ok_or(SupportError::NotFound)?;
	let mut response = bytes.into_response();
	let headers = response.headers_mut();
	headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
	headers.insert(
		header::X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static("nosniff")
	);
	headers.insert(
		header::CACHE_CONTROL,
		HeaderValue::from_static("private, max-age=3600")
	);
	headers.insert(
		header::CONTENT_SECURITY_POLICY,
		HeaderValue::from_static("default-src 'none'; sandbox")
	);
	Ok(response)
}

pub(super) fn extension(file_name: &str) -> Option<String> {
	let (_, extension) = file_name.rsplit_once('.')?;
	let extension = extension.to_ascii_lowercase();
	Some(
		if extension == "jpeg" {
			"jpg".to_owned()
		} else {
			extension
		}
	)
}

pub(super) fn accepted_name(file_name: &str) -> bool {
	extension(file_name).is_some_and(|extension| ACCEPTED.contains(&extension.as_str()))
}

fn is_video(file_name: &str) -> bool {
	extension(file_name).is_some_and(|extension| VIDEOS.contains(&extension.as_str()))
}

pub(super) fn max_file_bytes(file_name: &str, limits: &SupportLimitSettings) -> u64 {
	if is_video(file_name) {
		MAX_VIDEO_BYTES
	} else {
		limits.max_stored_file_bytes
	}
}

pub(super) fn reference_cap(file_name: &str, limits: &SupportLimitSettings) -> u64 {
	limits.max_reference_bytes.max(max_file_bytes(file_name, limits))
}

/// One video may fill a ticket's day on its own, even past the daily cap for other files.
pub(super) fn daily_cap(file_name: &str, daily: u64) -> u64 {
	if is_video(file_name) {
		daily.max(MAX_VIDEO_BYTES)
	} else {
		daily
	}
}

pub(super) fn clean_name(file_name: &str) -> String {
	let name = file_name
		.rsplit(['/', '\\'])
		.next()
		.unwrap_or(file_name)
		.chars()
		.filter(|character| !character.is_control())
		.take(MAX_FILE_NAME)
		.collect::<String>();
	if name.trim().is_empty() {
		"file".to_owned()
	} else {
		name
	}
}

async fn create_upload(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Json(body): Json<UploadRequest>
) -> SupportResult<(StatusCode, Json<UploadResponse>)> {
	state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let limits = &settings.support.limits;
	let file_name = clean_name(&body.file_name);
	if !accepted_name(&file_name) {
		return Err(SupportError::unprocessable(
			"wrong_type",
			copy::ACCEPTED_TYPES
		));
	}
	if body.size_bytes <= 0 {
		return Err(SupportError::invalid("size_bytes must be positive"));
	}
	if body.size_bytes as u64 > max_file_bytes(&file_name, limits) {
		return Err(SupportError::unprocessable(
			"too_big",
			copy::too_big_in_game(&file_name, player.client == SupportClient::Launcher)
		));
	}
	let contact = contacts::for_user(&state.database, &player.user).await?;
	let id = Uuid::now_v7();
	let key = format!("support/uploads/{}/{}", contact.id.simple(), id.simple());
	let expected = sniffed_type_for_name(&file_name);
	let content_type = if body.content_type.eq_ignore_ascii_case(expected) {
		body.content_type.to_ascii_lowercase()
	} else {
		expected.to_owned()
	};
	let mut headers = HeaderMap::new();
	headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body.size_bytes));
	if let Ok(value) = HeaderValue::from_str(&content_type) {
		headers.insert(header::CONTENT_TYPE, value);
	}
	let upload_url = state
		.s3_bucket
		.presign_put(
			&key,
			UPLOAD_TTL.as_secs() as u32,
			Some(headers.clone()),
			None
		)
		.await?;
	SupportUploads::insert(support_uploads::ActiveModel {
		id: Set(id),
		contact_id: Set(contact.id),
		kind: Set(body.kind),
		file_name: Set(file_name),
		content_type: Set(content_type),
		size_bytes: Set(body.size_bytes),
		redaction_version: Set(body
			.redaction_version
			.filter(|version| !version.is_empty())),
		s3_key: Set(key),
		created_at: Set(Utc::now().fixed_offset())
	})
	.exec_without_returning(&state.database)
	.await?;
	Ok((
		StatusCode::CREATED,
		Json(UploadResponse {
			id,
			upload_url,
			headers: headers
				.iter()
				.filter_map(|(name, value)| {
					Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
				})
				.collect()
		})
	))
}

fn sniffed_type_for_name(file_name: &str) -> &'static str {
	match extension(file_name).as_deref() {
		Some("png") => "image/png",
		Some("jpg") => "image/jpeg",
		Some("webp") => "image/webp",
		Some("gif") => "image/gif",
		Some("mp4") => "video/mp4",
		Some("mov") => "video/quicktime",
		Some("webm") => "video/webm",
		Some("json") => "application/json",
		_ => "text/plain"
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sniffed {
	Text,
	Image(&'static str),
	Video(&'static str)
}

pub(in crate::api::support) fn video_type(
	bytes: &[u8],
	extension: &str
) -> Option<&'static str> {
	let atom = bytes.get(4..8)?;
	match extension {
		"mp4" if atom == b"ftyp" => Some("video/mp4"),
		"mov" if matches!(atom, b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free") =>
			Some("video/quicktime"),
		"webm" if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) => Some("video/webm"),
		_ => None
	}
}

pub(super) fn sniff(bytes: &[u8], file_name: &str) -> Option<Sniffed> {
	let extension = extension(file_name)?;
	let image = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
		Some(("png", "image/png"))
	} else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
		Some(("jpg", "image/jpeg"))
	} else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
		Some(("gif", "image/gif"))
	} else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
		Some(("webp", "image/webp"))
	} else {
		None
	};
	if let Some(content_type) = video_type(bytes, &extension) {
		return Some(Sniffed::Video(content_type));
	}
	match (extension.as_str(), image) {
		("png" | "jpg" | "gif" | "webp", Some((found, content_type)))
			if found == extension =>
			Some(Sniffed::Image(content_type)),
		("log" | "txt" | "json", None)
			if !bytes.contains(&0) && str::from_utf8(bytes).is_ok() =>
			Some(Sniffed::Text),
		_ => None
	}
}

pub(super) fn kind_for(file_name: &str, sniffed: Sniffed) -> SupportAttachmentKind {
	let lower = file_name.to_ascii_lowercase();
	match sniffed {
		Sniffed::Image(_) | Sniffed::Video(_) => SupportAttachmentKind::Screenshot,
		Sniffed::Text if lower.contains("crash") || lower.starts_with("hs_err") =>
			SupportAttachmentKind::CrashReport,
		Sniffed::Text if lower.ends_with(".log") => SupportAttachmentKind::Log,
		Sniffed::Text => SupportAttachmentKind::File
	}
}

pub(super) struct Prepared {
	pub(super) bytes: Vec<u8>,
	pub(super) content_type: String,
	pub(super) redacted: bool
}

impl Prepared {
	/// Media always counts as a screenshot, whatever kind the client claimed, so it never
	/// reaches the log pipeline.
	pub(super) fn kind(&self, claimed: SupportAttachmentKind) -> SupportAttachmentKind {
		if is_media_type(&self.content_type) {
			SupportAttachmentKind::Screenshot
		} else {
			claimed
		}
	}
}

pub(in crate::api::support) fn is_media_type(content_type: &str) -> bool {
	matches!(
		content_type,
		"image/png"
			| "image/jpeg"
			| "image/webp"
			| "image/gif"
			| "video/mp4"
			| "video/quicktime"
			| "video/webm"
	)
}

pub(super) async fn prepare(
	bytes: Vec<u8>,
	file_name: &str
) -> SupportResult<Option<Prepared>> {
	let Some(sniffed) = sniff(&bytes, file_name) else {
		return Ok(None);
	};
	Ok(match sniffed {
		Sniffed::Image(content_type) | Sniffed::Video(content_type) => Some(Prepared {
			bytes,
			content_type: content_type.to_owned(),
			redacted: false
		}),
		Sniffed::Text => {
			let Ok(text) = String::from_utf8(bytes) else {
				return Ok(None);
			};
			Some(Prepared {
				bytes: redaction::redact_file(text).await?.into_bytes(),
				content_type: sniffed_type_for_name(file_name).to_owned(),
				redacted: true
			})
		}
	})
}

pub(super) fn stored_key(ticket_id: Uuid, attachment_id: Uuid) -> String {
	format!(
		"support/attachments/{}/{}",
		ticket_id.simple(),
		attachment_id.simple()
	)
}

pub(super) fn queued_key(contact_id: Uuid) -> String {
	format!(
		"support/queued/{}/{}",
		contact_id.simple(),
		Uuid::now_v7().simple()
	)
}

#[derive(Default)]
pub(super) struct Claimed {
	pub(super) added: Vec<support_attachments::Model>,
	pub(super) wrong_type: Vec<String>,
	pub(super) over_daily: Vec<(String, DateTime<Utc>)>,
	pub(super) missing: usize,
	pub(super) cleanup: Vec<String>,
	pub(super) written: Vec<String>
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredFile {
	pub(super) s3_key: String,
	pub(super) file_name: String,
	pub(super) content_type: String,
	pub(super) size_bytes: i64,
	pub(super) kind: SupportAttachmentKind,
	pub(super) redacted: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) redaction_version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) discord_channel_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) discord_attachment_id: Option<String>
}

pub(super) struct Stashed {
	pub(super) entries: Vec<Entry>,
	pub(super) cleanup: Vec<String>
}

enum Taken {
	Ready(support_uploads::Model, Prepared),
	WrongType(support_uploads::Model),
	Missing(Option<support_uploads::Model>)
}

#[derive(FromQueryResult)]
struct Total {
	total: Option<i64>
}

fn holds_storage() -> Condition {
	Condition::any()
		.add(support_attachments::Column::S3Key.is_not_null())
		.add(support_attachments::Column::GoneAt.is_null())
}

pub(super) async fn used_today(
	db: &impl ConnectionTrait,
	message: &support_messages::Model
) -> Result<u64, DbErr> {
	match (message.awaiting_choice, message.choice_id) {
		(true, Some(choice_id)) => Ok(held_today(db, choice_id)
			.await?
			.iter()
			.map(|row| row.size_bytes.max(0) as u64)
			.sum()),
		(true, None) => Ok(0),
		(false, _) => stored_today(db, message.ticket_id).await
	}
}

async fn held_today(
	db: &impl ConnectionTrait,
	choice_id: Uuid
) -> Result<Vec<support_attachments::Model>, DbErr> {
	let since = Utc::now() - TimeDelta::days(1);
	let held = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::ChoiceId.eq(choice_id))
		.filter(support_messages::Column::AwaitingChoice.eq(true))
		.into_query();
	SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.in_subquery(held))
		.filter(support_attachments::Column::Storage.eq(SupportAttachmentStorage::Stored))
		.filter(holds_storage())
		.filter(support_attachments::Column::CreatedAt.gt(since))
		.order_by_asc(support_attachments::Column::MessageId)
		.order_by_asc(support_attachments::Column::Id)
		.all(db)
		.await
}

pub(super) async fn over_daily_held(
	db: &impl ConnectionTrait,
	choice_id: Uuid,
	held_on: Uuid,
	ticket_id: Uuid,
	limit: u64
) -> Result<Vec<support_attachments::Model>, DbErr> {
	let held = held_today(db, choice_id).await?;
	if held.is_empty() {
		return Ok(Vec::new());
	}
	let size = |row: &support_attachments::Model| row.size_bytes.max(0) as u64;
	let mut used = stored_today(db, ticket_id).await?;
	if held_on == ticket_id {
		used = used.saturating_sub(held.iter().map(size).sum());
	}
	let mut over = Vec::new();
	for row in held {
		if used + size(&row) > daily_cap(&row.file_name, limit) {
			over.push(row);
		} else {
			used += size(&row);
		}
	}
	Ok(over)
}

pub(super) async fn stored_today(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<u64, DbErr> {
	let since = Utc::now() - TimeDelta::days(1);
	let messages = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.into_query();
	let total = SupportAttachments::find()
		.select_only()
		.column_as(
			Expr::col(support_attachments::Column::SizeBytes)
				.sum()
				.cast_as(Alias::new("bigint")),
			"total"
		)
		.filter(support_attachments::Column::MessageId.in_subquery(messages))
		.filter(support_attachments::Column::Storage.eq(SupportAttachmentStorage::Stored))
		.filter(holds_storage())
		.filter(support_attachments::Column::CreatedAt.gt(since))
		.into_model::<Total>()
		.one(db)
		.await?
		.and_then(|row| row.total)
		.unwrap_or(0);
	Ok(total.max(0) as u64)
}

pub(super) async fn daily_frees_at(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	needed: u64,
	limit: u64,
	skip: Option<Uuid>
) -> Result<DateTime<Utc>, DbErr> {
	let now = Utc::now();
	let window = TimeDelta::days(1);
	let messages = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.into_query();
	let mut stored = SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.in_subquery(messages))
		.filter(support_attachments::Column::Storage.eq(SupportAttachmentStorage::Stored))
		.filter(holds_storage())
		.filter(support_attachments::Column::CreatedAt.gt(now - window))
		.order_by_asc(support_attachments::Column::CreatedAt);
	if let Some(id) = skip {
		stored = stored.filter(support_attachments::Column::Id.ne(id));
	}
	let rows = stored.all(db).await?;
	let size = |row: &support_attachments::Model| row.size_bytes.max(0) as u64;
	let mut used: u64 = rows.iter().map(size).sum();
	for row in &rows {
		used = used.saturating_sub(size(row));
		if used + needed <= limit {
			return Ok(row.created_at.with_timezone(&Utc) + window);
		}
	}
	Ok(now + window)
}

async fn take_upload(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	settings: &SupportSettings,
	contact_id: Uuid,
	id: Uuid
) -> SupportResult<Taken> {
	let expired = Utc::now() - TimeDelta::from_std(UPLOAD_TTL).unwrap_or_default();
	let Some(upload) = SupportUploads::find_by_id(id)
		.filter(support_uploads::Column::ContactId.eq(contact_id))
		.filter(support_uploads::Column::S3Key.not_like(format!("{STAFF_UPLOADS}%")))
		.filter(support_uploads::Column::CreatedAt.gt(expired))
		.one(db)
		.await?
	else {
		return Ok(Taken::Missing(None));
	};
	if SupportUploads::delete_by_id(upload.id)
		.exec(db)
		.await?
		.rows_affected
		== 0
	{
		return Ok(Taken::Missing(None));
	}
	sweepers::queue_purges(db, slice::from_ref(&upload.s3_key)).await?;
	let bytes = match bucket.get_object(&upload.s3_key).await {
		Ok(response) if response.status_code() == 200 => Some(response.to_vec()),
		Err(S3Error::HttpFailWithBody(404, _)) => None,
		Ok(response) => {
			tracing::warn!(
				status = response.status_code(),
				"couldn't read a support upload"
			);
			return Err(SupportError::Unavailable);
		}
		Err(error) => {
			tracing::warn!(error = %error, "couldn't read a support upload");
			return Err(SupportError::Unavailable);
		}
	};
	let Some(bytes) =
		bytes.filter(|bytes| {
			bytes.len() as u64 <= max_file_bytes(&upload.file_name, &settings.limits)
		})
	else {
		return Ok(Taken::Missing(Some(upload)));
	};
	Ok(match prepare(bytes, &upload.file_name).await? {
		Some(prepared) => Taken::Ready(upload, prepared),
		None => Taken::WrongType(upload)
	})
}

pub(super) async fn store_queued(
	bucket: &Bucket,
	contact_id: Uuid,
	prepared: &Prepared
) -> SupportResult<String> {
	let key = queued_key(contact_id);
	bucket
		.put_object_with_content_type(&key, &prepared.bytes, &prepared.content_type)
		.await?;
	Ok(key)
}

pub(super) async fn stash(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	settings: &SupportSettings,
	contact_id: Uuid,
	ids: &[Uuid]
) -> SupportResult<Stashed> {
	let mut stashed = Stashed {
		entries: Vec::new(),
		cleanup: Vec::new()
	};
	if let Err(error) =
		stash_into(db, bucket, settings, contact_id, ids, &mut stashed).await
	{
		remove_objects(bucket, &queue::entry_keys(&stashed.entries)).await;
		return Err(error);
	}
	Ok(stashed)
}

async fn stash_into(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	settings: &SupportSettings,
	contact_id: Uuid,
	ids: &[Uuid],
	stashed: &mut Stashed
) -> SupportResult<()> {
	for id in ids.iter().take(settings.limits.attachments_per_message) {
		match take_upload(db, bucket, settings, contact_id, *id).await? {
			Taken::Ready(upload, prepared) => {
				let s3_key = store_queued(bucket, contact_id, &prepared).await?;
				stashed.entries.push(Entry::Stored(StoredFile {
					s3_key,
					file_name: upload.file_name,
					size_bytes: prepared.bytes.len() as i64,
					kind: prepared.kind(upload.kind),
					content_type: prepared.content_type,
					redacted: prepared.redacted,
					redaction_version: upload.redaction_version,
					discord_channel_id: None,
					discord_attachment_id: None
				}));
				stashed.cleanup.push(upload.s3_key);
			}
			Taken::WrongType(upload) => {
				stashed.entries.push(Entry::WrongType(upload.file_name));
				stashed.cleanup.push(upload.s3_key);
			}
			Taken::Missing(upload) => {
				stashed.entries.push(Entry::Missing);
				stashed.cleanup.extend(upload.map(|upload| upload.s3_key));
			}
		}
	}
	Ok(())
}

pub(super) async fn attach_stored(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	message: &support_messages::Model,
	discord_message_id: Option<&str>,
	files: Vec<StoredFile>
) -> SupportResult<Claimed> {
	let mut claimed = Claimed::default();
	if files.is_empty() {
		return Ok(claimed);
	}
	let mut used_today = used_today(db, message).await?;
	for file in files {
		let size = file.size_bytes.max(0) as u64;
		let daily = daily_cap(&file.file_name, settings.limits.daily_ticket_bytes);
		if used_today + size > daily {
			let retry_at = daily_frees_at(
				db,
				message.ticket_id,
				size,
				daily,
				None
			)
			.await?;
			claimed.over_daily.push((file.file_name, retry_at));
			claimed.cleanup.push(file.s3_key);
			continue;
		}
		used_today += size;
		let row = SupportAttachments::insert(support_attachments::ActiveModel {
			id: Set(Uuid::now_v7()),
			message_id: Set(message.id),
			kind: Set(file.kind),
			storage: Set(SupportAttachmentStorage::Stored),
			s3_key: Set(Some(file.s3_key)),
			file_name: Set(file.file_name),
			content_type: Set(file.content_type),
			size_bytes: Set(size as i64),
			discord_channel_id: Set(file.discord_channel_id),
			discord_message_id: Set(discord_message_id.map(str::to_owned)),
			discord_attachment_id: Set(file.discord_attachment_id),
			redacted: Set(file.redacted),
			redaction_version: Set(file.redaction_version),
			created_at: Set(Utc::now().fixed_offset()),
			..Default::default()
		})
		.exec_with_returning(db)
		.await?;
		claimed.added.push(row);
	}
	Ok(claimed)
}

pub(super) async fn remove_objects(bucket: &Bucket, keys: &[String]) {
	for key in keys {
		match bucket.delete_object(key).await {
			Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => {}
			Err(error) =>
				tracing::warn!(error = %error, "couldn't delete a support file from storage"),
		}
	}
}

pub(super) async fn purge_cleanup(state: &ApiState, keys: &[String]) {
	if let Err(error) = sweepers::purge(state, keys).await {
		tracing::warn!(error = %error, "couldn't delete used support uploads");
	}
}

pub(super) async fn claim(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	settings: &SupportSettings,
	contact_id: Uuid,
	message: &support_messages::Model,
	ids: &[Uuid]
) -> SupportResult<Claimed> {
	let mut claimed = Claimed::default();
	if ids.is_empty() {
		return Ok(claimed);
	}
	if let Err(error) =
		claim_into(db, bucket, settings, contact_id, message, ids, &mut claimed).await
	{
		remove_objects(bucket, &claimed.written).await;
		return Err(error);
	}
	Ok(claimed)
}

async fn claim_into(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	settings: &SupportSettings,
	contact_id: Uuid,
	message: &support_messages::Model,
	ids: &[Uuid],
	claimed: &mut Claimed
) -> SupportResult<()> {
	let mut used_today = stored_today(db, message.ticket_id).await?;
	for id in ids.iter().take(settings.limits.attachments_per_message) {
		let (upload, prepared) =
			match take_upload(db, bucket, settings, contact_id, *id).await? {
				Taken::Ready(upload, prepared) => (upload, prepared),
				Taken::WrongType(upload) => {
					claimed.wrong_type.push(upload.file_name);
					claimed.cleanup.push(upload.s3_key);
					continue;
				}
				Taken::Missing(upload) => {
					claimed.missing += 1;
					claimed.cleanup.extend(upload.map(|upload| upload.s3_key));
					continue;
				}
			};
		claimed.cleanup.push(upload.s3_key);
		let size = prepared.bytes.len() as u64;
		let daily = daily_cap(&upload.file_name, settings.limits.daily_ticket_bytes);
		if used_today + size > daily {
			let retry_at = daily_frees_at(
				db,
				message.ticket_id,
				size,
				daily,
				None
			)
			.await?;
			claimed.over_daily.push((upload.file_name, retry_at));
			continue;
		}
		let attachment_id = Uuid::now_v7();
		let key = stored_key(message.ticket_id, attachment_id);
		bucket
			.put_object_with_content_type(&key, &prepared.bytes, &prepared.content_type)
			.await?;
		claimed.written.push(key.clone());
		used_today += size;
		let row = SupportAttachments::insert(support_attachments::ActiveModel {
			id: Set(attachment_id),
			message_id: Set(message.id),
			kind: Set(prepared.kind(upload.kind)),
			storage: Set(SupportAttachmentStorage::Stored),
			s3_key: Set(Some(key)),
			file_name: Set(upload.file_name),
			content_type: Set(prepared.content_type),
			size_bytes: Set(size as i64),
			redacted: Set(prepared.redacted),
			redaction_version: Set(upload.redaction_version),
			created_at: Set(Utc::now().fixed_offset()),
			..Default::default()
		})
		.exec_with_returning(db)
		.await?;
		claimed.added.push(row);
	}
	Ok(())
}

pub(super) fn claim_notes(claimed: &Claimed, settings: &SupportSettings) -> Vec<String> {
	let mut notes = Vec::new();
	if !claimed.wrong_type.is_empty() {
		notes.push(copy::wrong_types(&claimed.wrong_type, claimed.added.len()));
	}
	for (file, retry_at) in &claimed.over_daily {
		notes.push(copy::daily_bytes(
			daily_cap(file, settings.limits.daily_ticket_bytes),
			file,
			&copy::plain_time(*retry_at)
		));
	}
	if claimed.missing > 0 {
		notes.push(copy::files_missing(claimed.missing));
	}
	notes
}

pub(in crate::api) fn spawn_upload_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(SWEEP_INTERVAL);
		loop {
			interval.tick().await;
			if let Err(error) = sweep_uploads(&state).await {
				tracing::warn!(error = %error, "couldn't sweep support uploads");
			}
		}
	});
}

async fn sweep_uploads(state: &ApiState) -> SupportResult<()> {
	let expired = Utc::now() - TimeDelta::from_std(UPLOAD_TTL).unwrap_or_default();
	let stale = SupportUploads::find()
		.filter(support_uploads::Column::CreatedAt.lte(expired))
		.limit(500)
		.all(&state.database)
		.await?;
	for upload in stale {
		match state.s3_bucket.delete_object(&upload.s3_key).await {
			Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => {}
			Err(error) => {
				tracing::warn!(error = %error, "couldn't delete a support upload from storage");
				continue;
			}
		}
		SupportUploads::delete_by_id(upload.id)
			.exec(&state.database)
			.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use entities::sea_orm_active_enums::SupportAttachmentKind;

	use super::{
		MAX_VIDEO_BYTES,
		Sniffed,
		accepted_name,
		clean_name,
		daily_cap,
		kind_for,
		max_file_bytes,
		reference_cap,
		sniff
	};
	use crate::api::support::settings::SupportLimitSettings;

	#[test]
	fn names_are_checked_by_extension() {
		assert!(accepted_name("latest.log"));
		assert!(accepted_name("Screenshot.JPEG"));
		assert!(!accepted_name("mods.zip"));
		assert!(!accepted_name("noextension"));
	}

	#[test]
	fn names_lose_paths_and_control_characters() {
		assert_eq!(clean_name("C:\\logs\\latest.log"), "latest.log");
		assert_eq!(clean_name("../../etc/pa\nss.txt"), "pass.txt");
	}

	#[test]
	fn types_are_sniffed_not_trusted() {
		assert_eq!(
			sniff(b"\x89PNG\r\n\x1a\nrest", "a.png"),
			Some(Sniffed::Image("image/png"))
		);
		assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest", "a.jpg"), None);
		assert_eq!(
			sniff(b"[12:00:00] hello", "latest.log"),
			Some(Sniffed::Text)
		);
		assert_eq!(sniff(b"PK\x03\x04", "latest.log"), Some(Sniffed::Text));
		assert_eq!(sniff(b"bin\0ary", "latest.log"), None);
		assert_eq!(
			sniff(b"RIFF1234WEBPVP8 ", "a.webp"),
			Some(Sniffed::Image("image/webp"))
		);
	}

	#[test]
	fn short_videos_are_accepted_as_media() {
		let mp4 = b"\0\0\0\x18ftypisom\0\0\x02\0";
		let webm = b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81";
		assert!(accepted_name("clip.MP4"));
		assert!(accepted_name("clip.mov"));
		assert!(accepted_name("clip.webm"));
		assert!(!accepted_name("clip.avi"));
		assert!(!accepted_name("clip.mkv"));
		assert_eq!(sniff(mp4, "clip.mp4"), Some(Sniffed::Video("video/mp4")));
		assert_eq!(
			sniff(b"\0\0\0\x14ftypqt  ", "clip.mov"),
			Some(Sniffed::Video("video/quicktime"))
		);
		assert_eq!(sniff(webm, "clip.webm"), Some(Sniffed::Video("video/webm")));
		assert_eq!(sniff(webm, "clip.mp4"), None);
		assert_eq!(sniff(mp4, "latest.log"), None);
		assert_eq!(sniff(b"[12:00:00] hello", "clip.mp4"), None);
		assert_eq!(
			kind_for("clip.mp4", Sniffed::Video("video/mp4")),
			SupportAttachmentKind::Screenshot
		);
	}

	#[test]
	fn videos_get_a_50_mb_cap_and_other_files_keep_theirs() {
		let limits = SupportLimitSettings::default();
		for name in ["clip.mp4", "clip.mov", "clip.webm"] {
			assert_eq!(max_file_bytes(name, &limits), 50 * 1024 * 1024);
			assert!(reference_cap(name, &limits) >= MAX_VIDEO_BYTES);
			assert_eq!(
				daily_cap(name, limits.daily_ticket_bytes),
				MAX_VIDEO_BYTES
			);
		}
		for name in ["latest.log", "shot.png", "clip.avi"] {
			assert_eq!(max_file_bytes(name, &limits), limits.max_stored_file_bytes);
			assert_eq!(reference_cap(name, &limits), limits.max_reference_bytes);
			assert_eq!(
				daily_cap(name, limits.daily_ticket_bytes),
				limits.daily_ticket_bytes
			);
		}
	}
}
