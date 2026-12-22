use std::collections::HashMap;

use aide::{
	generate::GenContext,
	openapi::Operation,
	operation::OperationInput,
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{FromRequestParts, Path, Query, State},
	http::{StatusCode, header, request::Parts},
	response::{IntoResponse, Response}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentKind,
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportIssueState,
		SupportReadVia,
		SupportResolution
	},
	support_attachments,
	support_events,
	support_issues,
	support_messages,
	support_regression_cases,
	support_ticket_issues,
	support_tickets
};
use s3::error::S3Error;
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	SqlErr,
	Statement,
	prelude::Json as JsonValue,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		api_tokens::TOKEN_HEADER,
		permissions::perm,
		support::{
			SupportError,
			SupportResult,
			agent::{AgentCaller, tickets::matching_issue},
			read_log,
			redaction,
			requests,
			staff::{
				access::{APPEAL, ManageGate, Need, StaffGate, StatsGate},
				attachments::{discord_bytes, stored_bytes},
				views::user_names
			},
			sweepers::{purge, queue_purges},
			tickets
		}
	},
	utils::encryption::MessageCipher
};

const PAGE: u64 = 50;
const MAX_MESSAGES: u64 = 50;
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
const CLIP_MARKER: &str = "\n\n[... middle of the file cut to fit 8 MB ...]\n\n";
const MAX_TEXT: usize = 2_000;
const MAX_LABEL: usize = 100;
const SWEEP_BATCH: u64 = 500;
const EXPORT_ROUTE: &str = "GET /admin/support/regression-cases/export";
const LIST_ROUTE: &str = "GET /admin/support/regression-cases";
const WRONG: &str = "wrong";
const HARMFUL: &str = "harmful";
const REFRESH_EXPIRY: &str =
	"UPDATE support_regression_cases c SET expires_at = t.closed_at + \
	 make_interval(days => $1) FROM support_tickets t WHERE c.ticket_id = t.id AND \
	 c.expires_at IS DISTINCT FROM t.closed_at + make_interval(days => $1)";
const EXPIRE_ORPHANS: &str =
	"UPDATE support_regression_cases SET expires_at = created_at + make_interval(days => \
	 $1) WHERE ticket_id IS NULL AND expires_at IS NULL";
const GITHUB_ISSUE_BEFORE: &str =
	"SELECT 1 AS found FROM github_issues g JOIN github_repos r ON r.id = g.repo_id \
	 WHERE lower(r.full_name) = lower($1) AND g.number = $2 AND g.github_created_at < $3";

type AdminGate = StaffGate<{ perm::ADMINISTRATOR }>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum RootCause {
	OursBug,
	ThirdPartyMod,
	Competitor,
	UserError,
	Perf,
	Environment,
	Spam,
	NotSupport,
	Duplicate,
	Unclear
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub(super) struct Expected {
	root_cause: RootCause,
	resolution: SupportResolution,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	resolution_detail: Option<String>,
	handoff: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	handoff_reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	notes: Option<String>
}

impl Expected {
	fn cleaned(self) -> SupportResult<Self> {
		let text = |field: &str, value: Option<String>, max: usize| match value
			.map(|value| value.trim().to_owned())
		{
			Some(value) if value.is_empty() => Ok(None),
			Some(value) if value.chars().count() > max => Err(SupportError::invalid(
				format!("{field} can be at most {max} characters")
			)),
			other => Ok(other)
		};
		Ok(Self {
			resolution_detail: text(
				"resolution_detail",
				self.resolution_detail,
				MAX_LABEL
			)?,
			handoff_reason: text("handoff_reason", self.handoff_reason, MAX_LABEL)?,
			notes: text("notes", self.notes, MAX_TEXT)?,
			..self
		})
	}

	fn dataset(&self) -> Value {
		let mut value = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
		if let Value::Object(fields) = &mut value {
			fields.insert("resolutions".to_owned(), json!([self.resolution]));
			fields.insert("human_only".to_owned(), json!(self.handoff));
			if self.resolution == SupportResolution::ThirdPartyMod
				&& let Some(detail) = &self.resolution_detail
			{
				fields.insert("mod_name".to_owned(), json!(detail));
			}
		}
		value
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CaseBody {
	expected: Expected
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ReviewPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CasePath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ListQuery {
	cursor: Option<Uuid>
}

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::api) struct StoredMessage {
	pub(in crate::api) content: String,
	pub(in crate::api) at: DateTime<FixedOffset>,
	#[serde(default)]
	pub(in crate::api) attachments: Vec<Uuid>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::api) struct StoredFile {
	pub(in crate::api) id: Uuid,
	pub(in crate::api) kind: SupportAttachmentKind,
	pub(in crate::api) file_name: String,
	pub(in crate::api) s3_key: String,
	pub(in crate::api) size_bytes: usize
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CaseView {
	id: Uuid,
	review_id: Option<Uuid>,
	ticket_id: Option<Uuid>,
	number: Option<i64>,
	title: Option<String>,
	category: Option<String>,
	expected: Value,
	messages: usize,
	attachments: usize,
	created_by: Option<i32>,
	created_by_name: Option<String>,
	created_at: DateTime<FixedOffset>,
	expires_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CaseList {
	items: Vec<CaseView>,
	total: u64,
	next_cursor: Option<Uuid>
}

fn unexpired() -> Condition {
	Condition::any()
		.add(support_regression_cases::Column::ExpiresAt.is_null())
		.add(support_regression_cases::Column::ExpiresAt.gt(Utc::now().fixed_offset()))
}

fn files_of(case: &support_regression_cases::Model) -> Vec<StoredFile> {
	serde_json::from_value(case.attachments.clone()).unwrap_or_default()
}

fn keys_of(case: &support_regression_cases::Model) -> Vec<String> {
	files_of(case).into_iter().map(|file| file.s3_key).collect()
}

fn message_count(case: &support_regression_cases::Model) -> usize {
	case.first_messages
		.get("count")
		.and_then(Value::as_u64)
		.and_then(|count| usize::try_from(count).ok())
		.unwrap_or_default()
}

fn short(text: &str) -> Option<String> {
	let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
	let mut title: String = line.chars().take(MAX_LABEL).collect();
	if line.chars().count() > MAX_LABEL {
		title.push('\u{2026}');
	}
	Some(title)
}

fn first_line(
	cipher: Option<&MessageCipher>,
	case: &support_regression_cases::Model
) -> Option<String> {
	let sealed = case.first_messages.get("messages")?;
	let messages: Vec<StoredMessage> =
		serde_json::from_value(cipher?.decrypt_json(sealed).ok()?).ok()?;
	messages.iter().find_map(|message| short(&message.content))
}

async fn views(
	db: &impl ConnectionTrait,
	cipher: Option<&MessageCipher>,
	rows: Vec<support_regression_cases::Model>
) -> Result<Vec<CaseView>, DbErr> {
	let ticket_ids: Vec<Uuid> = rows.iter().filter_map(|row| row.ticket_id).collect();
	let tickets: HashMap<Uuid, support_tickets::Model> = if ticket_ids.is_empty() {
		HashMap::new()
	} else {
		SupportTickets::find()
			.filter(support_tickets::Column::Id.is_in(ticket_ids))
			.all(db)
			.await?
			.into_iter()
			.map(|ticket| (ticket.id, ticket))
			.collect()
	};
	let names = user_names(db, rows.iter().filter_map(|row| row.created_by)).await?;
	Ok(rows
		.into_iter()
		.map(|row| {
			let ticket = row.ticket_id.and_then(|id| tickets.get(&id));
			CaseView {
				id: row.id,
				review_id: row.review_id,
				ticket_id: row.ticket_id,
				number: ticket.map(|ticket| ticket.number),
				title: ticket
					.and_then(|ticket| short(&redaction::redact(&ticket.subject)))
					.or_else(|| first_line(cipher, &row)),
				category: ticket.and_then(|ticket| ticket.category.clone()),
				messages: message_count(&row),
				attachments: files_of(&row).len(),
				expected: row.expected.clone(),
				created_by: row.created_by,
				created_by_name: row.created_by.and_then(|id| names.get(&id)).cloned(),
				created_at: row.created_at,
				expires_at: row.expires_at
			}
		})
		.collect())
}

async fn reviewed_until(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	message_id: Option<i64>,
	reviewed_at: DateTime<FixedOffset>
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	if let Some(id) = message_id
		&& let Some(message) = SupportMessages::find_by_id(id).one(db).await?
	{
		return Ok(Some(message.created_at));
	}
	Ok(SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::CreatedAt.lte(reviewed_at))
		.order_by_desc(support_messages::Column::CreatedAt)
		.one(db)
		.await?
		.map(|message| message.created_at))
}

fn looks_like_image(bytes: &[u8]) -> bool {
	bytes.starts_with(b"\x89PNG") || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
}

fn clip(text: String) -> String {
	if text.len() <= MAX_FILE_BYTES {
		return text;
	}
	let keep = (MAX_FILE_BYTES - CLIP_MARKER.len()) / 2;
	let mut head = keep;
	while !text.is_char_boundary(head) {
		head -= 1;
	}
	let mut tail = text.len() - keep;
	while !text.is_char_boundary(tail) {
		tail += 1;
	}
	format!("{}{CLIP_MARKER}{}", &text[..head], &text[tail..])
}

async fn copy_files(
	state: &ApiState,
	ticket: &support_tickets::Model,
	case_id: Uuid,
	attachments: Vec<support_attachments::Model>
) -> SupportResult<Vec<StoredFile>> {
	let mut stored: Vec<StoredFile> = Vec::new();
	let mut failed = false;
	for attachment in attachments {
		let bytes = match attachment.storage {
			SupportAttachmentStorage::Stored => stored_bytes(state, &attachment).await,
			SupportAttachmentStorage::DiscordRef =>
				discord_bytes(state, ticket, attachment.clone()).await,
		};
		let bytes = match bytes {
			Ok(bytes) if !looks_like_image(&bytes) => bytes,
			Ok(_) => continue,
			Err(error) => {
				tracing::warn!(%error, attachment = %attachment.id, "couldn't copy a file into the regression set");
				failed = true;
				break;
			}
		};
		let text = String::from_utf8_lossy(&bytes).into_owned();
		let text = match redaction::redact_file(text).await {
			Ok(text) => clip(text),
			Err(error) => {
				tracing::warn!(%error, attachment = %attachment.id, "couldn't redact a regression file");
				failed = true;
				break;
			}
		};
		let key = format!(
			"support/regression/{}/{}",
			case_id.simple(),
			attachment.id.simple()
		);
		if let Err(error) = state
			.s3_bucket
			.put_object_with_content_type(
				&key,
				text.as_bytes(),
				"text/plain; charset=utf-8"
			)
			.await
		{
			tracing::warn!(%error, attachment = %attachment.id, "couldn't store a regression file");
			failed = true;
			break;
		}
		stored.push(StoredFile {
			id: attachment.id,
			kind: attachment.kind,
			file_name: attachment.file_name,
			s3_key: key,
			size_bytes: text.len()
		});
	}
	if failed {
		let keys: Vec<String> = stored.into_iter().map(|file| file.s3_key).collect();
		queue_purges(&state.database, &keys).await?;
		purge(state, &keys).await?;
		return Err(SupportError::conflict(
			"files_unavailable",
			"Couldn't copy the player's files into the regression set. Try again."
		));
	}
	Ok(stored)
}

pub(super) fn add_doc(op: TransformOperation) -> TransformOperation {
	op.id("addSupportRegressionCase")
		.summary("Add a reviewed reply to the regression set")
		.description(
			"Only on a review with verdict `wrong` or `harmful`. Saves the contact's \
			 last 50 messages up to the reviewed reply (the flagged reply, else the \
			 agent's last reply before the review), redacted and encrypted, redacted \
			 copies of their log and text files, the ticket's `client_info` (left out \
			 when a \
			 file sent for a request after the reply may have changed it) and \
			 `log_summary` (left out when it came from a later message), the \
			 `matching_issue` the agent would see for that log summary (as on the \
			 agent's ticket, else null), and `expected`: \
			 `root_cause` (one of the eval's root causes), \
			 `resolution`, optional `resolution_detail` (the mod's name for \
			 `third_party_mod`), `handoff` with an optional `handoff_reason`, and \
			 optional `notes`. The case is kept until 365 days after the ticket closed \
			 (`support.retention.closed_ticket_days`), and the deletion job removes it \
			 with the contact. `409 verdict_required` before the review is marked wrong \
			 or harmful, `409 exists` when the review already has a case, `422 \
			 no_messages` when the contact wrote nothing before the reply, `409 \
			 files_unavailable` when one of their files couldn't be copied (nothing is \
			 saved), `409 files_expired` when files they sent before the reply were \
			 already deleted. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn add(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<ReviewPath>,
	Json(body): Json<CaseBody>
) -> SupportResult<(StatusCode, Json<CaseView>)> {
	let cipher = state.support_runtime.cipher()?;
	let expected = body.expected.cleaned()?;
	let settings = state.settings.get();
	let db = &state.database;
	let review = SupportReviews::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = tickets::by_id(db, review.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Manage).await?;
	if !matches!(review.verdict.as_deref(), Some(WRONG | HARMFUL)) {
		return Err(SupportError::conflict(
			"verdict_required",
			"Mark the review wrong or harmful first"
		));
	}
	let taken = SupportRegressionCases::find()
		.filter(support_regression_cases::Column::ReviewId.eq(review.id))
		.count(db)
		.await?;
	if taken > 0 {
		return Err(exists());
	}
	let until =
		reviewed_until(db, ticket.id, review.message_id, review.created_at).await?;
	let mut select = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null());
	if let Some(until) = until {
		select = select.filter(support_messages::Column::CreatedAt.lt(until));
	}
	let mut messages = select
		.order_by_desc(support_messages::Column::CreatedAt)
		.order_by_desc(support_messages::Column::Id)
		.limit(MAX_MESSAGES)
		.all(db)
		.await?;
	messages.reverse();
	if messages.is_empty() {
		return Err(SupportError::unprocessable(
			"no_messages",
			"The player wrote nothing before this reply"
		));
	}
	let message_ids: Vec<i64> = messages.iter().map(|message| message.id).collect();
	let log_summary = ticket.log_summary.clone().filter(|summary| {
		summary
			.get("message_id")
			.and_then(Value::as_i64)
			.is_some_and(|id| message_ids.contains(&id))
	});
	let attachments = SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.is_in(message_ids))
		.filter(support_attachments::Column::Kind.ne(SupportAttachmentKind::Screenshot))
		.order_by_asc(support_attachments::Column::CreatedAt)
		.all(db)
		.await?;
	let summarized = log_summary
		.as_ref()
		.and_then(|summary| summary.get("attachment_id"))
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok());
	let log_missing = summarized
		.is_some_and(|id| !attachments.iter().any(|attachment| attachment.id == id));
	if log_missing
		|| attachments
			.iter()
			.any(|attachment| attachment.gone_at.is_some())
	{
		return Err(SupportError::conflict(
			"files_expired",
			"The player's files from before this reply have been deleted, so this case \
			 can't be replayed."
		));
	}
	let client_info = match until {
		Some(until) if info_changed_after(db, ticket.id, until).await? => None,
		_ => ticket.client_info.clone()
	};
	let matching_issue = matching_before(
		db,
		ticket.id,
		until.unwrap_or(review.created_at),
		log_summary.as_ref(),
		&settings.support.github_repos
	)
	.await?;
	let owners: HashMap<Uuid, i64> = attachments
		.iter()
		.map(|attachment| (attachment.id, attachment.message_id))
		.collect();
	let mut texts = Vec::with_capacity(messages.len());
	for message in &messages {
		texts.push(redaction::redact(&cipher.decrypt(&message.content)?));
	}
	let case_id = Uuid::now_v7();
	let files = copy_files(&state, &ticket, case_id, attachments).await?;
	let stored: Vec<StoredMessage> = messages
		.iter()
		.zip(texts)
		.map(|(message, content)| StoredMessage {
			content,
			at: message.created_at,
			attachments: files
				.iter()
				.filter(|file| owners.get(&file.id) == Some(&message.id))
				.map(|file| file.id)
				.collect()
		})
		.collect();
	let plain = serde_json::to_value(&stored)
		.map_err(|error| SupportError::internal(error.to_string()))?;
	let sealed = json!({
		"count": stored.len(),
		"messages": cipher.encrypt_json(&plain),
	});
	let keys: Vec<String> = files.iter().map(|file| file.s3_key.clone()).collect();
	let now = Utc::now().fixed_offset();
	let expires_at = ticket.closed_at.map(|closed| {
		closed + TimeDelta::days(i64::from(settings.support.retention.closed_ticket_days))
	});
	let inserted = support_regression_cases::ActiveModel {
		id: Set(case_id),
		review_id: Set(Some(review.id)),
		ticket_id: Set(Some(ticket.id)),
		contact_id: Set(ticket.contact_id),
		first_messages: Set(sealed),
		attachments: Set(serde_json::to_value(&files).unwrap_or_else(|_| json!([]))),
		client_info: Set(client_info),
		log_summary: Set(log_summary),
		expected: Set(serde_json::to_value(&expected).unwrap_or_else(|_| json!({}))),
		matching_issue: Set(matching_issue),
		created_by: Set(Some(staff.user.id)),
		created_at: Set(now),
		expires_at: Set(expires_at)
	}
	.insert(db)
	.await;
	let case = match inserted {
		Ok(case) => case,
		Err(error) => {
			queue_purges(db, &keys).await?;
			purge(&state, &keys).await?;
			return Err(match error.sql_err() {
				Some(SqlErr::UniqueConstraintViolation(_)) => exists(),
				_ => error.into()
			});
		}
	};
	tracing::info!(
		by = staff.user.id,
		case = %case.id,
		review = %review.id,
		"Added a reviewed reply to the regression set"
	);
	let view = views(db, Some(cipher), vec![case])
		.await?
		.pop()
		.ok_or_else(|| SupportError::internal("regression case view missing"))?;
	Ok((StatusCode::CREATED, Json(view)))
}

async fn matching_before(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	cutoff: DateTime<FixedOffset>,
	summary: Option<&Value>,
	repos: &[String]
) -> SupportResult<Option<Value>> {
	let links = SupportTicketIssues::find()
		.filter(support_ticket_issues::Column::TicketId.eq(ticket_id))
		.all(db)
		.await?;
	let earlier: Vec<Uuid> = links
		.iter()
		.filter(|link| link.created_at < cutoff)
		.map(|link| link.issue_id)
		.collect();
	if !earlier.is_empty()
		&& SupportIssues::find()
			.filter(support_issues::Column::Id.is_in(earlier))
			.filter(support_issues::Column::State.eq(SupportIssueState::Open))
			.filter(support_issues::Column::GoneAt.is_null())
			.count(db)
			.await? > 0
	{
		return Ok(None);
	}
	let Some(found) = matching_issue(db, ticket_id, summary, repos).await? else {
		return Ok(None);
	};
	let existed = match (found.issue_id, found.number) {
		(Some(issue_id), _) => {
			!links
				.iter()
				.any(|link| link.issue_id == issue_id && link.created_at >= cutoff)
				&& SupportIssues::find_by_id(issue_id)
					.one(db)
					.await?
					.is_some_and(|issue| issue.created_at < cutoff)
		}
		(None, Some(number)) => db
			.query_one(Statement::from_sql_and_values(
				DbBackend::Postgres,
				GITHUB_ISSUE_BEFORE,
				[found.repo.clone().into(), number.into(), cutoff.into()]
			))
			.await?
			.is_some(),
		(None, None) => false
	};
	Ok(existed
		.then(|| serde_json::to_value(found).ok())
		.flatten())
}

async fn info_changed_after(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	until: DateTime<FixedOffset>
) -> Result<bool, DbErr> {
	let later = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(requests::EVENT_KIND))
		.filter(support_events::Column::CreatedAt.gte(until))
		.filter(Expr::cust(
			"support_events.data->>'action' IN ('fulfilled', 'wrong_file')"
		))
		.count(db)
		.await?;
	Ok(later > 0)
}

fn exists() -> SupportError {
	SupportError::conflict("exists", "This review is already in the regression set")
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportRegressionCases")
		.summary("The regression set")
		.description(
			"Newest first, 50 at a time; pass `next_cursor` back as `cursor` for more. \
			 Each case carries its review and ticket (`null` once gone), a `title` (the \
			 ticket's subject, else the player's first line, redacted), the `expected` \
			 outcome, how many messages and files it holds, who added it and \
			 `expires_at` (the closed-ticket retention after its ticket closed, `null` \
			 while the ticket is open). The messages themselves are only in the export. \
			 Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): StatsGate,
	Query(query): Query<ListQuery>
) -> SupportResult<Json<CaseList>> {
	let db = &state.database;
	let visible = || {
		let mut select = SupportRegressionCases::find();
		if !staff.sees_appeals() {
			select = select.filter(
				Condition::any()
					.add(support_regression_cases::Column::TicketId.is_null())
					.add(
						support_regression_cases::Column::TicketId.not_in_subquery(
							SupportTickets::find()
								.select_only()
								.column(support_tickets::Column::Id)
								.filter(support_tickets::Column::Category.eq(APPEAL))
								.into_query()
						)
					)
			);
		}
		select
	};
	let total = visible().count(db).await?;
	let mut select = visible()
		.order_by_desc(support_regression_cases::Column::Id)
		.limit(PAGE + 1);
	if let Some(cursor) = query.cursor {
		select = select.filter(support_regression_cases::Column::Id.lt(cursor));
	}
	let mut rows = select.all(db).await?;
	let more = rows.len() > PAGE as usize;
	rows.truncate(PAGE as usize);
	let next_cursor = more.then(|| rows.last().map(|row| row.id)).flatten();
	let ticket_ids: Vec<Uuid> = rows.iter().filter_map(|row| row.ticket_id).collect();
	let items = views(db, state.support_runtime.cipher().ok(), rows).await?;
	read_log::panel_read(db, &staff, LIST_ROUTE, read_log::Reach::Many, ticket_ids).await;
	Ok(Json(CaseList {
		items,
		total,
		next_cursor
	}))
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportRegressionCase")
		.summary("Remove a case from the regression set")
		.description(
			"Deletes the case and its stored files. The next regression run no longer \
			 has it. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<CasePath>
) -> SupportResult<StatusCode> {
	let db = &state.database;
	let case = SupportRegressionCases::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if let Some(ticket_id) = case.ticket_id
		&& let Some(ticket) = tickets::by_id(db, ticket_id).await?
	{
		staff.require(db, &ticket, Need::Manage).await?;
	}
	let keys = keys_of(&case);
	queue_purges(db, &keys).await?;
	SupportRegressionCases::delete_by_id(case.id)
		.exec(db)
		.await?;
	purge(&state, &keys).await?;
	tracing::info!(by = staff.user.id, case = %case.id, "Removed a regression case");
	Ok(StatusCode::NO_CONTENT)
}

pub(super) enum ExportCaller {
	Staff(i32),
	Agent
}

impl OperationInput for ExportCaller {
	fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
		AdminGate::operation_input(ctx, operation);
	}
}

impl FromRequestParts<ApiState> for ExportCaller {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState
	) -> Result<Self, Response> {
		if parts.headers.contains_key(TOKEN_HEADER) {
			AgentCaller::from_parts(parts, state, false)
				.await
				.map_err(IntoResponse::into_response)?;
			return Ok(Self::Agent);
		}
		let StaffGate(staff) = AdminGate::from_request_parts(parts, state).await?;
		Ok(Self::Staff(staff.user.id))
	}
}

async fn file_text(state: &ApiState, file: &StoredFile) -> SupportResult<Option<String>> {
	match state.s3_bucket.get_object(&file.s3_key).await {
		Ok(object) if object.status_code() == 200 =>
			Ok(Some(String::from_utf8_lossy(&object.to_vec()).into_owned())),
		Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => Ok(None),
		Err(error) => Err(error.into())
	}
}

pub(super) fn export_doc(op: TransformOperation) -> TransformOperation {
	op.id("exportSupportRegressionCases")
		.summary("The regression set as an eval dataset")
		.description(
			"Every case that hasn't expired, one JSON object per line in the shape \
			 `support-agent eval --dataset` reads: `id`, `created_at` (the first \
			 message), `regression: true`, the ticket's `source` (its channel), \
			 `category`, `language` and `persona` while the ticket exists, \
			 `client_info`, `log_summary`, `matching_issue` (captured when the case \
			 was added, else null), the \
			 contact's redacted `messages` with `at` and the files they carried, \
			 `attachments` with their redacted `text` inline, and `expected` with the \
			 reviewer's fields plus `resolutions` and `human_only` (from `handoff`), \
			 and `mod_name` for a `third_party_mod` detail. Logged in the read log. \
			 Takes an `ADMINISTRATOR` dashboard session, or the agent's `X-Api-Token` \
			 with `X-Agent-Run` so the regression gate can pull it."
		)
		.tag("support")
}

pub(super) async fn export(
	State(state): State<ApiState>,
	caller: ExportCaller
) -> SupportResult<Response> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let cases = SupportRegressionCases::find()
		.filter(unexpired())
		.order_by_asc(support_regression_cases::Column::Id)
		.all(db)
		.await?;
	let ticket_ids: Vec<Uuid> = cases.iter().filter_map(|case| case.ticket_id).collect();
	let tickets: HashMap<Uuid, support_tickets::Model> = if ticket_ids.is_empty() {
		HashMap::new()
	} else {
		SupportTickets::find()
			.filter(support_tickets::Column::Id.is_in(ticket_ids.clone()))
			.all(db)
			.await?
			.into_iter()
			.map(|ticket| (ticket.id, ticket))
			.collect()
	};
	let mut body = String::new();
	for case in &cases {
		let sealed = case
			.first_messages
			.get("messages")
			.cloned()
			.unwrap_or(JsonValue::Null);
		let messages: Vec<StoredMessage> =
			serde_json::from_value(cipher.decrypt_json(&sealed)?).unwrap_or_default();
		if messages.is_empty() {
			continue;
		}
		let mut attachments = Vec::new();
		for file in files_of(case) {
			if let Some(text) = file_text(&state, &file).await? {
				attachments.push(json!({
					"id": file.id,
					"kind": file.kind,
					"file_name": file.file_name,
					"text": text,
				}));
			}
		}
		let ticket = case.ticket_id.and_then(|id| tickets.get(&id));
		let expected = serde_json::from_value::<Expected>(case.expected.clone())
			.map_or_else(|_| case.expected.clone(), |expected| expected.dataset());
		let line = json!({
			"id": case.id,
			"created_at": messages.first().map_or(case.created_at, |message| message.at),
			"source": ticket.map(|ticket| ticket.source),
			"regression": true,
			"category": ticket.and_then(|ticket| ticket.category.clone()),
			"language": ticket.and_then(|ticket| ticket.language.clone()),
			"persona": ticket.and_then(|ticket| ticket.persona.clone()),
			"client_info": case.client_info,
			"log_summary": case.log_summary,
			"matching_issue": case.matching_issue,
			"messages": messages,
			"attachments": attachments,
			"expected": expected,
		});
		body.push_str(&line.to_string());
		body.push('\n');
	}
	let (actor, via) = match caller {
		ExportCaller::Staff(id) => (Some(id), SupportReadVia::Panel),
		ExportCaller::Agent => (None, SupportReadVia::Agent)
	};
	read_log::record(db, actor, via, EXPORT_ROUTE, ticket_ids).await;
	Ok((
		[
			(header::CONTENT_TYPE, "application/x-ndjson"),
			(
				header::CONTENT_DISPOSITION,
				"attachment; filename=\"regression-cases.jsonl\""
			)
		],
		body
	)
		.into_response())
}

pub(super) async fn current_ids(db: &impl ConnectionTrait) -> Result<Vec<Uuid>, DbErr> {
	SupportRegressionCases::find()
		.select_only()
		.column(support_regression_cases::Column::Id)
		.filter(unexpired())
		.into_tuple()
		.all(db)
		.await
}

pub(in crate::api) fn opened(
	cipher: &MessageCipher,
	case: &support_regression_cases::Model
) -> SupportResult<(Vec<StoredMessage>, Vec<StoredFile>)> {
	let sealed = case
		.first_messages
		.get("messages")
		.cloned()
		.unwrap_or(JsonValue::Null);
	let messages = serde_json::from_value(cipher.decrypt_json(&sealed)?).unwrap_or_default();
	Ok((messages, files_of(case)))
}

pub(in crate::api) async fn keys_for_contacts(
	db: &impl ConnectionTrait,
	contact_ids: &[Uuid]
) -> Result<Vec<String>, DbErr> {
	if contact_ids.is_empty() {
		return Ok(Vec::new());
	}
	Ok(SupportRegressionCases::find()
		.filter(support_regression_cases::Column::ContactId.is_in(contact_ids.to_vec()))
		.all(db)
		.await?
		.iter()
		.flat_map(keys_of)
		.collect())
}

pub(in crate::api) async fn delete_for_contacts(
	db: &impl ConnectionTrait,
	contact_ids: &[Uuid]
) -> Result<u64, DbErr> {
	if contact_ids.is_empty() {
		return Ok(0);
	}
	Ok(SupportRegressionCases::delete_many()
		.filter(support_regression_cases::Column::ContactId.is_in(contact_ids.to_vec()))
		.exec(db)
		.await?
		.rows_affected)
}

pub(in crate::api) async fn sweep(state: &ApiState) -> SupportResult<bool> {
	let db = &state.database;
	let days = i32::try_from(state.settings.get().support.retention.closed_ticket_days)
		.unwrap_or(i32::MAX);
	for sql in [REFRESH_EXPIRY, EXPIRE_ORPHANS] {
		db.execute(Statement::from_sql_and_values(DbBackend::Postgres, sql, [
			days.into()
		]))
		.await?;
	}
	let expired = SupportRegressionCases::find()
		.filter(
			support_regression_cases::Column::ExpiresAt.lte(Utc::now().fixed_offset())
		)
		.limit(SWEEP_BATCH)
		.all(db)
		.await?;
	if expired.is_empty() {
		return Ok(false);
	}
	let keys: Vec<String> = expired.iter().flat_map(keys_of).collect();
	let ids: Vec<Uuid> = expired.iter().map(|case| case.id).collect();
	queue_purges(db, &keys).await?;
	SupportRegressionCases::delete_many()
		.filter(support_regression_cases::Column::Id.is_in(ids))
		.exec(db)
		.await?;
	purge(state, &keys).await?;
	Ok(false)
}
