use std::{
	collections::{HashMap, HashSet},
	slice,
	sync::Arc
};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with, put_with}
	},
	generate::GenContext,
	openapi::{
		HeaderStyle,
		Operation,
		Parameter,
		ParameterData,
		ParameterSchemaOrContent,
		ReferenceOr,
		SchemaObject
	},
	operation::OperationInput,
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{FromRequestParts, Path, Query, State},
	http::{StatusCode, request::Parts},
	response::{IntoResponse, Response}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAuthorKind,
		SupportChannel,
		SupportIssueState,
		SupportResolution,
		SupportTicketStatus
	},
	support_contacts,
	support_issues,
	support_messages,
	support_projects,
	support_queued_messages,
	support_ticket_issues,
	support_tickets,
	user
};
use schemars::{JsonSchema, schema_for};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DatabaseTransaction,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	Statement,
	TransactionTrait,
	Value as SqlValue,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		settings::Settings,
		support::{
			CLIENT_HEADER,
			SupportError,
			SupportResult,
			attachments,
			contacts,
			copy,
			events,
			incidents::IncidentChoice,
			intake::{self, ClientTicket, ContactMessage, Context, Landing, TicketDetails},
			kb::articles_base,
			language,
			limits::{self, LimitsView},
			messages::{self, PAGE_SIZE},
			queue,
			realtime::{self, SupportPacketMessage},
			rules,
			settings::SupportSettings,
			solve_check::{self, Choice, Solved},
			tickets
		},
		v0::{
			account::{AuthenticationExtractor, Impersonated},
			websocket::structs::ClientBoundPacket
		}
	},
	database::DatabaseUserExt,
	utils::encryption::MessageCipher
};

const TICKET_PAGE: u64 = 20;
const MAX_IDEMPOTENCY_KEY: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum SupportClient {
	Game,
	Launcher
}

impl SupportClient {
	fn parse(value: &str) -> Option<Self> {
		match value.trim().to_ascii_lowercase().as_str() {
			"game" => Some(Self::Game),
			"launcher" => Some(Self::Launcher),
			_ => None
		}
	}

	pub(in crate::api) fn channel(self) -> SupportChannel {
		match self {
			Self::Game => SupportChannel::Ingame,
			Self::Launcher => SupportChannel::Launcher
		}
	}
}

#[derive(Debug)]
pub(in crate::api) struct SupportPlayer {
	pub(in crate::api) user: user::Model,
	pub(in crate::api) client: SupportClient
}

impl OperationInput for SupportPlayer {
	fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
		AuthenticationExtractor::operation_input(ctx, operation);
		operation
			.parameters
			.push(ReferenceOr::Item(Parameter::Header {
				parameter_data: ParameterData {
					name: CLIENT_HEADER.to_owned(),
					description: Some(
						"The client making the request: `game` or `launcher`.".to_owned()
					),
					required: true,
					deprecated: None,
					format: ParameterSchemaOrContent::Schema(SchemaObject {
						json_schema: schema_for!(SupportClient),
						example: None,
						external_docs: None
					}),
					example: None,
					examples: Default::default(),
					explode: None,
					extensions: Default::default()
				},
				style: HeaderStyle::Simple
			}));
	}
}

impl FromRequestParts<ApiState> for SupportPlayer {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState
	) -> Result<Self, Self::Rejection> {
		let client = parts
			.headers
			.get(CLIENT_HEADER)
			.and_then(|value| value.to_str().ok())
			.and_then(SupportClient::parse)
			.ok_or_else(|| {
				SupportError::invalid("X-Support-Client must be game or launcher")
					.into_response()
			})?;
		let uuid = AuthenticationExtractor::from_request_parts(parts, state)
			.await?
			.0;
		let user = User::get_or_create(&state.database, uuid)
			.await
			.map_err(|error| SupportError::from(error).into_response())?;
		Ok(Self { user, client })
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TicketSummary {
	id: Uuid,
	number: i64,
	subject: String,
	category: Option<String>,
	status: SupportTicketStatus,
	resolution: Option<SupportResolution>,
	resolution_label: Option<&'static str>,
	source: SupportChannel,
	unread: u64,
	rating: Option<i16>,
	previous_ticket_id: Option<Uuid>,
	solving: bool,
	last_team_message_id: Option<i64>,
	created_at: DateTime<FixedOffset>,
	updated_at: DateTime<FixedOffset>,
	resolved_at: Option<DateTime<FixedOffset>>,
	closed_at: Option<DateTime<FixedOffset>>,
	escalated_at: Option<DateTime<FixedOffset>>,
	project_ids: Vec<Uuid>
}

impl TicketSummary {
	pub(super) fn of(
		ticket: &support_tickets::Model,
		unread: u64,
		last_team_message_id: Option<i64>
	) -> Self {
		Self {
			id: ticket.id,
			number: ticket.number,
			subject: ticket.subject.clone(),
			category: ticket.category.clone(),
			status: ticket.status,
			resolution: ticket.resolution,
			resolution_label: realtime::resolution_label(ticket.resolution),
			source: ticket.source,
			unread,
			rating: ticket.rating,
			previous_ticket_id: ticket.previous_ticket_id,
			solving: ticket.solve_check.is_some(),
			last_team_message_id,
			created_at: ticket.created_at,
			updated_at: ticket.updated_at,
			resolved_at: ticket.resolved_at,
			closed_at: ticket.closed_at,
			escalated_at: ticket.escalated_at,
			project_ids: ticket.project_ids.clone()
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum PlayerIssueState {
	Open,
	ClosedCompleted,
	ClosedNotPlanned,
	Duplicate
}

impl PlayerIssueState {
	fn of(state: SupportIssueState) -> Option<Self> {
		match state {
			SupportIssueState::Draft => None,
			SupportIssueState::Open => Some(Self::Open),
			SupportIssueState::ClosedCompleted => Some(Self::ClosedCompleted),
			SupportIssueState::ClosedNotPlanned => Some(Self::ClosedNotPlanned),
			SupportIssueState::ClosedDuplicate => Some(Self::Duplicate)
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum IssueProgress {
	Filed,
	InProgress,
	FixComing,
	Fixed,
	NotPlanned
}

impl IssueProgress {
	fn of(issue: &support_issues::Model, pr_active: bool, fix_out: bool) -> Self {
		match issue.state {
			SupportIssueState::ClosedNotPlanned => Self::NotPlanned,
			SupportIssueState::Open | SupportIssueState::Draft if pr_active => Self::InProgress,
			SupportIssueState::Open | SupportIssueState::Draft => Self::Filed,
			_ if fix_out => Self::Fixed,
			_ if issue.fixed_in_version.is_some() => Self::FixComing,
			_ if pr_active => Self::InProgress,
			_ => Self::Filed
		}
	}

	fn has_fix(self) -> bool { matches!(self, Self::FixComing | Self::Fixed) }
}

const ACTIVE_PR_SQL: &str = "SELECT i.id FROM support_issues i WHERE i.id = ANY($1) AND \
                             CASE WHEN EXISTS (SELECT 1 FROM github_issues t WHERE \
                             t.support_issue_id = i.id AND t.gone_at IS NULL) THEN \
                             EXISTS (SELECT 1 FROM github_issues g JOIN github_issue_prs \
                             p ON p.issue_id = g.id WHERE g.support_issue_id = i.id AND \
                             g.gone_at IS NULL AND p.state IN ('open', 'draft', \
                             'merged')) ELSE coalesce(i.pr_state IN ('open', 'draft', \
                             'merged'), false) END";
const FIX_OUT_SQL: &str = "SELECT w.issue_id AS id FROM support_release_watches w JOIN \
                           support_issues i ON i.id = w.issue_id WHERE w.ticket_id = $1 \
                           AND w.issue_id = ANY($2) AND w.source = 'issue' AND \
                           w.fired_at >= i.closed_at AND (w.version = i.fixed_in_version \
                           OR w.version = '') AND EXISTS (SELECT 1 FROM support_events \
                           f WHERE f.ticket_id = w.ticket_id AND f.kind = \
                           'release_watch' AND f.data->>'action' = 'fired' AND \
                           f.data->>'watch_id' = w.id::text AND (f.data->>'delivered' = \
                           'true' OR f.data->>'skipped' = 'duplicate')) UNION SELECT \
                           i.id FROM support_issues i \
                           JOIN support_incidents n ON rtrim(lower(trim(\
                           n.github_issue_url)), '/') = rtrim(lower(i.url), '/') JOIN \
                           support_events e ON e.data->>'incident_id' = n.id::text \
                           WHERE i.id = ANY($2) AND e.ticket_id = $1 AND e.kind = \
                           'incident' AND e.data->>'action' = 'fix_sent' AND \
                           e.created_at >= i.closed_at AND (i.fixed_in_version IS \
                           NULL OR n.fixed_in_version IS NULL OR n.fixed_in_version = \
                           i.fixed_in_version)";

#[derive(Debug, FromQueryResult)]
struct IssueIdRow {
	id: Uuid
}

async fn issue_ids(
	db: &impl ConnectionTrait,
	sql: &str,
	values: Vec<SqlValue>
) -> Result<HashSet<Uuid>, DbErr> {
	Ok(
		IssueIdRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			sql,
			values
		))
		.all(db)
		.await?
		.into_iter()
		.map(|row| row.id)
		.collect()
	)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PlayerIssue {
	id: Uuid,
	repo: String,
	number: Option<i32>,
	url: Option<String>,
	title: String,
	state: PlayerIssueState,
	progress: IssueProgress,
	fix_version: Option<String>,
	fixed_in_version: Option<String>,
	fixed_mod_id: Option<String>,
	message_id: Option<i64>
}

impl PlayerIssue {
	fn of(
		issue: support_issues::Model,
		message_id: Option<i64>,
		progress: IssueProgress
	) -> Option<Self> {
		Some(Self {
			state: PlayerIssueState::of(issue.state)?,
			progress,
			fix_version: issue.fixed_in_version.clone().filter(|_| progress.has_fix()),
			id: issue.id,
			repo: issue.repo,
			number: issue.number,
			url: message_id.and(issue.url),
			title: issue.title,
			fixed_in_version: issue.fixed_in_version,
			fixed_mod_id: issue.fixed_mod_id,
			message_id
		})
	}
}

async fn player_issues(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid
) -> SupportResult<Vec<PlayerIssue>> {
	let issues = SupportIssues::find()
		.inner_join(SupportTicketIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket_id))
		.filter(support_issues::Column::State.ne(SupportIssueState::Draft))
		.filter(support_issues::Column::Number.is_not_null())
		.order_by_asc(support_issues::Column::CreatedAt)
		.all(db)
		.await?;
	let ids: Vec<Uuid> = issues.iter().map(|issue| issue.id).collect();
	let (pr_active, fix_out) = if ids.is_empty() {
		(HashSet::new(), HashSet::new())
	} else {
		(
			issue_ids(db, ACTIVE_PR_SQL, vec![ids.clone().into()]).await?,
			issue_ids(db, FIX_OUT_SQL, vec![ticket_id.into(), ids.into()]).await?
		)
	};
	let mut unshared: Vec<&str> = issues
		.iter()
		.filter_map(|issue| issue.url.as_deref())
		.collect();
	let mut shared: HashMap<String, i64> = HashMap::new();
	if !unshared.is_empty() {
		let rows = SupportMessages::find()
			.filter(support_messages::Column::TicketId.eq(ticket_id))
			.filter(messages::player_visible())
			.filter(support_messages::Column::DeletedAt.is_null())
			.filter(support_messages::Column::AuthorKind.is_in([
				SupportAuthorKind::Staff,
				SupportAuthorKind::Agent,
				SupportAuthorKind::Auto
			]))
			.order_by_asc(support_messages::Column::Id)
			.all(db)
			.await?;
		for row in rows {
			if unshared.is_empty() {
				break;
			}
			let content = cipher.decrypt(&row.content)?;
			unshared.retain(|url| {
				let found = mentions_url(&content, url);
				if found {
					shared.insert((*url).to_owned(), row.id);
				}
				!found
			});
		}
	}
	Ok(issues
		.into_iter()
		.filter_map(|issue| {
			let message_id = issue.url.as_ref().and_then(|url| shared.get(url).copied());
			let progress = IssueProgress::of(
				&issue,
				pr_active.contains(&issue.id),
				fix_out.contains(&issue.id)
			);
			PlayerIssue::of(issue, message_id, progress)
		})
		.collect())
}

fn mentions_url(content: &str, url: &str) -> bool {
	content.match_indices(url).any(|(start, _)| {
		content[start + url.len()..]
			.chars()
			.next()
			.is_none_or(|next| !next.is_ascii_alphanumeric() && next != '_' && next != '-')
	})
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TicketView {
	#[serde(flatten)]
	summary: TicketSummary,
	messages: Vec<SupportPacketMessage>,
	has_more: bool,
	issues: Vec<PlayerIssue>
}

#[derive(Debug, Serialize, JsonSchema)]
struct TicketPage {
	items: Vec<TicketSummary>,
	next: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TicketListQuery {
	cursor: Option<String>,
	#[serde(default)]
	unread: bool
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TicketPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MessagePath {
	id: Uuid,
	message_id: i64
}

#[derive(Debug, Deserialize, JsonSchema)]
struct QueuePath {
	queue_id: i64
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BeforeQuery {
	before: Option<i64>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateTicket {
	category: String,
	content: String,
	#[serde(default)]
	attachment_ids: Vec<Uuid>,
	client_info: Option<Value>,
	project_id: Option<Uuid>,
	language: Option<String>,
	incident_choice: Option<IncidentChoice>,
	idempotency_key: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PostMessage {
	#[serde(default)]
	content: String,
	#[serde(default)]
	attachment_ids: Vec<Uuid>,
	idempotency_key: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
struct PostedMessage {
	message: SupportPacketMessage,
	#[serde(skip_serializing_if = "Option::is_none")]
	follow_up: Option<TicketView>
}

#[derive(Debug, Serialize, JsonSchema)]
struct Queued {
	queued: bool,
	queue_id: i64
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditMessage {
	content: String
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SolveRequest {
	self_resolved: bool
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RatingRequest {
	up: bool
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OpenInRequest {
	client: SupportClient
}

#[derive(Debug, Serialize, JsonSchema)]
struct UrlResponse {
	url: String
}

#[derive(Debug, Serialize, JsonSchema)]
struct ProjectView {
	id: Uuid,
	slug: String,
	name: String,
	mod_ids: Vec<String>
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct PlayerSettings {
	launcher_notifications: bool,
	#[serde(default, skip_deserializing)]
	discord_bot_url: Option<String>
}

fn discord_bot_url(state: &ApiState) -> Option<String> {
	state
		.support_runtime
		.bot_user_id()
		.map(|bot| format!("https://discord.com/users/{bot}"))
}

fn doc(
	id: &'static str,
	summary: &'static str,
	description: &'static str
) -> impl FnOnce(TransformOperation) -> TransformOperation {
	move |op| {
		let op = op.id(id).summary(summary).tag("support");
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
			"/support/tickets",
			get_with(
				list_tickets,
				doc(
					"listSupportTickets",
					"The player's tickets, newest first",
					"Includes the linked Discord account's tickets. `unread=true` keeps \
					 only tickets with unread replies."
				)
			)
			.post_with(
				create_ticket,
				doc(
					"createSupportTicket",
					"Open a ticket",
					"`idempotency_key` is unique per contact for 24 hours; a retry \
					 returns the same ticket. `202 {queued, queue_id}` when over a \
					 message limit: the ticket opens once the queue delivers it, and a \
					 retry returns the same `queue_id` until then. `429 queue_full` \
					 when the queue is full."
				)
			)
		)
		.api_route(
			"/support/tickets/{id}",
			get_with(
				get_ticket,
				doc(
					"getSupportTicket",
					"A ticket with its newest 50 messages",
					"`before` pages back by message id."
				)
			)
		)
		.api_route(
			"/support/tickets/{id}/messages",
			post_with(
				post_message,
				doc(
					"postSupportMessage",
					"Reply on a ticket",
					"`201` with the message. On a closed ticket the reply opens a \
					 follow-up ticket, returned as `follow_up`. `202 {queued, \
					 queue_id}` when over a message limit; `429 queue_full` when the \
					 queue is full."
				)
			)
		)
		.api_route(
			"/support/tickets/{id}/messages/{message_id}",
			put_with(
				edit_message,
				doc(
					"editSupportMessage",
					"Edit your own message",
					"Allowed for 15 minutes after it reached the ticket."
				)
			)
			.delete_with(
				delete_message,
				doc(
					"deleteSupportMessage",
					"Delete your own message",
					"Allowed for 15 minutes after it reached the ticket."
				)
			)
		)
		.api_route(
			"/support/tickets/{id}/read/{message_id}",
			post_with(
				mark_read,
				doc("readSupportTicket", "Mark messages read up to this one", "")
			)
		)
		.api_route(
			"/support/tickets/{id}/solve",
			post_with(
				solve,
				doc(
					"solveSupportTicket",
					"Mark a ticket solved",
					"While the Solved check runs the ticket stays `pending` with \
					 `solving` set."
				)
			)
		)
		.api_route(
			"/support/tickets/{id}/rating",
			put_with(
				rate,
				doc(
					"rateSupportTicket",
					"Rate a solved ticket",
					"Can be changed until the ticket closes."
				)
			)
		)
		.api_route(
			"/support/tickets/{id}/open-in",
			post_with(
				open_in,
				doc(
					"openSupportTicketIn",
					"Ask the other client to open this ticket",
					"`409 not_connected` when no connection of that kind is online."
				)
			)
		)
		.api_route(
			"/support/tickets/{id}/open-in-discord",
			post_with(
				open_in_discord,
				doc(
					"openSupportTicketInDiscord",
					"The DM link for the support bot",
					"Also makes this the ticket the player's Discord messages go to. \
					 `409 discord_not_linked` without a Discord link, `409 closed` for a \
					 closed ticket."
				)
			)
		)
		.api_route(
			"/support/queued/{queue_id}",
			put_with(
				edit_queued,
				doc("editSupportQueued", "Edit a message still in the queue", "")
			)
			.delete_with(
				delete_queued,
				doc(
					"deleteSupportQueued",
					"Delete a message still in the queue",
					""
				)
			)
		)
		.api_route(
			"/support/projects",
			get_with(
				projects,
				doc("listSupportProjects", "The projects a player can pick", "")
			)
		)
		.api_route(
			"/support/settings",
			get_with(
				get_settings,
				doc("getSupportSettings", "The player's support settings", "")
			)
			.put_with(
				put_settings,
				doc(
					"putSupportSettings",
					"Change the player's support settings",
					""
				)
			)
		)
		.api_route(
			"/support/limits",
			get_with(
				get_limits,
				doc(
					"getSupportLimits",
					"Current limit counts and when each resets",
					""
				)
			)
		)
}

pub(super) struct Ready {
	pub(super) settings: Arc<Settings>,
	pub(super) contact: support_contacts::Model
}

impl Ready {
	pub(super) fn support(&self) -> &SupportSettings { &self.settings.support }
}

pub(super) async fn ready(
	state: &ApiState,
	player: &SupportPlayer
) -> SupportResult<Ready> {
	state.support_runtime.cipher()?;
	Ok(Ready {
		settings: state.settings.get(),
		contact: contacts::for_user(&state.database, &player.user).await?
	})
}

pub(super) async fn own_ticket(
	db: &impl ConnectionTrait,
	contact: &support_contacts::Model,
	id: Uuid
) -> SupportResult<support_tickets::Model> {
	tickets::by_id(db, id)
		.await?
		.filter(|ticket| ticket.contact_id == contact.id)
		.ok_or(SupportError::NotFound)
}

fn check_content(
	content: &str,
	files: usize,
	settings: &SupportSettings
) -> SupportResult<()> {
	if content.trim().is_empty() && files == 0 {
		return Err(SupportError::invalid("Write a message first."));
	}
	if content.chars().count() > settings.limits.max_message_chars {
		return Err(SupportError::unprocessable(
			"too_long",
			copy::too_long(settings.limits.max_message_chars)
		));
	}
	Ok(())
}

fn check_key(key: &Option<String>) -> SupportResult<()> {
	if key
		.as_ref()
		.is_some_and(|key| key.is_empty() || key.len() > MAX_IDEMPOTENCY_KEY)
	{
		return Err(SupportError::invalid(
			"idempotency_key must be 1 to 128 characters"
		));
	}
	Ok(())
}

pub(super) fn check_files(ids: &[Uuid], settings: &SupportSettings) -> SupportResult<()> {
	if ids.len() > settings.limits.attachments_per_message {
		return Err(SupportError::unprocessable(
			"too_many_files",
			copy::too_many_files_refused(
				ids.len(),
				settings.limits.attachments_per_message
			)
		));
	}
	Ok(())
}

fn check_block(ready: &Ready, user: &user::Model) -> SupportResult<()> {
	refuse_blocked(&ready.contact, user, ready.support())
}

pub(super) fn refuse_blocked(
	contact: &support_contacts::Model,
	user: &user::Model,
	settings: &SupportSettings
) -> SupportResult<()> {
	if let Some(block) = contacts::block_of(contact, Some(user)) {
		return Err(SupportError::refused(
			"blocked",
			block.message(&settings.privacy_contact),
			block.retry_after()
		));
	}
	Ok(())
}

pub(super) async fn ticket_view(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	user_id: i32,
	ticket: &support_tickets::Model,
	before: Option<i64>,
	help_url: &str
) -> SupportResult<TicketView> {
	let messages =
		messages::page_for_player(db, cipher, ticket, before, help_url).await?;
	let unread = messages::unread_counts(db, user_id, &[ticket.id])
		.await?
		.get(&ticket.id)
		.copied()
		.unwrap_or(0);
	let last_team = messages::last_team_messages(db, slice::from_ref(&ticket.id))
		.await?
		.get(&ticket.id)
		.copied();
	let issues = player_issues(db, cipher, ticket.id).await?;
	Ok(TicketView {
		summary: TicketSummary::of(ticket, unread, last_team),
		has_more: messages.len() as u64 >= PAGE_SIZE,
		messages,
		issues
	})
}

async fn list_tickets(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Query(query): Query<TicketListQuery>
) -> SupportResult<Json<TicketPage>> {
	let ready = ready(&state, &player).await?;
	let mut select = SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(ready.contact.id))
		.order_by_desc(support_tickets::Column::Number);
	if let Some(cursor) = query.cursor.as_deref() {
		let number: i64 = cursor
			.parse()
			.map_err(|_| SupportError::invalid("cursor is not valid"))?;
		select = select.filter(support_tickets::Column::Number.lt(number));
	}
	if query.unread {
		let unread_messages = SupportMessages::find()
			.select_only()
			.column(support_messages::Column::Id)
			.filter(support_messages::Column::AuthorKind.ne(SupportAuthorKind::Contact))
			.filter(support_messages::Column::DeletedAt.is_null())
			.filter(messages::player_visible())
			.filter(Expr::cust_with_values(
				"support_messages.ticket_id = support_tickets.id AND \
				 support_messages.id > COALESCE((SELECT \
				 support_read_state.last_read_message_id FROM support_read_state WHERE \
				 support_read_state.ticket_id = support_tickets.id AND \
				 support_read_state.user_id = $1), 0)",
				[player.user.id]
			))
			.into_query();
		select = select.filter(Expr::exists(unread_messages));
	}
	let page = select.limit(TICKET_PAGE + 1).all(&state.database).await?;
	let ids: Vec<Uuid> = page.iter().map(|ticket| ticket.id).collect();
	let unread = messages::unread_counts(&state.database, player.user.id, &ids).await?;
	let last_team = messages::last_team_messages(&state.database, &ids).await?;
	let mut items: Vec<TicketSummary> = page
		.iter()
		.map(|ticket| {
			TicketSummary::of(
				ticket,
				unread.get(&ticket.id).copied().unwrap_or(0),
				last_team.get(&ticket.id).copied()
			)
		})
		.collect();
	let next = if items.len() > TICKET_PAGE as usize {
		items.truncate(TICKET_PAGE as usize);
		items.last().map(|item| item.number.to_string())
	} else {
		None
	};
	Ok(Json(TicketPage { items, next }))
}

fn queued_response(queue_id: i64) -> Response {
	(
		StatusCode::ACCEPTED,
		Json(Queued {
			queued: true,
			queue_id
		})
	)
		.into_response()
}

async fn queued_opening(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	key: &str
) -> SupportResult<Option<Response>> {
	Ok(SupportQueuedMessages::find()
		.filter(support_queued_messages::Column::ContactId.eq(contact_id))
		.filter(support_queued_messages::Column::IdempotencyKey.eq(key))
		.one(db)
		.await?
		.map(|queued| queued_response(queued.id)))
}

async fn waiting_to_queue(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	settings: &SupportSettings
) -> SupportResult<Option<u64>> {
	let waiting = SupportQueuedMessages::find()
		.filter(support_queued_messages::Column::ContactId.eq(contact_id))
		.filter(support_queued_messages::Column::DeletedAt.is_null())
		.count(db)
		.await?;
	let rate = limits::message_rate(db, contact_id).await?;
	Ok((waiting > 0 || rate.over(settings)).then_some(waiting))
}

async fn check_queue_room(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	settings: &SupportSettings,
	waiting: u64
) -> SupportResult<()> {
	if waiting < u64::from(settings.queue.max_per_contact) {
		return Ok(());
	}
	let frees = limits::rate_frees_at(db, contact_id, settings).await?;
	let wait = (frees - Utc::now()).to_std().unwrap_or_default();
	Err(SupportError::refused(
		"queue_full",
		copy::queue_full(
			settings.queue.max_per_contact,
			&copy::plain_wait(wait.as_secs())
		),
		Some(wait)
	))
}

async fn enqueue(
	txn: DatabaseTransaction,
	state: &ApiState,
	settings: &SupportSettings,
	contact_id: Uuid,
	attachment_ids: &[Uuid],
	row: support_queued_messages::ActiveModel
) -> SupportResult<Response> {
	let cipher = state.support_runtime.cipher()?;
	let stashed = attachments::stash(
		&txn,
		&state.s3_bucket,
		settings,
		contact_id,
		attachment_ids
	)
	.await?;
	let inserted = SupportQueuedMessages::insert(support_queued_messages::ActiveModel {
		contact_id: Set(contact_id),
		attachments: Set(queue::seal_entries(cipher, &stashed.entries)),
		created_at: Set(Utc::now().fixed_offset()),
		..row
	})
	.exec_with_returning(&txn)
	.await;
	let committed = match inserted {
		Ok(queued) => txn.commit().await.map(|()| queued),
		Err(error) => Err(error)
	};
	let queued = match committed {
		Ok(queued) => queued,
		Err(error) => {
			attachments::remove_objects(
				&state.s3_bucket,
				&queue::entry_keys(&stashed.entries)
			)
			.await;
			return Err(error.into());
		}
	};
	attachments::purge_cleanup(state, &stashed.cleanup).await;
	Ok(queued_response(queued.id))
}

async fn create_ticket(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Json(body): Json<CreateTicket>
) -> SupportResult<Response> {
	let ready = ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	let settings = ready.support();
	check_key(&body.idempotency_key)?;
	if let Some(key) = &body.idempotency_key {
		if let Some(existing) = tickets::by_idempotency_key(
			&state.database,
			ready.contact.id,
			key,
			settings.clocks.idempotency_secs
		)
		.await?
		{
			let view = ticket_view(
				&state.database,
				cipher,
				player.user.id,
				&existing,
				None,
				articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
			)
			.await?;
			return Ok((StatusCode::OK, Json(view)).into_response());
		}
		if let Some(response) =
			queued_opening(&state.database, ready.contact.id, key).await?
		{
			return Ok(response);
		}
	}
	check_block(&ready, &player.user)?;
	if !settings.has_category(&body.category) {
		return Err(SupportError::invalid("That category doesn't exist"));
	}
	check_content(&body.content, 0, settings)?;
	check_files(&body.attachment_ids, settings)?;
	let project_ids = match body.project_id {
		Some(id) => {
			SupportProjects::find_by_id(id)
				.filter(support_projects::Column::Archived.eq(false))
				.one(&state.database)
				.await?
				.ok_or_else(|| SupportError::invalid("That project doesn't exist"))?;
			vec![id]
		}
		None => Vec::new()
	};

	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, ready.contact.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	if let Some(key) = &body.idempotency_key {
		if let Some(existing) = tickets::by_idempotency_key(
			&txn,
			contact.id,
			key,
			settings.clocks.idempotency_secs
		)
		.await?
		{
			txn.rollback().await?;
			let view = ticket_view(
				&state.database,
				cipher,
				player.user.id,
				&existing,
				None,
				articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
			)
			.await?;
			return Ok((StatusCode::OK, Json(view)).into_response());
		}
		if let Some(response) = queued_opening(&txn, contact.id, key).await? {
			return Ok(response);
		}
	}
	let mut client_info = body.client_info.filter(Value::is_object);
	if let Some(Value::Object(info)) = client_info.as_mut() {
		info.insert(
			"source".to_owned(),
			json!(match player.client {
				SupportClient::Game => "game",
				SupportClient::Launcher => "launcher"
			})
		);
	}
	let details = TicketDetails {
		category: body.category.clone(),
		client_info,
		project_ids,
		language: body.language.as_deref().and_then(language::from_locale),
		incident_choice: body.incident_choice.clone()
	};
	let context = Context {
		cipher,
		settings,
		agent: &ready.settings.support_agent,
		contact: &contact,
		user: Some(&player.user),
		alt: None
	};
	if let Some(waiting) = waiting_to_queue(&txn, contact.id, settings).await? {
		if let Some(refusal) = intake::refuse_opening(
			&txn,
			&context,
			None,
			&body.content,
			body.attachment_ids.len()
		)
		.await?
		{
			return Err(refusal.into_game_error(settings));
		}
		check_queue_room(&txn, contact.id, settings, waiting).await?;
		let opening = details.seal(cipher);
		return enqueue(
			txn,
			&state,
			settings,
			contact.id,
			&body.attachment_ids,
			support_queued_messages::ActiveModel {
				ticket_id: Set(None),
				channel: Set(player.client.channel()),
				idempotency_key: Set(body.idempotency_key.clone()),
				content: Set(cipher.encrypt(&body.content)),
				opening: Set(Some(opening)),
				opens_ticket: Set(true),
				..Default::default()
			}
		)
		.await;
	}
	let opening = match intake::open_from_client(&txn, &context, ClientTicket {
		details,
		content: &body.content,
		attachments: body.attachment_ids.len(),
		channel: player.client.channel(),
		idempotency_key: body.idempotency_key.clone()
	})
	.await?
	{
		Ok(opening) => opening,
		Err(refusal) => return Err(refusal.into_game_error(settings))
	};
	let attached = attach(
		&txn,
		&state,
		settings,
		ready.contact.id,
		&opening.first,
		&body.attachment_ids
	)
	.await?;
	if let Err(error) = txn.commit().await {
		attachments::remove_objects(&state.s3_bucket, &attached.written).await;
		return Err(error.into());
	}
	attachments::purge_cleanup(&state, &attached.cleanup).await;
	state.support_runtime.stream().wake();
	state
		.support_runtime
		.staff_events()
		.ticket_created(&opening.ticket);
	let mut rows = vec![opening.welcome.clone(), opening.first.clone()];
	rows.extend(opening.greeting.clone());
	rows.extend(attached.lines);
	announce_messages(&state, &player.user, &opening.ticket, rows).await;
	announce_ticket(&state, &player.user, &opening.ticket).await;
	rules::spawn(&state, &opening.first);
	let view = ticket_view(
		&state.database,
		cipher,
		player.user.id,
		&opening.ticket,
		None,
		articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
	)
	.await?;
	Ok((StatusCode::CREATED, Json(view)).into_response())
}

async fn get_ticket(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<TicketPath>,
	Query(query): Query<BeforeQuery>
) -> SupportResult<Json<TicketView>> {
	let ready = ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	let ticket = own_ticket(&state.database, &ready.contact, path.id).await?;
	Ok(Json(
		ticket_view(
			&state.database,
			cipher,
			player.user.id,
			&ticket,
			query.before,
			articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
		)
		.await?
	))
}

async fn repeated_post(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	user_id: i32,
	contact: &support_contacts::Model,
	ticket: &support_tickets::Model,
	key: &str,
	help_url: &str
) -> SupportResult<Option<Response>> {
	if let Some(existing) = SupportMessages::find()
		.filter(support_messages::Column::IdempotencyKey.eq(key))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(
			Condition::any()
				.add(support_messages::Column::TicketId.eq(ticket.id))
				.add(
					support_messages::Column::TicketId.in_subquery(
						SupportTickets::find()
							.select_only()
							.column(support_tickets::Column::Id)
							.filter(support_tickets::Column::ContactId.eq(contact.id))
							.filter(
								support_tickets::Column::PreviousTicketId.eq(ticket.id)
							)
							.into_query()
					)
				)
		)
		.one(db)
		.await?
	{
		let owner = tickets::by_id(db, existing.ticket_id)
			.await?
			.ok_or(SupportError::NotFound)?;
		let message = messages::view_one(db, cipher, &owner, existing, help_url).await?;
		let follow_up = if owner.id == ticket.id {
			None
		} else {
			Some(ticket_view(db, cipher, user_id, &owner, None, help_url).await?)
		};
		return Ok(Some(
			(StatusCode::OK, Json(PostedMessage { message, follow_up })).into_response()
		));
	}
	Ok(SupportQueuedMessages::find()
		.filter(support_queued_messages::Column::ContactId.eq(contact.id))
		.filter(support_queued_messages::Column::IdempotencyKey.eq(key))
		.one(db)
		.await?
		.map(|queued| queued_response(queued.id)))
}

async fn post_message(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<TicketPath>,
	Json(body): Json<PostMessage>
) -> SupportResult<Response> {
	let ready = ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	let settings = ready.support();
	check_key(&body.idempotency_key)?;
	own_ticket(&state.database, &ready.contact, path.id).await?;

	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, ready.contact.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = own_ticket(&txn, &contact, path.id).await?;
	if let Some(key) = &body.idempotency_key
		&& let Some(response) = repeated_post(
			&txn,
			cipher,
			player.user.id,
			&contact,
			&ticket,
			key,
			&settings.help_url
		)
		.await?
	{
		return Ok(response);
	}
	refuse_blocked(&contact, &player.user, settings)?;
	check_content(&body.content, body.attachment_ids.len(), settings)?;
	check_files(&body.attachment_ids, settings)?;

	let context = Context {
		cipher,
		settings,
		agent: &ready.settings.support_agent,
		contact: &contact,
		user: Some(&player.user),
		alt: None
	};
	if let Some(waiting) = waiting_to_queue(&txn, contact.id, settings).await? {
		if let Some(refusal) = intake::refuse_opening(
			&txn,
			&context,
			Some(&ticket),
			&body.content,
			body.attachment_ids.len()
		)
		.await?
		{
			return Err(refusal.into_game_error(settings));
		}
		check_queue_room(&txn, contact.id, settings, waiting).await?;
		return enqueue(
			txn,
			&state,
			settings,
			contact.id,
			&body.attachment_ids,
			support_queued_messages::ActiveModel {
				ticket_id: Set(Some(ticket.id)),
				channel: Set(player.client.channel()),
				idempotency_key: Set(body.idempotency_key.clone()),
				content: Set(cipher.encrypt(&body.content)),
				..Default::default()
			}
		)
		.await;
	}

	let landing = intake::land(&txn, &context, ticket, ContactMessage {
		content: &body.content,
		attachments: body.attachment_ids.len(),
		author_user_id: Some(player.user.id),
		channel: player.client.channel(),
		discord_message_id: None,
		idempotency_key: body.idempotency_key.clone(),
		queued_at: None,
		created_at: None
	})
	.await?;
	let mut landing = match landing {
		Landing::Refused(refusal) => return Err(refusal.into_game_error(settings)),
		landing => landing
	};
	let mut cleanup = Vec::new();
	let mut written = Vec::new();
	if let Some(message) = landing.message().cloned() {
		let attached = attach(
			&txn,
			&state,
			settings,
			contact.id,
			&message,
			&body.attachment_ids
		)
		.await?;
		landing.add_lines(attached.lines);
		cleanup = attached.cleanup;
		written = attached.written;
	}
	if let Err(error) = txn.commit().await {
		attachments::remove_objects(&state.s3_bucket, &written).await;
		return Err(error.into());
	}
	attachments::purge_cleanup(&state, &cleanup).await;
	state.support_runtime.stream().wake();
	state.support_runtime.staff_events().landing(&landing);
	rules::spawn_for_landing(&state, &landing);
	let posted = announce_landing(&state, &player.user, landing).await?;
	Ok((StatusCode::CREATED, Json(posted)).into_response())
}

pub(super) async fn announce_landed(
	state: &ApiState,
	user: &user::Model,
	landing: &Landing
) {
	match landing {
		Landing::Added(added) => {
			let mut rows = vec![added.message.clone()];
			rows.extend(added.released.iter().cloned());
			rows.extend(added.lines.iter().cloned());
			announce_messages(state, user, &added.ticket, rows).await;
			announce_ticket(state, user, &added.ticket).await;
		}
		Landing::FollowUp(follow_up) => {
			let opening = &follow_up.opening;
			if let Some(previous) = &follow_up.previous {
				announce_ticket(state, user, previous).await;
			}
			let mut rows = vec![opening.welcome.clone(), opening.first.clone()];
			rows.extend(opening.greeting.clone());
			rows.extend(follow_up.lines.iter().cloned());
			announce_messages(state, user, &opening.ticket, rows).await;
			announce_ticket(state, user, &opening.ticket).await;
		}
		Landing::Refused(_) => {}
	}
}

async fn announce_landing(
	state: &ApiState,
	user: &user::Model,
	landing: Landing
) -> SupportResult<PostedMessage> {
	let cipher = state.support_runtime.cipher()?;
	announce_landed(state, user, &landing).await;
	match landing {
		Landing::Added(added) => Ok(PostedMessage {
			message: messages::view_one(
				&state.database,
				cipher,
				&added.ticket,
				added.message,
				articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
			)
			.await?,
			follow_up: None
		}),
		Landing::FollowUp(follow_up) => {
			let opening = follow_up.opening;
			Ok(PostedMessage {
				message: messages::view_one(
					&state.database,
					cipher,
					&opening.ticket,
					opening.first.clone(),
					articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
				)
				.await?,
				follow_up: Some(
					ticket_view(
						&state.database,
						cipher,
						user.id,
						&opening.ticket,
						None,
						articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
					)
					.await?
				)
			})
		}
		Landing::Refused(refusal) =>
			Err(refusal.into_game_error(&state.settings.get().support)),
	}
}

pub(super) async fn announce_messages(
	state: &ApiState,
	user: &user::Model,
	ticket: &support_tickets::Model,
	rows: Vec<support_messages::Model>
) {
	let Ok(cipher) = state.support_runtime.cipher() else {
		return;
	};
	let rows: Vec<_> = rows
		.into_iter()
		.filter(|row| !row.internal && !row.awaiting_choice)
		.collect();
	match messages::views(
		&state.database,
		cipher,
		ticket,
		rows,
		articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
	)
	.await
	{
		Ok(views) =>
			for message in views {
				realtime::to_player(state, user.minecraft_uuid, || {
					ClientBoundPacket::SupportMessageReceived {
						ticket_id: ticket.id,
						message: message.clone()
					}
				})
				.await;
			},
		Err(error) =>
			tracing::warn!(error = %error, "couldn't build support message packets"),
	}
}

pub(super) async fn announce_ticket(
	state: &ApiState,
	user: &user::Model,
	ticket: &support_tickets::Model
) {
	let unread = messages::unread_counts(&state.database, user.id, &[ticket.id])
		.await
		.ok()
		.and_then(|counts| counts.get(&ticket.id).copied())
		.unwrap_or(0);
	realtime::to_player(state, user.minecraft_uuid, || {
		realtime::ticket_updated(ticket, unread)
	})
	.await;
}

pub(super) struct Attached {
	pub(super) lines: Vec<support_messages::Model>,
	pub(super) cleanup: Vec<String>,
	pub(super) written: Vec<String>
}

pub(super) async fn attach(
	db: &impl ConnectionTrait,
	state: &ApiState,
	settings: &SupportSettings,
	contact_id: Uuid,
	message: &support_messages::Model,
	ids: &[Uuid]
) -> SupportResult<Attached> {
	let cipher = state.support_runtime.cipher()?;
	let claimed =
		attachments::claim(db, &state.s3_bucket, settings, contact_id, message, ids)
			.await?;
	let mut lines = Vec::new();
	for note in attachments::claim_notes(&claimed, settings) {
		lines.push(messages::system_line(db, cipher, message.ticket_id, &note).await?);
	}
	Ok(Attached {
		lines,
		cleanup: claimed.cleanup,
		written: claimed.written
	})
}

async fn own_contact_message(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	message_id: i64,
	user: &user::Model,
	settings: &SupportSettings
) -> SupportResult<support_messages::Model> {
	let message = SupportMessages::find_by_id(message_id)
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::AuthorUserId.eq(user.id))
		.filter(support_messages::Column::DeletedAt.is_null())
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if message.channel == SupportChannel::Discord {
		return Err(SupportError::Forbidden("Edit Discord messages on Discord"));
	}
	let window = TimeDelta::seconds(settings.queue.edit_window_secs as i64);
	if Utc::now() - message.created_at.with_timezone(&Utc) > window {
		return Err(SupportError::conflict(
			"edit_window",
			"Messages can only be changed for 15 minutes after they're sent"
		));
	}
	Ok(message)
}

async fn edit_message(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<MessagePath>,
	Json(body): Json<EditMessage>
) -> SupportResult<Json<SupportPacketMessage>> {
	let ready = ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	check_content(&body.content, 0, ready.support())?;
	let ticket = own_ticket(&state.database, &ready.contact, path.id).await?;
	let txn = state.database.begin().await?;
	let message = own_contact_message(
		&txn,
		&ticket,
		path.message_id,
		&player.user,
		ready.support()
	)
	.await?;
	let previous = message.content.clone();
	let mut active: support_messages::ActiveModel = message.into();
	active.content = Set(cipher.encrypt(&body.content));
	active.edited_at = Set(Some(Utc::now().fixed_offset()));
	let updated = active.update(&txn).await?;
	events::write(
		&txn,
		ticket.id,
		Some(player.user.id),
		"edit",
		json!({ "message_id": updated.id, "previous": previous })
	)
	.await?;
	txn.commit().await?;
	state
		.support_runtime
		.staff_events()
		.message(&ticket, &updated);
	realtime::to_player(&state, player.user.minecraft_uuid, || {
		ClientBoundPacket::SupportMessageUpdated {
			ticket_id: ticket.id,
			message_id: updated.id,
			content: Some(body.content.clone()),
			deleted: false
		}
	})
	.await;
	Ok(Json(
		messages::view_one(
			&state.database,
			cipher,
			&ticket,
			updated,
			articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
		)
		.await?
	))
}

async fn delete_message(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<MessagePath>
) -> SupportResult<StatusCode> {
	let ready = ready(&state, &player).await?;
	let ticket = own_ticket(&state.database, &ready.contact, path.id).await?;
	let txn = state.database.begin().await?;
	let message = own_contact_message(
		&txn,
		&ticket,
		path.message_id,
		&player.user,
		ready.support()
	)
	.await?;
	let mut active: support_messages::ActiveModel = message.into();
	active.deleted_at = Set(Some(Utc::now().fixed_offset()));
	let updated = active.update(&txn).await?;
	events::write(
		&txn,
		ticket.id,
		Some(player.user.id),
		"delete",
		json!({ "message_id": updated.id, "by": "contact" })
	)
	.await?;
	txn.commit().await?;
	state
		.support_runtime
		.staff_events()
		.message(&ticket, &updated);
	realtime::to_player(&state, player.user.minecraft_uuid, || {
		ClientBoundPacket::SupportMessageUpdated {
			ticket_id: ticket.id,
			message_id: updated.id,
			content: None,
			deleted: true
		}
	})
	.await;
	Ok(StatusCode::NO_CONTENT)
}

async fn mark_read(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Impersonated(impersonated): Impersonated,
	Path(path): Path<MessagePath>
) -> SupportResult<StatusCode> {
	let ready = ready(&state, &player).await?;
	let ticket = own_ticket(&state.database, &ready.contact, path.id).await?;
	let exists = SupportMessages::find_by_id(path.message_id)
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.count(&state.database)
		.await?;
	if exists == 0 {
		return Err(SupportError::NotFound);
	}
	if impersonated.is_some() {
		return Ok(StatusCode::NO_CONTENT);
	}
	messages::mark_read(&state.database, ticket.id, player.user.id, path.message_id)
		.await?;
	if realtime::latest_reply_id(&state.database, ticket.id)
		.await?
		.is_some_and(|reply_id| reply_id <= path.message_id)
	{
		tickets::start_pending_clock(&state.database, &ticket).await?;
	}
	announce_ticket(&state, &player.user, &ticket).await;
	Ok(StatusCode::NO_CONTENT)
}

async fn solve(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<TicketPath>,
	Json(body): Json<SolveRequest>
) -> SupportResult<Json<TicketView>> {
	let ready = ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, ready.contact.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = SupportTickets::find_by_id(path.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.filter(|ticket| ticket.contact_id == contact.id)
		.ok_or(SupportError::NotFound)?;
	if !realtime::status_unsolved(ticket.status) {
		return Err(SupportError::conflict(
			"already_solved",
			"This ticket is already solved"
		));
	}
	let solved = solve_check::press(
		&txn,
		cipher,
		&ready.settings,
		&contact,
		ticket,
		Some(player.user.id),
		Choice::of(body.self_resolved)
	)
	.await?;
	txn.commit().await?;
	announce_solved(&state, Some(&player.user), &solved).await;
	Ok(Json(
		ticket_view(
			&state.database,
			cipher,
			player.user.id,
			&solved.ticket,
			None,
			articles_base(&state.settings.get().support.help_url, &state.settings.get().support_kb)
		)
		.await?
	))
}

pub(super) async fn announce_solved(
	state: &ApiState,
	user: Option<&user::Model>,
	solved: &Solved
) {
	let runtime = &state.support_runtime;
	if solved.queued {
		runtime.stream().wake();
	}
	runtime.staff_events().ticket_updated(&solved.ticket);
	runtime
		.staff_events()
		.messages(&solved.ticket, &solved.lines);
	if solved.started {
		runtime.agent_events().solve_check(&solved.ticket);
	}
	if let Some(wake) = solved.wake {
		runtime.agent_events().wake(&solved.ticket, wake);
	}
	if let Some(user) = user {
		announce_messages(state, user, &solved.ticket, solved.lines.clone()).await;
		announce_ticket(state, user, &solved.ticket).await;
	}
}

async fn rate(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<TicketPath>,
	Json(body): Json<RatingRequest>
) -> SupportResult<StatusCode> {
	let ready = ready(&state, &player).await?;
	let ticket = own_ticket(&state.database, &ready.contact, path.id).await?;
	if ticket.status != SupportTicketStatus::Resolved {
		return Err(SupportError::conflict(
			"not_solved",
			"Only solved tickets can be rated"
		));
	}
	let rating: i16 = if body.up { 1 } else { -1 };
	let mut active: support_tickets::ActiveModel = ticket.clone().into();
	active.rating = Set(Some(rating));
	let rated = active.update(&state.database).await?;
	state.support_runtime.staff_events().ticket_updated(&rated);
	events::write(
		&state.database,
		ticket.id,
		Some(player.user.id),
		"rating",
		json!({ "rating": rating })
	)
	.await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn open_in(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<TicketPath>,
	Json(body): Json<OpenInRequest>
) -> SupportResult<StatusCode> {
	let ready = ready(&state, &player).await?;
	let ticket = own_ticket(&state.database, &ready.contact, path.id).await?;
	let delivered =
		realtime::to_client(&state, player.user.minecraft_uuid, body.client, || {
			ClientBoundPacket::SupportOpenTicket {
				ticket_id: ticket.id
			}
		})
		.await;
	if !delivered {
		return Err(SupportError::conflict("not_connected", match body.client {
			SupportClient::Game =>
				"The running game can't open tickets. Close it, then try again.",
			SupportClient::Launcher =>
				"Open OneClient, then go to Get help and open this ticket.",
		}));
	}
	Ok(StatusCode::NO_CONTENT)
}

async fn open_in_discord(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<UrlResponse>> {
	let ready = ready(&state, &player).await?;
	let ticket = own_ticket(&state.database, &ready.contact, path.id).await?;
	if contacts::discord_link_of(&state.database, player.user.id)
		.await?
		.is_none()
	{
		return Err(SupportError::conflict(
			"discord_not_linked",
			"Link Discord to open this ticket there."
		));
	}
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	SupportContacts::update_many()
		.col_expr(
			support_contacts::Column::ActiveTicketId,
			Expr::value(ticket.id)
		)
		.col_expr(
			support_contacts::Column::NewTicketAt,
			Expr::value(Option::<DateTime<Utc>>::None)
		)
		.filter(support_contacts::Column::Id.eq(ready.contact.id))
		.exec(&state.database)
		.await?;
	let url = match ready.contact.discord_dm_channel_id.as_deref() {
		Some(channel) => format!("https://discord.com/channels/@me/{channel}"),
		None => match state.support_runtime.bot_user_id() {
			Some(bot) => format!("https://discord.com/users/{bot}"),
			None => return Err(SupportError::Unavailable)
		}
	};
	Ok(Json(UrlResponse { url }))
}

async fn own_queued(
	db: &impl ConnectionTrait,
	contact: &support_contacts::Model,
	queue_id: i64
) -> SupportResult<support_queued_messages::Model> {
	SupportQueuedMessages::find_by_id(queue_id)
		.filter(support_queued_messages::Column::ContactId.eq(contact.id))
		.filter(support_queued_messages::Column::DeletedAt.is_null())
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)
}

async fn edit_queued(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<QueuePath>,
	Json(body): Json<EditMessage>
) -> SupportResult<StatusCode> {
	let ready = ready(&state, &player).await?;
	let cipher = state.support_runtime.cipher()?;
	check_content(&body.content, 0, ready.support())?;
	let queued = own_queued(&state.database, &ready.contact, path.queue_id).await?;
	if queued.channel == SupportChannel::Discord {
		return Err(SupportError::Forbidden("Edit Discord messages on Discord"));
	}
	let mut active: support_queued_messages::ActiveModel = queued.into();
	active.content = Set(cipher.encrypt(&body.content));
	active.edited_at = Set(Some(Utc::now().fixed_offset()));
	active.update(&state.database).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn delete_queued(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<QueuePath>
) -> SupportResult<StatusCode> {
	let ready = ready(&state, &player).await?;
	let queued = own_queued(&state.database, &ready.contact, path.queue_id).await?;
	if queued.channel == SupportChannel::Discord {
		return Err(SupportError::Forbidden(
			"Delete Discord messages on Discord"
		));
	}
	let mut active: support_queued_messages::ActiveModel = queued.into();
	active.deleted_at = Set(Some(Utc::now().fixed_offset()));
	active.update(&state.database).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn projects(
	State(state): State<ApiState>,
	_player: SupportPlayer
) -> SupportResult<Json<Vec<ProjectView>>> {
	let projects = SupportProjects::find()
		.filter(support_projects::Column::Archived.eq(false))
		.order_by_asc(support_projects::Column::Name)
		.all(&state.database)
		.await?;
	Ok(Json(
		projects
			.into_iter()
			.map(|project| ProjectView {
				id: project.id,
				slug: project.slug,
				name: project.name,
				mod_ids: project.mod_ids
			})
			.collect()
	))
}

async fn get_settings(
	State(state): State<ApiState>,
	player: SupportPlayer
) -> SupportResult<Json<PlayerSettings>> {
	let contact = contacts::for_user(&state.database, &player.user).await?;
	Ok(Json(PlayerSettings {
		launcher_notifications: contact.launcher_notifications,
		discord_bot_url: discord_bot_url(&state)
	}))
}

async fn put_settings(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Json(body): Json<PlayerSettings>
) -> SupportResult<Json<PlayerSettings>> {
	let contact = contacts::for_user(&state.database, &player.user).await?;
	let mut active: support_contacts::ActiveModel = contact.into();
	active.launcher_notifications = Set(body.launcher_notifications);
	let contact = active.update(&state.database).await?;
	Ok(Json(PlayerSettings {
		launcher_notifications: contact.launcher_notifications,
		discord_bot_url: discord_bot_url(&state)
	}))
}

async fn get_limits(
	State(state): State<ApiState>,
	player: SupportPlayer
) -> SupportResult<Json<LimitsView>> {
	let ready = ready(&state, &player).await?;
	let queued = SupportQueuedMessages::find()
		.filter(support_queued_messages::Column::ContactId.eq(ready.contact.id))
		.filter(support_queued_messages::Column::DeletedAt.is_null())
		.count(&state.database)
		.await?;
	Ok(Json(
		limits::view(
			&state.database,
			ready.support(),
			&ready.contact,
			Some(&player.user),
			queued
		)
		.await?
	))
}
