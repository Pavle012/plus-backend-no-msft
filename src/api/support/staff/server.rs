use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::{HeaderValue, StatusCode, header},
	response::{IntoResponse, Response}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportExampleLabel,
		SupportExampleSource,
		SupportPointerActor,
		SupportPointerMode,
		SupportPointerStatus,
		SupportReadVia
	},
	support_pointer_examples,
	support_pointer_replies
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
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
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		encrypted::PointerText,
		history,
		panel::{self, PanelContent},
		pointer::{self, NewExample},
		read_log,
		settings::{PanelField, PointerChannel, SupportPointerSettings, discord_id},
		staff::{
			access::{ManageGate, StaffGate},
			views::user_names
		},
		stream::ServerInfo
	}
};

type ViewGate = StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;

const REPLY_DAYS: i64 = 14;
const PAGE: u64 = 50;
const MAX_EXAMPLE_CHARS: usize = 4000;
const REPLIES_ROUTE: &str = "GET /admin/support/pointer/replies";

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PanelView {
	channel_id: Option<String>,
	message_id: Option<String>,
	message_url: Option<String>,
	title: String,
	fields: Vec<PanelField>,
	footer: String,
	emoji: Option<String>,
	posted_at: Option<DateTime<Utc>>,
	posted_by: Option<i32>,
	posted_by_name: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PanelInput {
	#[serde(default)]
	channel_id: Option<String>,
	title: String,
	#[serde(default)]
	fields: Vec<PanelField>,
	#[serde(default)]
	footer: String,
	#[serde(default)]
	emoji: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PanelPosted {
	channel_id: String,
	message_id: Option<String>,
	message_url: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RepliesQuery {
	#[serde(default)]
	cursor: Option<Uuid>,
	#[serde(default)]
	mode: Option<SupportPointerMode>,
	#[serde(default)]
	status: Option<SupportPointerStatus>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ReplyView {
	id: Uuid,
	channel_id: String,
	message_id: String,
	author_discord_user_id: String,
	author_name: String,
	repost_bot_id: Option<String>,
	content: Option<String>,
	replied_to_content: Option<String>,
	replied_to_author_name: Option<String>,
	reply_to_author: bool,
	score: f32,
	model_version: String,
	mode: SupportPointerMode,
	status: SupportPointerStatus,
	reply_message_id: Option<String>,
	open_pressed_at: Option<DateTime<FixedOffset>>,
	not_a_question_at: Option<DateTime<FixedOffset>>,
	not_a_question_by: Option<SupportPointerActor>,
	example_id: Option<Uuid>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ReplyCounts {
	replies: i64,
	open_pressed: i64,
	not_a_question: i64,
	shadow: i64,
	failed: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RepliesPage {
	items: Vec<ReplyView>,
	next: Option<Uuid>,
	counts: ReplyCounts
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IdPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LabelInput {
	label: SupportExampleLabel
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ExampleInput {
	label: SupportExampleLabel,
	text: String,
	#[serde(default)]
	replied_to_text: Option<String>,
	#[serde(default)]
	reply_to_author: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ExampleView {
	id: Uuid,
	label: SupportExampleLabel,
	text: String,
	replied_to_text: Option<String>,
	reply_to_author: bool,
	source: SupportExampleSource,
	created_by: Option<i32>,
	created_by_name: Option<String>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize)]
struct ExportLine<'a> {
	label: SupportExampleLabel,
	text: &'a str,
	replied_to_text: Option<&'a str>,
	reply_to_author: bool,
	source: SupportExampleSource
}

fn example_view(
	example: support_pointer_examples::Model,
	created_by_name: Option<String>
) -> ExampleView {
	ExampleView {
		id: example.id,
		label: example.label,
		text: example.text,
		replied_to_text: example.replied_to_text,
		reply_to_author: example.reply_to_author,
		source: example.source,
		created_by: example.created_by,
		created_by_name,
		created_at: example.created_at
	}
}

async fn with_name(
	state: &ApiState,
	example: support_pointer_examples::Model
) -> SupportResult<ExampleView> {
	let name = match example.created_by {
		Some(id) => user_names(&state.database, [id]).await?.remove(&id),
		None => None
	};
	Ok(example_view(example, name))
}

pub(super) fn server_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportDiscordServer")
		.summary("The channels and roles the support bot last reported")
		.description(
			"For the channel and role pickers. `503 bot_offline` until the support bot has \
			 reported since the backend started. Requires `VIEW_SUPPORT` or \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn server(
	State(state): State<ApiState>,
	_staff: ViewGate
) -> SupportResult<Json<ServerInfo>> {
	state
		.support_runtime
		.stream()
		.server_info()
		.await
		.map(Json)
		.ok_or(SupportError::BotOffline)
}

pub(super) fn get_panel_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportPanel")
		.summary("The #support panel")
		.description(
			"Before the first post it answers the default content with the other fields \
			 null. `message_url` is null while the support bot hasn't reported the server's \
			 ID. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn get_panel(
	State(state): State<ApiState>,
	_staff: ViewGate
) -> SupportResult<Json<PanelView>> {
	let panel = state.settings.get().support.panel.clone();
	let guild = state
		.support_runtime
		.stream()
		.server_info()
		.await
		.and_then(|info| info.guild_id);
	let posted_by_name = match panel.posted_by {
		Some(id) => user_names(&state.database, [id]).await?.remove(&id),
		None => None
	};
	Ok(Json(PanelView {
		message_url: panel::message_url(
			guild.as_deref(),
			panel.channel_id.as_deref(),
			panel.message_id.as_deref()
		),
		channel_id: panel.channel_id,
		message_id: panel.message_id,
		title: panel.title,
		fields: panel.fields,
		footer: panel.footer,
		emoji: panel.emoji,
		posted_at: panel.posted_at,
		posted_by: panel.posted_by,
		posted_by_name
	}))
}

pub(super) fn post_panel_doc(op: TransformOperation) -> TransformOperation {
	op.id("postSupportPanel")
		.summary("Post the #support panel, or post it again")
		.description(
			"The support bot posts the embed and its **Open a ticket** button, and a re-post \
			 removes the old message once the new one is up. The emoji goes before each \
			 field name and on the button. `422 bad_panel` when the content is over \
			 Discord's embed limits. Waits up to 10 seconds for the bot: `503 \
			 bot_offline` leaves the post queued, and its ack still updates the stored \
			 panel when it comes; `502 forbidden` when Discord refuses the bot (missing \
			 access or permissions, or an unknown channel); `502 discord_error` gives \
			 the bot's error for any other failure. `409 panel_pending` while an \
			 earlier post isn't acked yet. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn post_panel(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Json(body): Json<PanelInput>
) -> SupportResult<Json<PanelPosted>> {
	let Some(channel_id) = body
		.channel_id
		.map(|id| id.trim().to_owned())
		.filter(|id| discord_id(id))
	else {
		return Err(SupportError::unprocessable(
			"bad_panel",
			"Pick the channel to post the panel in."
		));
	};
	let content = PanelContent {
		title: body.title.trim().to_owned(),
		fields: body
			.fields
			.into_iter()
			.map(|field| PanelField {
				name: field.name.trim().to_owned(),
				value: field.value.trim().to_owned()
			})
			.collect(),
		footer: body.footer.trim().to_owned(),
		emoji: body
			.emoji
			.map(|emoji| emoji.trim().to_owned())
			.filter(|emoji| !emoji.is_empty())
	};
	if let Some(problem) = panel::problem(&content) {
		return Err(SupportError::unprocessable("bad_panel", problem));
	}
	if content.emoji.as_deref().is_some_and(|emoji| {
		emoji.chars().count() > 100 || emoji.chars().any(char::is_whitespace)
	}) {
		return Err(SupportError::unprocessable(
			"bad_panel",
			"The emoji must be a single emoji."
		));
	}
	let message_id = panel::post(&state, &channel_id, &content, staff.user.id).await?;
	let guild = state
		.support_runtime
		.stream()
		.server_info()
		.await
		.and_then(|info| info.guild_id);
	Ok(Json(PanelPosted {
		message_url: panel::message_url(
			guild.as_deref(),
			Some(&channel_id),
			message_id.as_deref()
		),
		channel_id,
		message_id
	}))
}

pub(super) fn get_pointer_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportPointerSettings")
		.summary("The chat pointer's settings")
		.description("Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`.")
		.tag("support")
}

pub(super) async fn get_pointer(
	State(state): State<ApiState>,
	_staff: ViewGate
) -> Json<SupportPointerSettings> {
	Json(state.settings.get().support.pointer.clone())
}

pub(super) fn put_pointer_doc(op: TransformOperation) -> TransformOperation {
	op.id("putSupportPointerSettings")
		.summary("Change the chat pointer's settings")
		.description(
			"Replaces the mode, channels, skip roles, staff roles, log-upload bots and \
			 cooldown. `422 bad_channel` names a channel that can't be used: the \
			 panel's channel, or one @everyone can't view. Every changed key writes a \
			 settings history row, and the support bot is told to fetch the config again. \
			 Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

fn bad_channel(
	channel: &PointerChannel,
	panel_channel: Option<&str>,
	server: Option<&ServerInfo>
) -> Option<String> {
	let known = server.and_then(|server| server.channel(&channel.id));
	let name =
		known.map_or_else(|| channel.id.clone(), |known| format!("#{}", known.name));
	if panel_channel == Some(channel.id.as_str()) {
		return Some(format!(
			"{name} has the #support panel, so the pointer can't use it."
		));
	}
	if known.is_some_and(|known| !known.everyone_can_view) {
		return Some(format!(
			"@everyone can't view {name}, so the pointer can't use it."
		));
	}
	None
}

pub(super) async fn put_pointer(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Json(body): Json<SupportPointerSettings>
) -> SupportResult<Json<SupportPointerSettings>> {
	let current = state.settings.get();
	let server = state.support_runtime.stream().server_info().await;
	if let Some(message) = body.channels.iter().find_map(|channel| {
		bad_channel(
			channel,
			current.support.panel.channel_id.as_deref(),
			server.as_ref()
		)
	}) {
		return Err(SupportError::unprocessable("bad_channel", message));
	}
	let (before, after) = state
		.settings
		.update(json!({ "support": { "pointer": body } }))?;
	history::record_or_log(
		&state,
		&before,
		&after,
		Some(staff.user.id),
		json!({ "via": "panel" })
	)
	.await;
	state.support_runtime.stream().pointer_config_changed();
	Ok(Json(after.support.pointer.clone()))
}

pub(super) fn replies_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportPointerReplies")
		.summary("Pointer replies and shadow hits from the last 14 days")
		.description(
			"Newest first, 50 at a time; pass `next` back as `cursor` for more. Text is \
			 included, except on failed posts, which keep none. `counts` covers all of \
			 the last 14 days: `replies` posted, **Open a ticket** presses, **Not a \
			 question** presses, shadow hits and failed posts. Every read is logged. \
			 Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

const COUNTS: &str = "SELECT
	count(*) FILTER (WHERE mode = 'send' AND status IN ('sent', 'deleted')) AS replies,
	count(*) FILTER (WHERE open_pressed_at IS NOT NULL) AS open_pressed,
	count(*) FILTER (WHERE not_a_question_at IS NOT NULL) AS not_a_question,
	count(*) FILTER (WHERE mode = 'shadow') AS shadow,
	count(*) FILTER (WHERE status = 'failed') AS failed
	FROM support_pointer_replies WHERE created_at > $1";

pub(super) async fn replies(
	State(state): State<ApiState>,
	StaffGate(staff): ViewGate,
	Query(query): Query<RepliesQuery>
) -> SupportResult<Json<RepliesPage>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let since = (Utc::now() - TimeDelta::days(REPLY_DAYS)).fixed_offset();
	let mut select = SupportPointerReplies::find()
		.filter(support_pointer_replies::Column::CreatedAt.gt(since))
		.order_by_desc(support_pointer_replies::Column::Id)
		.limit(PAGE + 1);
	if let Some(cursor) = query.cursor {
		select = select.filter(support_pointer_replies::Column::Id.lt(cursor));
	}
	if let Some(mode) = query.mode {
		select = select.filter(support_pointer_replies::Column::Mode.eq(mode));
	}
	if let Some(status) = query.status {
		select = select.filter(support_pointer_replies::Column::Status.eq(status));
	}
	let mut rows = select.all(db).await?;
	let more = rows.len() > PAGE as usize;
	rows.truncate(PAGE as usize);
	let next = more.then(|| rows.last().map(|row| row.id)).flatten();
	let counts = ReplyCounts::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		COUNTS,
		[since.into()]
	))
	.one(db)
	.await?
	.ok_or_else(|| SupportError::internal("couldn't count pointer replies"))?;
	let mut items = Vec::with_capacity(rows.len());
	for row in rows {
		let text = PointerText::open(cipher, &row)?;
		items.push(ReplyView {
			id: row.id,
			channel_id: row.channel_id,
			message_id: row.message_id,
			author_discord_user_id: row.author_discord_user_id,
			author_name: row.author_name,
			repost_bot_id: row.repost_bot_id,
			content: text.content,
			replied_to_content: text.replied_to_content,
			replied_to_author_name: text.replied_to_author_name,
			reply_to_author: row.reply_to_author,
			score: row.score,
			model_version: row.model_version,
			mode: row.mode,
			status: row.status,
			reply_message_id: row.reply_message_id,
			open_pressed_at: row.open_pressed_at,
			not_a_question_at: row.not_a_question_at,
			not_a_question_by: row.not_a_question_by,
			example_id: row.example_id,
			created_at: row.created_at
		});
	}
	read_log::record(
		db,
		Some(staff.user.id),
		SupportReadVia::Panel,
		REPLIES_ROUTE,
		Vec::<Uuid>::new()
	)
	.await;
	Ok(Json(RepliesPage {
		items,
		next,
		counts
	}))
}

pub(super) fn reply_example_doc(op: TransformOperation) -> TransformOperation {
	op.id("addSupportPointerReplyExample")
		.summary("Save a pointer reply as a training example")
		.description(
			"Copies the row's text, replied-to text and `reply_to_author`, the texts \
			 anonymized, as a `review` example. `409 exists` when the row already has \
			 an example, `409 no_text` for a failed post, which keeps no text. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn reply_example(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>,
	Json(body): Json<LabelInput>
) -> SupportResult<Json<ExampleView>> {
	let cipher = state.support_runtime.cipher()?;
	let since = (Utc::now() - TimeDelta::days(REPLY_DAYS)).fixed_offset();
	let txn = state.database.begin().await?;
	let row = SupportPointerReplies::find_by_id(path.id)
		.filter(support_pointer_replies::Column::CreatedAt.gt(since))
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if row.example_id.is_some() {
		return Err(SupportError::conflict(
			"exists",
			"This reply is already a training example."
		));
	}
	let text = PointerText::open(cipher, &row)?;
	let Some(content) = text.content.as_deref() else {
		return Err(SupportError::conflict(
			"no_text",
			"This reply kept no text, so it can't be saved as an example."
		));
	};
	let names = pointer::names_of(Some(&row.author_name), &text);
	let example = pointer::save_example(&txn, NewExample {
		label: body.label,
		text: content,
		replied_to_text: text.replied_to_content.as_deref(),
		reply_to_author: row.reply_to_author,
		source: SupportExampleSource::Review,
		created_by: Some(staff.user.id),
		names: &names
	})
	.await?;
	let claimed = SupportPointerReplies::update_many()
		.col_expr(
			support_pointer_replies::Column::ExampleId,
			Expr::value(example.id)
		)
		.filter(support_pointer_replies::Column::Id.eq(row.id))
		.filter(support_pointer_replies::Column::ExampleId.is_null())
		.exec(&txn)
		.await?;
	if claimed.rows_affected == 0 {
		return Err(SupportError::conflict(
			"exists",
			"This reply is already a training example."
		));
	}
	txn.commit().await?;
	Ok(Json(with_name(&state, example).await?))
}

pub(super) fn list_examples_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportPointerExamples")
		.summary("The pointer's training examples")
		.description("Newest first. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`.")
		.tag("support")
}

pub(super) async fn list_examples(
	State(state): State<ApiState>,
	_staff: ViewGate
) -> SupportResult<Json<Vec<ExampleView>>> {
	let examples = SupportPointerExamples::find()
		.order_by_desc(support_pointer_examples::Column::CreatedAt)
		.order_by_desc(support_pointer_examples::Column::Id)
		.all(&state.database)
		.await?;
	let names = user_names(
		&state.database,
		examples.iter().filter_map(|example| example.created_by)
	)
	.await?;
	Ok(Json(
		examples
			.into_iter()
			.map(|example| {
				let name = example.created_by.and_then(|id| names.get(&id).cloned());
				example_view(example, name)
			})
			.collect()
	))
}

struct CleanExample {
	label: SupportExampleLabel,
	text: String,
	replied_to_text: Option<String>,
	reply_to_author: bool
}

fn clean(body: ExampleInput) -> SupportResult<CleanExample> {
	let text = body.text.trim().to_owned();
	let replied_to_text = body
		.replied_to_text
		.map(|text| text.trim().to_owned())
		.filter(|text| !text.is_empty());
	if text.is_empty() {
		return Err(SupportError::unprocessable(
			"bad_example",
			"An example needs its text."
		));
	}
	if text.chars().count() > MAX_EXAMPLE_CHARS
		|| replied_to_text
			.as_ref()
			.is_some_and(|text| text.chars().count() > MAX_EXAMPLE_CHARS)
	{
		return Err(SupportError::unprocessable(
			"bad_example",
			"Example texts can be at most 4000 characters."
		));
	}
	if body.reply_to_author && replied_to_text.is_none() {
		return Err(SupportError::unprocessable(
			"bad_example",
			"reply_to_author needs the replied-to text."
		));
	}
	Ok(CleanExample {
		label: body.label,
		text,
		replied_to_text,
		reply_to_author: body.reply_to_author
	})
}

pub(super) fn post_example_doc(op: TransformOperation) -> TransformOperation {
	op.id("postSupportPointerExample")
		.summary("Add a staff-written training example")
		.description(
			"Adds a `seed` example. Mentions, Discord IDs and links are anonymized. \
			 `reply_to_author: true` needs `replied_to_text`, else `422 bad_example`. \
			 Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn post_example(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Json(body): Json<ExampleInput>
) -> SupportResult<Json<ExampleView>> {
	let example = clean(body)?;
	let saved = pointer::save_example(&state.database, NewExample {
		label: example.label,
		text: &example.text,
		replied_to_text: example.replied_to_text.as_deref(),
		reply_to_author: example.reply_to_author,
		source: SupportExampleSource::Seed,
		created_by: Some(staff.user.id),
		names: &[]
	})
	.await?;
	Ok(Json(with_name(&state, saved).await?))
}

pub(super) fn put_example_doc(op: TransformOperation) -> TransformOperation {
	op.id("putSupportPointerExample")
		.summary("Change a training example")
		.description(
			"Takes the same body as adding one and keeps its source. Text is anonymized \
			 again. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn put_example(
	State(state): State<ApiState>,
	_staff: ManageGate,
	Path(path): Path<IdPath>,
	Json(body): Json<ExampleInput>
) -> SupportResult<Json<ExampleView>> {
	let example = clean(body)?;
	let current = SupportPointerExamples::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let replied_to_text = example
		.replied_to_text
		.as_deref()
		.map(|text| pointer::anonymize(text, &[]));
	let mut active: support_pointer_examples::ActiveModel = current.into();
	active.label = Set(example.label);
	active.text = Set(pointer::anonymize(&example.text, &[]));
	active.reply_to_author = Set(example.reply_to_author && replied_to_text.is_some());
	active.replied_to_text = Set(replied_to_text);
	let updated = active.update(&state.database).await?;
	Ok(Json(with_name(&state, updated).await?))
}

pub(super) fn delete_example_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportPointerExample")
		.summary("Delete a training example")
		.description("Requires `MANAGE_SUPPORT`.")
		.tag("support")
}

pub(super) async fn delete_example(
	State(state): State<ApiState>,
	_staff: ManageGate,
	Path(path): Path<IdPath>
) -> SupportResult<StatusCode> {
	let deleted = SupportPointerExamples::delete_by_id(path.id)
		.exec(&state.database)
		.await?;
	if deleted.rows_affected == 0 {
		return Err(SupportError::NotFound);
	}
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn export_doc(op: TransformOperation) -> TransformOperation {
	op.id("exportSupportPointerExamples")
		.summary("The training examples as JSONL")
		.description(
			"One line per example, oldest first: `{label, text, replied_to_text, \
			 reply_to_author, source}`. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn export(
	State(state): State<ApiState>,
	_staff: ViewGate
) -> SupportResult<Response> {
	let examples = SupportPointerExamples::find()
		.order_by_asc(support_pointer_examples::Column::CreatedAt)
		.order_by_asc(support_pointer_examples::Column::Id)
		.all(&state.database)
		.await?;
	let mut body = String::new();
	for example in &examples {
		let line = serde_json::to_string(&ExportLine {
			label: example.label,
			text: &example.text,
			replied_to_text: example.replied_to_text.as_deref(),
			reply_to_author: example.reply_to_author,
			source: example.source
		})
		.map_err(|error| SupportError::internal(error.to_string()))?;
		body.push_str(&line);
		body.push('\n');
	}
	let mut response = body.into_response();
	let headers = response.headers_mut();
	headers.insert(
		header::CONTENT_TYPE,
		HeaderValue::from_static("application/x-ndjson")
	);
	headers.insert(
		header::CONTENT_DISPOSITION,
		HeaderValue::from_static("attachment; filename=\"pointer-examples.jsonl\"")
	);
	Ok(response)
}
