use std::time::Duration;

use aide::transform::TransformOperation;
use axum::{
	extract::{Path, State},
	http::{HeaderValue, header},
	response::{IntoResponse, Response}
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAttachmentStorage, SupportDeliveryKind},
	support_attachments,
	support_tickets
};
use s3::error::S3Error;
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		attachments,
		contacts,
		deliveries,
		discord::{self, FetchError},
		read_log::{self, Reach},
		redaction,
		rules,
		staff::access::{Need, ReadGate, StaffGate},
		stream::{AckOutcome, FORBIDDEN},
		tickets
	}
};

const REFRESH_WAIT: Duration = Duration::from_secs(10);
const EXPIRY_MARGIN: TimeDelta = TimeDelta::minutes(5);

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AttachmentPath {
	id: Uuid
}

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAttachmentContent")
		.summary("A ticket attachment's file, redacted")
		.description(
			"Stored files come from storage; files kept as Discord references are \
			 fetched from Discord on each call. Anything that isn't a PNG, JPEG, GIF or \
			 WebP image is served as redacted text, whatever its name says. `410 gone` \
			 once the file is gone, `503 bot_offline` when a Discord link needs \
			 refreshing and the bot service is down, `502 forbidden` when Discord \
			 refuses the bot access to that channel, `409 not_ready` while a Discord \
			 file is still being copied. Requires `VIEW_SUPPORT`, or `SUPPORT_DEV` on a \
			 ticket the maintainer can see."
		)
		.tag("support")
}

fn gone_message(storage: SupportAttachmentStorage) -> &'static str {
	match storage {
		SupportAttachmentStorage::DiscordRef => "This file is no longer on Discord",
		SupportAttachmentStorage::Stored => "This file is no longer available"
	}
}

pub(in crate::api::support) fn image_type(bytes: &[u8]) -> Option<&'static str> {
	if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
		Some("image/png")
	} else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
		Some("image/jpeg")
	} else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
		Some("image/gif")
	} else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
		Some("image/webp")
	} else {
		None
	}
}

pub(super) async fn content(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Path(path): Path<AttachmentPath>
) -> SupportResult<Response> {
	state.support_runtime.cipher()?;
	let db = &state.database;
	let attachment = SupportAttachments::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let message = SupportMessages::find_by_id(attachment.message_id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = tickets::by_id(db, message.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Read).await?;
	read_log::panel_read(
		db,
		&staff,
		"GET /admin/support/attachments/{id}/content",
		Reach::One,
		[ticket.id]
	)
	.await;
	if attachment.gone_at.is_some() {
		return Err(SupportError::gone("gone", gone_message(attachment.storage)));
	}
	let bytes = match attachment.storage {
		SupportAttachmentStorage::Stored => stored_bytes(&state, &attachment).await?,
		SupportAttachmentStorage::DiscordRef => {
			let bytes = discord_bytes(&state, &ticket, attachment.clone()).await?;
			if attachment.parsed_at.is_none() {
				rules::spawn_for_messages(&state, ticket.id, vec![attachment.message_id]);
			}
			bytes
		}
	};
	let media = image_type(&bytes).or_else(|| {
		attachments::extension(&attachment.file_name)
			.and_then(|extension| attachments::video_type(&bytes, &extension))
	});
	let (bytes, content_type) = match media {
		Some(content_type) => (bytes, content_type),
		None => (
			redaction::redact_file(String::from_utf8_lossy(&bytes).into_owned())
				.await?
				.into_bytes(),
			"text/plain; charset=utf-8"
		)
	};
	let mut response = bytes.into_response();
	let headers = response.headers_mut();
	headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
	let file_name: String = attachment
		.file_name
		.chars()
		.filter(|character| {
			character.is_ascii_graphic() && *character != '"' && *character != '\\'
		})
		.collect();
	if let Ok(value) = HeaderValue::from_str(&format!("inline; filename=\"{file_name}\""))
	{
		headers.insert(header::CONTENT_DISPOSITION, value);
	}
	headers.insert(
		header::X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static("nosniff")
	);
	headers.insert(
		header::CACHE_CONTROL,
		HeaderValue::from_static("private, no-store")
	);
	headers.insert(
		header::CONTENT_SECURITY_POLICY,
		HeaderValue::from_static("default-src 'none'; sandbox")
	);
	Ok(response)
}

pub(in crate::api) async fn stored_bytes(
	state: &ApiState,
	attachment: &support_attachments::Model
) -> SupportResult<Vec<u8>> {
	let Some(key) = attachment.s3_key.as_deref() else {
		return Err(SupportError::conflict(
			"not_ready",
			"This file is still being copied from Discord. Try again in a minute."
		));
	};
	match state.s3_bucket.get_object(key).await {
		Ok(object) if object.status_code() == 200 => Ok(object.to_vec()),
		Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => Err(SupportError::gone(
			"gone",
			gone_message(SupportAttachmentStorage::Stored)
		)),
		Err(error) => Err(error.into())
	}
}

pub(in crate::api) fn expired(attachment: &support_attachments::Model) -> bool {
	attachment
		.discord_url_expires_at
		.is_none_or(|at| at.with_timezone(&Utc) <= Utc::now() + EXPIRY_MARGIN)
}

pub(in crate::api) async fn discord_bytes(
	state: &ApiState,
	ticket: &support_tickets::Model,
	mut attachment: support_attachments::Model
) -> SupportResult<Vec<u8>> {
	let mut refreshed = false;
	if expired(&attachment) {
		attachment = refresh(state, ticket, attachment).await?;
		refreshed = true;
	}
	loop {
		let cipher = state.support_runtime.cipher()?;
		let url = cipher
			.decrypt_opt(attachment.discord_url.as_deref())?
			.ok_or_else(|| {
				SupportError::gone("gone", gone_message(attachment.storage))
			})?;
		let cap = state.settings.get().support.limits.max_reference_bytes;
		match discord::download(state.support_runtime.discord_fetch(), &url, cap).await {
			Ok(bytes) => return Ok(bytes),
			Err(FetchError::Status(403 | 404)) if !refreshed => {
				attachment = refresh(state, ticket, attachment).await?;
				refreshed = true;
			}
			Err(FetchError::Status(403 | 404)) => {
				mark_gone(state, &attachment).await?;
				return Err(SupportError::gone("gone", gone_message(attachment.storage)));
			}
			Err(error) => {
				tracing::debug!(error = %error, "couldn't fetch a Discord file for staff");
				return Err(SupportError::BadGateway(
					"Discord didn't send the file. Try again in a minute.".to_owned()
				));
			}
		}
	}
}

async fn mark_gone(
	state: &ApiState,
	attachment: &support_attachments::Model
) -> SupportResult<()> {
	SupportAttachments::update_many()
		.col_expr(
			support_attachments::Column::GoneAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(support_attachments::Column::Id.eq(attachment.id))
		.filter(support_attachments::Column::GoneAt.is_null())
		.exec(&state.database)
		.await?;
	Ok(())
}

async fn refresh(
	state: &ApiState,
	ticket: &support_tickets::Model,
	attachment: support_attachments::Model
) -> SupportResult<support_attachments::Model> {
	let hub = state.support_runtime.stream();
	if !hub.connected() {
		return Err(SupportError::BotOffline);
	}
	let (Some(channel_id), Some(discord_message_id)) = (
		attachment.discord_channel_id.as_deref(),
		attachment.discord_message_id.as_deref()
	) else {
		return Err(SupportError::gone("gone", gone_message(attachment.storage)));
	};
	let contact = contacts::by_id(&state.database, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let delivery_id = Uuid::now_v7();
	let ack = hub.expect_ack(delivery_id);
	deliveries::enqueue_with_id(
		&state.database,
		delivery_id,
		contact.discord_user_id.as_deref(),
		SupportDeliveryKind::Refresh,
		json!({ "dm_channel_id": channel_id, "discord_message_id": discord_message_id }),
		Some(ticket.id),
		Some(attachment.message_id)
	)
	.await?;
	match ack.wait(REFRESH_WAIT).await {
		Some(AckOutcome::Sent { .. }) => {}
		Some(AckOutcome::Failed { error }) if error == FORBIDDEN => {
			return Err(SupportError::DiscordRefused);
		}
		Some(AckOutcome::Failed { .. }) | None => {
			let current = SupportAttachments::find_by_id(attachment.id)
				.one(&state.database)
				.await?
				.ok_or(SupportError::NotFound)?;
			if current.gone_at.is_some() {
				return Err(SupportError::gone("gone", gone_message(current.storage)));
			}
			return Err(SupportError::BotOffline);
		}
	}
	let current = SupportAttachments::find_by_id(attachment.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	if current.gone_at.is_some() {
		return Err(SupportError::gone("gone", gone_message(current.storage)));
	}
	Ok(current)
}
