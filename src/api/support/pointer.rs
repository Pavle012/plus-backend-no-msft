use std::{cmp::Reverse, sync::LazyLock};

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
	http::StatusCode
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportExampleLabel,
		SupportExampleSource,
		SupportPointerMode,
		SupportPointerStatus,
		SupportTicketStatus
	},
	support_contacts,
	support_pointer_examples,
	support_pointer_replies,
	support_tickets
};
use regex::Regex;
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbBackend,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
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
	permissions::{perm, roles_of, union},
	settings::Settings,
	support::{
		SupportError,
		SupportResult,
		bridge::BridgeToken,
		contacts,
		copy,
		deliveries::{self, SECONDARY},
		encrypted::PointerText,
		outage,
		settings::{PointerChannelKind, PointerMode, SupportPointerSettings, discord_id},
		stream::ServerInfo
	}
};

const NAME: &str = "{name}";
const LINK_TOKEN: &str = "{link}";
const MIN_NAME_CHARS: usize = 2;
const SUPPORT_BITS: u64 = perm::ADMINISTRATOR
	| perm::VIEW_SUPPORT
	| perm::MANAGE_SUPPORT
	| perm::MANAGE_SUPPORT_RULES
	| perm::ASSIGN_SUPPORT
	| perm::SUPPORT_DEV
	| perm::SUPPORT_AGENT;

static LINK: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(
		r"(?i)\b[a-z][a-z0-9+.-]*://\S+|\bwww\.\S+|\bdiscord(?:app)?\.(?:gg|com/invite)/\S+|\b(?:[a-z0-9-]+\.)+[a-z]{2,24}/\S*"
	)
	.ok()
});
static MENTION: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"<(?:@[!&]?|#)\d+>").ok());
static LONG_NUMBER: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"\b\d{17,20}\b").ok());

fn replace_all(pattern: &LazyLock<Option<Regex>>, text: &str, with: &str) -> String {
	match pattern.as_ref() {
		Some(regex) => regex.replace_all(text, with).into_owned(),
		None => text.to_owned()
	}
}

fn word_char(character: char) -> bool {
	character.is_alphanumeric() || matches!(character, '_' | '{' | '}')
}

fn replace_name(text: &str, name: &str) -> String {
	let Ok(pattern) = Regex::new(&format!("(?i){}", regex::escape(name))) else {
		return text.to_owned();
	};
	let mut out = String::with_capacity(text.len());
	let mut last = 0;
	for found in pattern.find_iter(text) {
		let before = text[..found.start()].chars().next_back();
		let after = text[found.end()..].chars().next();
		if before.is_some_and(word_char) || after.is_some_and(word_char) {
			continue;
		}
		out.push_str(&text[last..found.start()]);
		out.push_str(NAME);
		last = found.end();
	}
	out.push_str(&text[last..]);
	out
}

pub(super) fn anonymize(text: &str, names: &[String]) -> String {
	let text = replace_all(&LINK, text, LINK_TOKEN);
	let text = replace_all(&MENTION, &text, NAME);
	let mut text = replace_all(&LONG_NUMBER, &text, NAME);
	let mut names: Vec<&str> = names
		.iter()
		.map(|name| name.trim())
		.filter(|name| name.chars().count() >= MIN_NAME_CHARS)
		.collect();
	names.sort_by_key(|name| Reverse(name.chars().count()));
	names.dedup();
	for name in names {
		text = replace_name(&text, name);
	}
	text
}

pub(super) fn names_of(author_name: Option<&str>, text: &PointerText) -> Vec<String> {
	author_name
		.map(str::to_owned)
		.into_iter()
		.chain(text.author_names.iter().flatten().cloned())
		.chain(text.replied_to_author_names.iter().flatten().cloned())
		.chain(text.replied_to_author_name.clone())
		.collect()
}

pub(super) struct NewExample<'a> {
	pub(super) label: SupportExampleLabel,
	pub(super) text: &'a str,
	pub(super) replied_to_text: Option<&'a str>,
	pub(super) reply_to_author: bool,
	pub(super) source: SupportExampleSource,
	pub(super) created_by: Option<i32>,
	pub(super) names: &'a [String]
}

pub(super) async fn save_example(
	db: &impl ConnectionTrait,
	example: NewExample<'_>
) -> SupportResult<support_pointer_examples::Model> {
	let replied_to_text = example
		.replied_to_text
		.map(|text| anonymize(text, example.names));
	let reply_to_author = example.reply_to_author && replied_to_text.is_some();
	Ok(
		SupportPointerExamples::insert(support_pointer_examples::ActiveModel {
			id: Set(Uuid::now_v7()),
			label: Set(example.label),
			text: Set(anonymize(example.text, example.names)),
			replied_to_text: Set(replied_to_text),
			reply_to_author: Set(reply_to_author),
			source: Set(example.source),
			created_by: Set(example.created_by),
			created_at: Set(Utc::now().fixed_offset())
		})
		.exec_with_returning(db)
		.await?
	)
}

pub(in crate::api) fn notify_config(
	state: &ApiState,
	before: &Settings,
	after: &Settings
) {
	if before.support.pointer != after.support.pointer
		|| before.support.panel.channel_id != after.support.panel.channel_id
	{
		state.support_runtime.stream().pointer_config_changed();
	}
}

pub(super) fn open_id(pointer_id: Uuid, author_id: &str) -> String {
	format!("pointer_open:{}:{author_id}", pointer_id.simple())
}

pub(super) fn no_id(pointer_id: Uuid, author_id: &str) -> String {
	format!("pointer_no:{}:{author_id}", pointer_id.simple())
}

#[derive(Debug, Serialize, JsonSchema)]
struct PointerConfig {
	mode: PointerMode,
	channel_ids: Vec<String>,
	category_ids: Vec<String>,
	skip_role_ids: Vec<String>,
	log_bot_ids: Vec<String>,
	panel_channel_id: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Hit {
	channel_id: String,
	#[serde(default)]
	category_id: Option<String>,
	message_id: String,
	author_id: String,
	author_name: String,
	#[serde(default)]
	author_names: Vec<String>,
	#[serde(default)]
	author_roles: Vec<String>,
	#[serde(default)]
	repost_bot_id: Option<String>,
	content: String,
	#[serde(default)]
	replied_to_content: Option<String>,
	#[serde(default)]
	replied_to_author_id: Option<String>,
	#[serde(default)]
	replied_to_author_name: Option<String>,
	#[serde(default)]
	replied_to_author_names: Option<Vec<String>>,
	#[serde(default)]
	reply_to_author: bool,
	score: f32,
	model_version: String
}

#[derive(Debug, Serialize, JsonSchema)]
struct PointerReply {
	pointer_id: Uuid,
	content: String,
	components: Value,
	mention_user_id: String
}

#[derive(Debug, Default, Serialize, JsonSchema)]
struct HitResult {
	#[serde(skip_serializing_if = "Option::is_none")]
	reply: Option<PointerReply>,
	#[serde(skip_serializing_if = "Option::is_none")]
	refused: Option<&'static str>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PointerPath {
	pointer_id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Sent {
	#[serde(default)]
	reply_message_id: Option<String>,
	#[serde(default)]
	error: Option<String>
}

fn doc(
	id: &'static str,
	summary: &'static str,
	description: &'static str
) -> impl FnOnce(TransformOperation) -> TransformOperation {
	move |op| {
		op.id(id)
			.summary(summary)
			.description(description)
			.tag("support-bridge")
	}
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/support/bridge/discord/pointer/config",
			get_with(
				config,
				doc(
					"supportBridgePointerConfig",
					"What the chat pointer should score",
					"The support bot fetches this at start, on every reconnect and on \
					 `PointerConfigChanged`. The backend still checks every hit."
				)
			)
		)
		.api_route(
			"/support/bridge/discord/pointer/hit",
			post_with(
				hit,
				doc(
					"supportBridgePointerHit",
					"A chat message the pointer model scored over its threshold",
					"Checked against the mode, the channel list, the panel's channel, \
					 the log-upload bots, the skip roles, Plus support staff, open \
					 tickets and the per-person cooldown. A refused hit writes nothing \
					 and answers `refused` with the reason. In `send` it writes a \
					 `pending` row and answers `reply`; in `shadow` it writes a \
					 `logged` row and answers nothing."
				)
			)
		)
		.api_route(
			"/support/bridge/discord/pointer/{pointer_id}/sent",
			post_with(
				sent,
				doc(
					"supportBridgePointerSent",
					"The bot posted a pointer reply, or couldn't",
					"`{reply_message_id}` marks the row `sent`. `{error}` marks it \
					 `failed` and clears its text, so it no longer counts toward the \
					 cooldown."
				)
			)
		)
}

async fn config(
	State(state): State<ApiState>,
	_token: BridgeToken
) -> Json<PointerConfig> {
	let settings = state.settings.get();
	let pointer = &settings.support.pointer;
	Json(PointerConfig {
		mode: pointer.mode,
		channel_ids: pointer.channel_ids(PointerChannelKind::Channel),
		category_ids: pointer.channel_ids(PointerChannelKind::Category),
		skip_role_ids: pointer.skip_roles.clone(),
		log_bot_ids: pointer.log_bots.clone(),
		panel_channel_id: settings.support.panel.channel_id.clone()
	})
}

fn screen(
	pointer: &SupportPointerSettings,
	panel_channel: Option<&str>,
	server: Option<&ServerInfo>,
	hit: &Hit
) -> Option<&'static str> {
	if pointer.mode == PointerMode::Off {
		return Some("off");
	}
	if panel_channel == Some(hit.channel_id.as_str()) {
		return Some("panel_channel");
	}
	let known = server.and_then(|server| server.channel(&hit.channel_id));
	if known.is_some_and(|channel| !channel.everyone_can_view) {
		return Some("hidden_channel");
	}
	let channels = pointer.channel_ids(PointerChannelKind::Channel);
	let categories = pointer.channel_ids(PointerChannelKind::Category);
	let listed = channels.contains(&hit.channel_id)
		|| hit
			.category_id
			.iter()
			.chain(known.and_then(|channel| channel.parent_id.as_ref()))
			.any(|category| categories.contains(category));
	if !listed {
		return Some("channel");
	}
	if hit
		.repost_bot_id
		.as_ref()
		.is_some_and(|bot| !pointer.log_bots.contains(bot))
	{
		return Some("log_bot");
	}
	if hit
		.author_roles
		.iter()
		.any(|role| pointer.skip_roles.contains(role))
	{
		return Some("skip_role");
	}
	None
}

async fn refusal(
	db: &impl ConnectionTrait,
	pointer: &SupportPointerSettings,
	author_id: &str
) -> SupportResult<Option<&'static str>> {
	let user = contacts::linked_user(db, author_id).await?;
	if let Some(user) = &user
		&& union(&roles_of(db, user.id).await?) & SUPPORT_BITS != 0
	{
		return Ok(Some("staff"));
	}
	let mut owner =
		Condition::any().add(support_contacts::Column::DiscordUserId.eq(author_id));
	if let Some(user) = &user {
		owner = owner.add(support_contacts::Column::UserId.eq(user.id));
	}
	let contact_ids: Vec<Uuid> = SupportContacts::find()
		.select_only()
		.column(support_contacts::Column::Id)
		.filter(owner)
		.into_tuple()
		.all(db)
		.await?;
	if !contact_ids.is_empty() {
		let open = SupportTickets::find()
			.filter(support_tickets::Column::ContactId.is_in(contact_ids))
			.filter(support_tickets::Column::Status.is_in([
				SupportTicketStatus::Open,
				SupportTicketStatus::Pending,
				SupportTicketStatus::OnHold
			]))
			.count(db)
			.await?;
		if open > 0 {
			return Ok(Some("already_in_support"));
		}
	}
	let since = Utc::now() - TimeDelta::hours(i64::from(pointer.cooldown_hours));
	let recent = SupportPointerReplies::find()
		.filter(support_pointer_replies::Column::AuthorDiscordUserId.eq(author_id))
		.filter(support_pointer_replies::Column::Status.is_in([
			SupportPointerStatus::Logged,
			SupportPointerStatus::Pending,
			SupportPointerStatus::Sent,
			SupportPointerStatus::Deleted
		]))
		.filter(support_pointer_replies::Column::CreatedAt.gt(since.fixed_offset()))
		.count(db)
		.await?;
	Ok((recent > 0).then_some("cooldown"))
}

fn refused(code: &'static str) -> SupportResult<Json<HitResult>> {
	Ok(Json(HitResult {
		reply: None,
		refused: Some(code)
	}))
}

async fn hit(
	State(state): State<ApiState>,
	_token: BridgeToken,
	Json(body): Json<Hit>
) -> SupportResult<Json<HitResult>> {
	let cipher = state.support_runtime.cipher()?;
	if !discord_id(&body.author_id) || body.content.trim().is_empty() {
		return Err(SupportError::invalid(
			"a hit needs the author's Discord ID and the message text"
		));
	}
	let settings = state.settings.get();
	let pointer = &settings.support.pointer;
	let server = state.support_runtime.stream().server_info().await;
	if let Some(code) = screen(
		pointer,
		settings.support.panel.channel_id.as_deref(),
		server.as_ref(),
		&body
	) {
		return refused(code);
	}
	let (mode, status) = match pointer.mode {
		PointerMode::Send => (SupportPointerMode::Send, SupportPointerStatus::Pending),
		PointerMode::Shadow => (SupportPointerMode::Shadow, SupportPointerStatus::Logged),
		PointerMode::Off => return refused("off")
	};
	let txn = state.database.begin().await?;
	txn.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT pg_advisory_xact_lock(hashtext('support_pointer'), hashtext($1))",
		[body.author_id.clone().into()]
	))
	.await?;
	if let Some(code) = refusal(&txn, pointer, &body.author_id).await? {
		return refused(code);
	}
	let id = Uuid::now_v7();
	let mut row = support_pointer_replies::ActiveModel {
		id: Set(id),
		channel_id: Set(body.channel_id.clone()),
		message_id: Set(body.message_id.clone()),
		author_discord_user_id: Set(body.author_id.clone()),
		author_name: Set(body.author_name.clone()),
		repost_bot_id: Set(body.repost_bot_id.clone()),
		replied_to_author_discord_user_id: Set(body.replied_to_author_id.clone()),
		reply_to_author: Set(body.reply_to_author),
		score: Set(body.score),
		model_version: Set(body.model_version.clone()),
		mode: Set(mode),
		reply_message_id: Set(None),
		status: Set(status),
		open_pressed_at: Set(None),
		not_a_question_at: Set(None),
		not_a_question_by: Set(None),
		example_id: Set(None),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	};
	PointerText {
		content: Some(body.content.clone()),
		replied_to_content: body.replied_to_content.clone(),
		replied_to_author_name: body.replied_to_author_name.clone(),
		author_names: Some(body.author_names.clone()),
		replied_to_author_names: body.replied_to_author_names.clone()
	}
	.seal_into(cipher, &mut row);
	SupportPointerReplies::insert(row)
		.exec_without_returning(&txn)
		.await?;
	txn.commit().await?;
	if mode == SupportPointerMode::Shadow {
		return Ok(Json(HitResult::default()));
	}
	let outage = outage::current(&state.database).await?;
	let reply = match &outage {
		Some(outage) => outage.before(copy::POINTER_REPLY),
		None => copy::POINTER_REPLY.to_owned()
	};
	let content = match &body.repost_bot_id {
		Some(_) => format!("<@{}> {reply}", body.author_id),
		None => reply
	};
	let buttons = json!([{
		"type": 1,
		"components": [
			deliveries::button(SECONDARY, copy::OPEN_A_TICKET, &open_id(id, &body.author_id)),
			deliveries::button(SECONDARY, copy::NOT_A_QUESTION, &no_id(id, &body.author_id)),
		],
	}]);
	Ok(Json(HitResult {
		reply: Some(PointerReply {
			pointer_id: id,
			content,
			components: match &outage {
				Some(outage) => outage.with_rows(buttons),
				None => buttons
			},
			mention_user_id: body.author_id
		}),
		refused: None
	}))
}

async fn sent(
	State(state): State<ApiState>,
	_token: BridgeToken,
	Path(path): Path<PointerPath>,
	Json(body): Json<Sent>
) -> SupportResult<StatusCode> {
	let update = SupportPointerReplies::update_many()
		.filter(support_pointer_replies::Column::Id.eq(path.pointer_id))
		.filter(
			support_pointer_replies::Column::Status.eq(SupportPointerStatus::Pending)
		);
	let update = match (body.reply_message_id, body.error) {
		(Some(reply_message_id), _) => update
			.col_expr(
				support_pointer_replies::Column::Status,
				Expr::cust("'sent'::support_pointer_status")
			)
			.col_expr(
				support_pointer_replies::Column::ReplyMessageId,
				Expr::value(reply_message_id)
			),
		(None, Some(_)) => update
			.col_expr(
				support_pointer_replies::Column::Status,
				Expr::cust("'failed'::support_pointer_status")
			)
			.col_expr(
				support_pointer_replies::Column::Content,
				Expr::value(Option::<String>::None)
			)
			.col_expr(
				support_pointer_replies::Column::RepliedToContent,
				Expr::value(Option::<String>::None)
			)
			.col_expr(
				support_pointer_replies::Column::RepliedToAuthorName,
				Expr::value(Option::<String>::None)
			)
			.col_expr(
				support_pointer_replies::Column::AuthorNames,
				Expr::value(Option::<Value>::None)
			)
			.col_expr(
				support_pointer_replies::Column::RepliedToAuthorNames,
				Expr::value(Option::<Value>::None)
			),
		(None, None) =>
			return Err(SupportError::invalid("send reply_message_id or error")),
	};
	if update.exec(&state.database).await?.rows_affected == 0
		&& SupportPointerReplies::find_by_id(path.pointer_id)
			.one(&state.database)
			.await?
			.is_none()
	{
		return Err(SupportError::NotFound);
	}
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use chrono::Utc;

	use super::{Hit, anonymize, screen};
	use crate::api::support::{
		settings::{
			PointerChannel,
			PointerChannelKind,
			PointerMode,
			SupportPointerSettings
		},
		stream::{ServerChannel, ServerInfo}
	};

	#[test]
	fn anonymizing_replaces_mentions_names_ids_and_links() {
		let names = vec![
			"steve_99".to_owned(),
			"Steve".to_owned(),
			"Alex the Great".to_owned(),
			"a".to_owned(),
		];
		assert_eq!(
			anonymize(
				"<@123456789012345678> said STEVE_99 and steve crashed, ask alex the \
				 great",
				&names
			),
			"{name} said {name} and {name} crashed, ask {name}"
		);
		assert_eq!(
			anonymize(
				"see https://example.com/x?a=1 or discord.gg/abc in \
				 <#987654321098765432>",
				&[]
			),
			"see {link} or {link} in {name}"
		);
		assert_eq!(
			anonymize("id 1234567890123456789 vs 2026", &[]),
			"id {name} vs 2026"
		);
		assert_eq!(
			anonymize("stevens and a thing", &names),
			"stevens and a thing"
		);
		assert_eq!(
			anonymize("link to name", &["link".to_owned(), "name".to_owned()]),
			"{name} to {name}"
		);
	}

	fn hit(channel: &str, category: Option<&str>) -> Hit {
		Hit {
			channel_id: channel.to_owned(),
			category_id: category.map(str::to_owned),
			message_id: "1".to_owned(),
			author_id: "123456789012345678".to_owned(),
			author_name: "Steve".to_owned(),
			author_names: Vec::new(),
			author_roles: vec!["555555555555555555".to_owned()],
			repost_bot_id: None,
			content: "my game crashes".to_owned(),
			replied_to_content: None,
			replied_to_author_id: None,
			replied_to_author_name: None,
			replied_to_author_names: None,
			reply_to_author: false,
			score: 0.99,
			model_version: "x".to_owned()
		}
	}

	#[test]
	fn hits_are_screened_by_mode_channel_bot_and_role() {
		let mut pointer = SupportPointerSettings {
			channels: vec![
				PointerChannel {
					kind: PointerChannelKind::Channel,
					id: "100000000000000001".to_owned()
				},
				PointerChannel {
					kind: PointerChannelKind::Category,
					id: "200000000000000001".to_owned()
				},
			],
			..SupportPointerSettings::default()
		};
		let server = ServerInfo {
			channels: vec![
				ServerChannel {
					id: "100000000000000002".to_owned(),
					name: "dev".to_owned(),
					kind: "text".to_owned(),
					parent_id: Some("200000000000000001".to_owned()),
					everyone_can_view: true
				},
				ServerChannel {
					id: "100000000000000003".to_owned(),
					name: "staff".to_owned(),
					kind: "text".to_owned(),
					parent_id: Some("200000000000000001".to_owned()),
					everyone_can_view: false
				},
			],
			roles: Vec::new(),
			guild_id: None,
			at: Utc::now()
		};
		let panel = Some("100000000000000001");
		assert_eq!(
			screen(&pointer, None, None, &hit("100000000000000001", None)),
			None
		);
		assert_eq!(
			screen(&pointer, panel, None, &hit("100000000000000001", None)),
			Some("panel_channel")
		);
		assert_eq!(
			screen(
				&pointer,
				None,
				Some(&server),
				&hit("100000000000000002", None)
			),
			None
		);
		assert_eq!(
			screen(
				&pointer,
				None,
				Some(&server),
				&hit("100000000000000003", None)
			),
			Some("hidden_channel")
		);
		assert_eq!(
			screen(&pointer, None, None, &hit("100000000000000009", None)),
			Some("channel")
		);
		assert_eq!(
			screen(
				&pointer,
				None,
				None,
				&hit("100000000000000009", Some("200000000000000001"))
			),
			None
		);
		let mut repost = hit("100000000000000001", None);
		repost.repost_bot_id = Some("300000000000000001".to_owned());
		assert_eq!(screen(&pointer, None, None, &repost), Some("log_bot"));
		pointer.log_bots.push("300000000000000001".to_owned());
		assert_eq!(screen(&pointer, None, None, &repost), None);
		pointer.skip_roles.push("555555555555555555".to_owned());
		assert_eq!(screen(&pointer, None, None, &repost), Some("skip_role"));
		pointer.mode = PointerMode::Off;
		assert_eq!(screen(&pointer, None, None, &repost), Some("off"));
	}
}
