use std::collections::{BTreeSet, HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportResolution, SupportReviewSource},
	support_agent_turns,
	support_alerts,
	support_messages,
	support_regression_cases,
	support_reviews,
	support_ticket_issues,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Select,
	Set,
	Statement,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		agent::canary,
		alerts,
		copy,
		encrypted::open_sealed_or_plain,
		events,
		persona::{self, Arm},
		read_log::{self, Reach},
		reviews::{first_send_at, full_until},
		rules::RuleMatch,
		settings::AgentMode,
		staff::{
			access::{APPEAL, ManageGate, Need, NoteGate, StaffGate},
			replies::{self, check_content},
			views::user_names
		},
		tickets
	}
};

type ReviewReadGate = StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;

const PAGE: u64 = 50;
const FLAG_EVENT: &str = "flag";
const GAP_DAYS: i64 = 7;
const FACETS_SQL: &str =
	"SELECT DISTINCT t.category, t.persona, u.model, u.prompt_version FROM \
	 support_reviews r JOIN support_tickets t ON t.id = r.ticket_id LEFT JOIN \
	 support_messages m ON m.id = r.message_id LEFT JOIN LATERAL (SELECT a.model, \
	 a.prompt_version FROM support_agent_turns a WHERE a.ticket_id = r.ticket_id AND \
	 a.ended_at IS NOT NULL AND (m.id IS NULL OR (a.started_at <= m.created_at AND \
	 (m.agent_run_id IS NULL OR a.run_id = m.agent_run_id))) ORDER BY a.started_at DESC \
	 LIMIT 1) u ON true WHERE r.id = ANY($1)";
const MAX_GAP_DAYS: i64 = 90;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MessageIdPath {
	id: i64
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ReviewPath {
	id: Uuid
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum FlagKind {
	Wrong,
	Tone,
	Unsafe
}

impl FlagKind {
	fn key(self) -> &'static str {
		match self {
			Self::Wrong => "wrong",
			Self::Tone => "tone",
			Self::Unsafe => "unsafe"
		}
	}
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Verdict {
	Good,
	Wrong,
	Harmful
}

impl Verdict {
	fn key(self) -> &'static str {
		match self {
			Self::Good => "good",
			Self::Wrong => "wrong",
			Self::Harmful => "harmful"
		}
	}
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReviewStatus {
	Open,
	Reviewed
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct FlagBody {
	kind: FlagKind,
	note: Option<String>,
	#[serde(default)]
	retract: bool
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ReviewsQuery {
	status: Option<ReviewStatus>,
	source: Option<SupportReviewSource>,
	cursor: Option<Uuid>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct VerdictBody {
	verdict: Verdict,
	fix_note: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ReviewView {
	id: Uuid,
	ticket_id: Uuid,
	number: Option<i64>,
	subject: Option<String>,
	category: Option<String>,
	resolution: Option<SupportResolution>,
	rating: Option<i16>,
	persona: Option<String>,
	arm: Option<&'static str>,
	model: Option<String>,
	prompt_version: Option<String>,
	message_id: Option<i64>,
	message_content: Option<String>,
	source: SupportReviewSource,
	flag_kind: Option<String>,
	note: Option<String>,
	created_by: Option<i32>,
	created_by_name: Option<String>,
	verdict: Option<String>,
	fix_note: Option<String>,
	reviewed_by: Option<i32>,
	reviewed_by_name: Option<String>,
	created_at: DateTime<FixedOffset>,
	reviewed_at: Option<DateTime<FixedOffset>>,
	regression_case_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Sampling {
	category: String,
	full_until: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Reviews {
	items: Vec<ReviewView>,
	total: u64,
	next_cursor: Option<Uuid>,
	sampling: Vec<Sampling>,
	facets: ReviewFacets
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct ReviewFacets {
	category: Vec<String>,
	persona: Vec<String>,
	model: Vec<String>,
	prompt_version: Vec<String>
}

#[derive(Debug, FromQueryResult)]
struct FacetRow {
	category: Option<String>,
	persona: Option<String>,
	model: Option<String>,
	prompt_version: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct GapsQuery {
	days: Option<i64>,
	cursor: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct KbGap {
	id: Uuid,
	ticket_id: Option<Uuid>,
	number: Option<i64>,
	question: Option<String>,
	topic: Option<String>,
	week_of: NaiveDate,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct KbGaps {
	items: Vec<KbGap>,
	total: u64,
	next_cursor: Option<Uuid>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CandidatesQuery {
	cursor: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IncidentCandidate {
	id: Uuid,
	source: String,
	ticket_ids: Vec<Uuid>,
	numbers: Vec<i64>,
	summary: Option<String>,
	detail: Option<String>,
	title: Option<String>,
	project_id: Option<Uuid>,
	issue_id: Option<Uuid>,
	issue_url: Option<String>,
	suggested_title: Option<String>,
	suggested_message: String,
	r#match: Option<RuleMatch>,
	matching_open: Option<u64>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CandidatePath {
	id: Uuid
}

const SUGGESTED_TITLE_CHARS: usize = 100;
const AGENT_SOURCE: &str = "agent";

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct IncidentCandidates {
	items: Vec<IncidentCandidate>,
	total: u64,
	next_cursor: Option<Uuid>
}

async fn turn_for(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	message: Option<&support_messages::Model>
) -> Result<Option<support_agent_turns::Model>, DbErr> {
	let mut select = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.filter(support_agent_turns::Column::EndedAt.is_not_null());
	if let Some(message) = message {
		select =
			select.filter(support_agent_turns::Column::StartedAt.lte(message.created_at));
		if let Some(run_id) = message.agent_run_id {
			select = select.filter(support_agent_turns::Column::RunId.eq(run_id));
		}
	}
	select
		.order_by_desc(support_agent_turns::Column::StartedAt)
		.one(db)
		.await
}

fn arm_label(persona: &str) -> Option<&'static str> {
	persona::arm_of(persona).map(|arm| match arm {
		Arm::F => "F",
		Arm::S => "S"
	})
}

async fn views(
	state: &ApiState,
	rows: Vec<support_reviews::Model>
) -> SupportResult<Vec<ReviewView>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let ticket_ids: Vec<Uuid> = rows.iter().map(|row| row.ticket_id).collect();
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
	let message_ids: Vec<i64> = rows.iter().filter_map(|row| row.message_id).collect();
	let messages: HashMap<i64, support_messages::Model> = if message_ids.is_empty() {
		HashMap::new()
	} else {
		SupportMessages::find()
			.filter(support_messages::Column::Id.is_in(message_ids))
			.all(db)
			.await?
			.into_iter()
			.map(|message| (message.id, message))
			.collect()
	};
	let people: Vec<i32> = rows
		.iter()
		.flat_map(|row| [row.created_by, row.reviewed_by])
		.flatten()
		.collect();
	let names = user_names(db, people).await?;
	let review_ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
	let cases: HashMap<Uuid, Uuid> = if review_ids.is_empty() {
		HashMap::new()
	} else {
		SupportRegressionCases::find()
			.filter(support_regression_cases::Column::ReviewId.is_in(review_ids))
			.all(db)
			.await?
			.into_iter()
			.filter_map(|case| case.review_id.map(|review_id| (review_id, case.id)))
			.collect()
	};
	let mut views = Vec::with_capacity(rows.len());
	for row in rows {
		let ticket = tickets.get(&row.ticket_id);
		let message = row.message_id.and_then(|id| messages.get(&id));
		let turn = turn_for(db, row.ticket_id, message).await?;
		let message_content = match message {
			Some(message) => Some(cipher.decrypt(&message.content)?),
			None => None
		};
		let persona = ticket.and_then(|ticket| ticket.persona.clone());
		views.push(ReviewView {
			id: row.id,
			ticket_id: row.ticket_id,
			number: ticket.map(|ticket| ticket.number),
			subject: ticket.map(|ticket| ticket.subject.clone()),
			category: ticket.and_then(|ticket| ticket.category.clone()),
			resolution: ticket.and_then(|ticket| ticket.resolution),
			rating: ticket.and_then(|ticket| ticket.rating),
			arm: persona.as_deref().and_then(arm_label),
			persona,
			model: turn.as_ref().and_then(|turn| turn.model.clone()),
			prompt_version: turn.and_then(|turn| turn.prompt_version),
			message_id: row.message_id,
			message_content,
			source: row.source,
			flag_kind: row.flag_kind,
			note: open_sealed_or_plain(cipher, row.note.as_deref())?,
			created_by: row.created_by,
			created_by_name: row.created_by.and_then(|id| names.get(&id)).cloned(),
			verdict: row.verdict,
			fix_note: row.fix_note,
			reviewed_by: row.reviewed_by,
			reviewed_by_name: row.reviewed_by.and_then(|id| names.get(&id)).cloned(),
			created_at: row.created_at,
			reviewed_at: row.reviewed_at,
			regression_case_id: cases.get(&row.id).copied()
		});
	}
	Ok(views)
}

async fn view(
	state: &ApiState,
	row: support_reviews::Model
) -> SupportResult<ReviewView> {
	views(state, vec![row])
		.await?
		.pop()
		.ok_or_else(|| SupportError::internal("review view missing"))
}

fn optional_text(text: Option<String>, max: usize) -> SupportResult<Option<String>> {
	match text.filter(|text| !text.trim().is_empty()) {
		Some(text) => {
			check_content(&text, max)?;
			Ok(Some(text))
		}
		None => Ok(None)
	}
}

pub(super) fn flag_doc(op: TransformOperation) -> TransformOperation {
	op.id("flagSupportAgentMessage")
		.summary("Flag an agent reply")
		.description(
			"Marks one of the agent's replies to the player as `wrong`, `tone` or \
			 `unsafe`, with an optional `note`, and adds it to the review queue (source \
			 `flag`). `retract: true` also deletes the reply for the player, the same \
			 as deleting the message, which needs `MANAGE_SUPPORT`. Writes a `flag` \
			 event. `422 not_agent_reply` for anything but the agent's replies to the \
			 player, `422 too_long` for a long note. Requires `MANAGE_SUPPORT` or \
			 `SUPPORT_DEV`."
		)
		.tag("support")
}

pub(super) async fn flag(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<MessageIdPath>,
	Json(body): Json<FlagBody>
) -> SupportResult<Json<ReviewView>> {
	let settings = state.settings.get();
	let note = optional_text(body.note, settings.support.limits.max_message_chars)?;
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let message = SupportMessages::find_by_id(path.id)
		.filter(support_messages::Column::DeletedAt.is_null())
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = tickets::by_id(db, message.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Note).await?;
	if message.author_kind != SupportAuthorKind::Agent || message.internal {
		return Err(SupportError::unprocessable(
			"not_agent_reply",
			"Only the agent's replies to the player can be flagged"
		));
	}
	if body.retract {
		replies::retract(&state, &staff, ticket.id, message.id).await?;
	}
	let me = staff.user.id;
	let txn = state.database.begin().await?;
	let review = support_reviews::ActiveModel {
		id: Set(Uuid::now_v7()),
		ticket_id: Set(ticket.id),
		message_id: Set(Some(message.id)),
		source: Set(SupportReviewSource::Flag),
		flag_kind: Set(Some(body.kind.key().to_owned())),
		note: Set(note.map(|note| cipher.encrypt(&note))),
		created_by: Set(Some(me)),
		verdict: Set(None),
		fix_note: Set(None),
		reviewed_by: Set(None),
		created_at: Set(Utc::now().fixed_offset()),
		reviewed_at: Set(None)
	}
	.insert(&txn)
	.await?;
	events::write(
		&txn,
		ticket.id,
		Some(me),
		FLAG_EVENT,
		json!({
			"message_id": message.id,
			"kind": body.kind.key(),
			"review_id": review.id,
			"retracted": body.retract,
		})
	)
	.await?;
	txn.commit().await?;
	state.support_runtime.staff_events().ticket_updated(&ticket);
	if matches!(body.kind, FlagKind::Unsafe) {
		canary::check_now(&state).await;
	}
	Ok(Json(view(&state, review).await?))
}

fn filtered(query: &ReviewsQuery, sees_appeals: bool) -> Select<SupportReviews> {
	let mut select = SupportReviews::find();
	if !sees_appeals {
		select = select.filter(
			support_reviews::Column::TicketId.not_in_subquery(
				SupportTickets::find()
					.select_only()
					.column(support_tickets::Column::Id)
					.filter(support_tickets::Column::Category.eq(APPEAL))
					.into_query()
			)
		);
	}
	match query.status {
		Some(ReviewStatus::Open) => {
			select = select.filter(support_reviews::Column::Verdict.is_null());
		}
		Some(ReviewStatus::Reviewed) => {
			select = select.filter(support_reviews::Column::Verdict.is_not_null());
		}
		None => {}
	}
	if let Some(source) = query.source {
		select = select.filter(support_reviews::Column::Source.eq(source));
	}
	select
}

async fn facets(
	db: &impl ConnectionTrait,
	query: &ReviewsQuery,
	sees_appeals: bool
) -> Result<ReviewFacets, DbErr> {
	let ids: Vec<Uuid> = filtered(query, sees_appeals)
		.select_only()
		.column(support_reviews::Column::Id)
		.into_tuple()
		.all(db)
		.await?;
	if ids.is_empty() {
		return Ok(ReviewFacets::default());
	}
	let rows = FacetRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		FACETS_SQL,
		[ids.into()]
	))
	.all(db)
	.await?;
	let mut category = BTreeSet::new();
	let mut persona = BTreeSet::new();
	let mut model = BTreeSet::new();
	let mut prompt_version = BTreeSet::new();
	for row in rows {
		category.extend(row.category);
		persona.extend(row.persona);
		model.extend(row.model);
		prompt_version.extend(row.prompt_version);
	}
	Ok(ReviewFacets {
		category: category.into_iter().collect(),
		persona: persona.into_iter().collect(),
		model: model.into_iter().collect(),
		prompt_version: prompt_version.into_iter().collect()
	})
}

async fn sampling(state: &ApiState) -> SupportResult<Vec<Sampling>> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let mut sampling = Vec::new();
	for category in &settings.support.categories {
		if agent.effective_mode(Some(category.as_str()), &[]) != AgentMode::Send {
			continue;
		}
		if let Some(first) = first_send_at(&state.database, category).await? {
			sampling.push(Sampling {
				category: category.clone(),
				full_until: full_until(first)
			});
		}
	}
	Ok(sampling)
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportReviews")
		.summary("The review queue")
		.description(
			"Newest first, 50 at a time; pass `next_cursor` back as `cursor` for more. \
			 `status=open` lists the ones without a verdict, `status=reviewed` the \
			 rest; `source` is `sample`, `flag`, `thumbs_down`, `reopen` or `canary`. \
			 `total` counts every review matching the filters. `sampling` lists each \
			 category in `send` with `full_until`: until then every agent-resolved \
			 ticket in it is sampled, after that one in ten. While a canary runs, every \
			 resolved ticket a canary turn worked is reviewed with source `canary`. \
			 `regression_case_id` is set once the review was added to the regression \
			 set. Each item carries the ticket's `resolution`, `rating`, `persona` and \
			 test `arm` (`F` or `S`), the flagged reply's text in `message_content`, \
			 and the `model` and `prompt_version` of the agent turn that wrote it (the \
			 ticket's last finished turn when no reply is attached). `facets` lists the \
			 sorted values of `category`, `persona`, `model` and `prompt_version` \
			 across every review matching the filters, not just this page, without \
			 empty ones. Reviews of `appeal` tickets are left out unless the caller has \
			 `VIEW_REPORTS`. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ReviewReadGate,
	Query(query): Query<ReviewsQuery>
) -> SupportResult<Json<Reviews>> {
	let db = &state.database;
	let sees_appeals = staff.sees_appeals();
	let total = filtered(&query, sees_appeals).count(db).await?;
	let mut select = filtered(&query, sees_appeals)
		.order_by_desc(support_reviews::Column::Id)
		.limit(PAGE + 1);
	if let Some(cursor) = query.cursor {
		select = select.filter(support_reviews::Column::Id.lt(cursor));
	}
	let mut rows = select.all(db).await?;
	let more = rows.len() > PAGE as usize;
	rows.truncate(PAGE as usize);
	let next_cursor = more.then(|| rows.last().map(|row| row.id)).flatten();
	let ticket_ids: Vec<Uuid> = rows.iter().map(|row| row.ticket_id).collect();
	let items = views(&state, rows).await?;
	read_log::panel_read(
		db,
		&staff,
		"GET /admin/support/reviews",
		Reach::Many,
		ticket_ids
	)
	.await;
	Ok(Json(Reviews {
		items,
		total,
		next_cursor,
		sampling: sampling(&state).await?,
		facets: facets(db, &query, sees_appeals).await?
	}))
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("reviewSupportTicket")
		.summary("Record a review verdict")
		.description(
			"Marks a review `good`, `wrong` or `harmful` and records what was fixed in \
			 `fix_note` (a macro edit, a Knowledgebase article, a rule or a prompt \
			 change). Reviewing again replaces the verdict. A `harmful` verdict counts \
			 against the category in the daily quality check, and on a canary ticket it \
			 rolls the canary back. `422 too_long` for a long note. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<ReviewPath>,
	Json(body): Json<VerdictBody>
) -> SupportResult<Json<ReviewView>> {
	let settings = state.settings.get();
	let fix_note =
		optional_text(body.fix_note, settings.support.limits.max_message_chars)?;
	let review = SupportReviews::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = tickets::by_id(&state.database, review.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff
		.require(&state.database, &ticket, Need::Manage)
		.await?;
	let mut active: support_reviews::ActiveModel = review.into();
	active.verdict = Set(Some(body.verdict.key().to_owned()));
	active.fix_note = Set(fix_note);
	active.reviewed_by = Set(Some(staff.user.id));
	active.reviewed_at = Set(Some(Utc::now().fixed_offset()));
	let review = active.update(&state.database).await?;
	if matches!(body.verdict, Verdict::Harmful) {
		canary::check_now(&state).await;
	}
	Ok(Json(view(&state, review).await?))
}

fn alert_page(kind: &str, since: Option<DateTime<FixedOffset>>) -> Select<SupportAlerts> {
	let mut select = SupportAlerts::find().filter(support_alerts::Column::Kind.eq(kind));
	if let Some(since) = since {
		select = select.filter(support_alerts::Column::CreatedAt.gt(since));
	}
	select
}

fn data_uuid(data: &Value, key: &str) -> Option<Uuid> {
	data.get(key)
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok())
}

fn week_of(at: DateTime<FixedOffset>) -> NaiveDate {
	let day = at.with_timezone(&Utc).date_naive();
	day - TimeDelta::days(i64::from(day.weekday().num_days_from_monday()))
}

fn data_text(data: &Value, key: &str) -> Option<String> {
	data.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub(super) fn gaps_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportKbGaps")
		.summary("Questions the knowledge sources didn't answer")
		.description(
			"What the agent asked for and couldn't find, with the `topic` it gave and \
			 `week_of` (the Monday, UTC, of the week it was asked), from the last \
			 `days` days (default 7, at most 90), newest first, 50 at a time; pass \
			 `next_cursor` back as `cursor` for more. `total` counts every gap in that \
			 window. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn gaps(
	State(state): State<ApiState>,
	StaffGate(staff): ReviewReadGate,
	Query(query): Query<GapsQuery>
) -> SupportResult<Json<KbGaps>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let days = query.days.unwrap_or(GAP_DAYS).clamp(1, MAX_GAP_DAYS);
	let since = (Utc::now() - TimeDelta::days(days)).fixed_offset();
	let total = alert_page(alerts::KB_GAP, Some(since)).count(db).await?;
	let mut select = alert_page(alerts::KB_GAP, Some(since))
		.order_by_desc(support_alerts::Column::Id)
		.limit(PAGE + 1);
	if let Some(cursor) = query.cursor {
		select = select.filter(support_alerts::Column::Id.lt(cursor));
	}
	let mut rows = select.all(db).await?;
	let more = rows.len() > PAGE as usize;
	rows.truncate(PAGE as usize);
	let next_cursor = more.then(|| rows.last().map(|row| row.id)).flatten();
	let mut items = Vec::with_capacity(rows.len());
	for row in rows {
		items.push(KbGap {
			id: row.id,
			ticket_id: data_uuid(&row.data, "ticket_id"),
			number: row.data.get("number").and_then(Value::as_i64),
			question: open_sealed_or_plain(
				cipher,
				row.data.get("question").and_then(Value::as_str)
			)?,
			topic: data_text(&row.data, "topic"),
			week_of: week_of(row.created_at),
			created_at: row.created_at
		});
	}
	read_log::panel_read(
		db,
		&staff,
		"GET /admin/support/agent/kb-gaps",
		Reach::Many,
		items.iter().filter_map(|item| item.ticket_id)
	)
	.await;
	Ok(Json(KbGaps {
		items,
		total,
		next_cursor
	}))
}

pub(super) fn candidates_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportIncidentCandidates")
		.summary("Possible incidents the agent spotted")
		.description(
			"Open incident candidates, newest first, 50 at a time; pass `next_cursor` \
			 back as `cursor` for more. `total` counts every open one. Resolving the \
			 alert in the feed takes it off this list. `source` is `agent` or `issue` \
			 (5 tickets linked to one issue within 24 h, with `issue_id`, `issue_url` \
			 and the issue's `title`). `project_id` is the issue's project, else the \
			 one project every ticket shares. `match` suggests the category every \
			 ticket shares, and `matching_open` counts the open tickets in no incident \
			 that match it, or that link the issue. `suggested_title` and \
			 `suggested_message` prefill the incident form. Requires `VIEW_SUPPORT` or \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn candidates(
	State(state): State<ApiState>,
	_staff: ReviewReadGate,
	Query(query): Query<CandidatesQuery>
) -> SupportResult<Json<IncidentCandidates>> {
	let db = &state.database;
	let open = || {
		alert_page(alerts::INCIDENT_CANDIDATE, None)
			.filter(support_alerts::Column::ResolvedAt.is_null())
	};
	let total = open().count(db).await?;
	let mut select = open()
		.order_by_desc(support_alerts::Column::Id)
		.limit(PAGE + 1);
	if let Some(cursor) = query.cursor {
		select = select.filter(support_alerts::Column::Id.lt(cursor));
	}
	let mut rows = select.all(db).await?;
	let more = rows.len() > PAGE as usize;
	rows.truncate(PAGE as usize);
	let next_cursor = more.then(|| rows.last().map(|row| row.id)).flatten();
	let mut items = Vec::with_capacity(rows.len());
	for row in rows {
		items.push(candidate(db, row).await?);
	}
	Ok(Json(IncidentCandidates {
		items,
		total,
		next_cursor
	}))
}

fn suggested_title(summary: &str) -> Option<String> {
	let line = summary
		.lines()
		.map(str::trim)
		.find(|line| !line.is_empty())?;
	let mut title: String = line.chars().take(SUGGESTED_TITLE_CHARS).collect();
	if line.chars().count() > SUGGESTED_TITLE_CHARS {
		title.push_str("...");
	}
	Some(title)
}

fn shared_project(tickets: &[support_tickets::Model]) -> Option<Uuid> {
	let mut shared: Option<HashSet<Uuid>> = None;
	for ticket in tickets {
		let ids: HashSet<Uuid> = ticket.project_ids.iter().copied().collect();
		shared = Some(match shared {
			Some(before) => before.intersection(&ids).copied().collect(),
			None => ids
		});
	}
	let shared = shared?;
	let mut ids = shared.into_iter();
	match (ids.next(), ids.next()) {
		(Some(id), None) => Some(id),
		_ => None
	}
}

fn shared_category(tickets: &[support_tickets::Model]) -> Option<String> {
	let first = tickets.first()?.category.clone()?;
	tickets
		.iter()
		.all(|ticket| ticket.category.as_deref() == Some(first.as_str()))
		.then_some(first)
}

fn open_unclaimed() -> Select<SupportTickets> {
	SupportTickets::find()
		.filter(support_tickets::Column::Status.is_in(tickets::UNSOLVED))
		.filter(support_tickets::Column::IncidentId.is_null())
}

async fn candidate(
	db: &impl ConnectionTrait,
	row: support_alerts::Model
) -> Result<IncidentCandidate, DbErr> {
	let ticket_ids: Vec<Uuid> = row
		.data
		.get("ticket_ids")
		.and_then(Value::as_array)
		.map(|ids| {
			ids.iter()
				.filter_map(Value::as_str)
				.filter_map(|id| Uuid::parse_str(id).ok())
				.collect()
		})
		.unwrap_or_default();
	let found = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(ticket_ids.clone()))
		.all(db)
		.await?;
	let issue_id = data_uuid(&row.data, "issue_id");
	let issue = match issue_id {
		Some(id) => SupportIssues::find_by_id(id).one(db).await?,
		None => None
	};
	let summary = data_text(&row.data, "summary");
	let title = data_text(&row.data, "title")
		.or_else(|| issue.as_ref().map(|issue| issue.title.clone()));
	let category = shared_category(&found);
	let matching_open = match (&issue, &category) {
		(Some(issue), _) => {
			let linked: Vec<Uuid> = SupportTicketIssues::find()
				.filter(support_ticket_issues::Column::IssueId.eq(issue.id))
				.all(db)
				.await?
				.into_iter()
				.map(|link| link.ticket_id)
				.collect();
			Some(
				open_unclaimed()
					.filter(support_tickets::Column::Id.is_in(linked))
					.count(db)
					.await?
			)
		}
		(None, Some(category)) => Some(
			open_unclaimed()
				.filter(support_tickets::Column::Category.eq(category.as_str()))
				.count(db)
				.await?
		),
		(None, None) => None
	};
	Ok(IncidentCandidate {
		id: row.id,
		source: data_text(&row.data, "source").unwrap_or_else(|| AGENT_SOURCE.to_owned()),
		ticket_ids,
		numbers: row
			.data
			.get("numbers")
			.and_then(Value::as_array)
			.map(|numbers| numbers.iter().filter_map(Value::as_i64).collect())
			.unwrap_or_default(),
		detail: data_text(&row.data, "detail"),
		suggested_title: title
			.clone()
			.or_else(|| summary.as_deref().and_then(suggested_title)),
		project_id: data_uuid(&row.data, "project_id")
			.or_else(|| issue.as_ref().and_then(|issue| issue.project_id))
			.or_else(|| shared_project(&found)),
		issue_url: data_text(&row.data, "issue_url")
			.or_else(|| issue.as_ref().and_then(|issue| issue.url.clone())),
		issue_id,
		suggested_message: copy::INCIDENT_PUBLIC.to_owned(),
		r#match: category.map(|category| RuleMatch {
			categories: vec![category],
			..RuleMatch::default()
		}),
		matching_open,
		summary,
		title,
		created_at: row.created_at
	})
}

pub(super) fn dismiss_candidate_doc(op: TransformOperation) -> TransformOperation {
	op.id("dismissSupportIncidentCandidate")
		.summary("Dismiss an incident candidate")
		.description(
			"Resolves the candidate's alert, which takes it off the list and the feed. \
			 Dismissing one that's already resolved is fine. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn dismiss_candidate(
	State(state): State<ApiState>,
	_staff: ManageGate,
	Path(path): Path<CandidatePath>
) -> SupportResult<StatusCode> {
	let alert = SupportAlerts::find_by_id(path.id)
		.filter(support_alerts::Column::Kind.eq(alerts::INCIDENT_CANDIDATE))
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	if alert.resolved_at.is_none() {
		let resolved = alerts::resolve(&state.database, alert).await?;
		alerts::announce(&state.support_runtime, &resolved);
	}
	Ok(StatusCode::NO_CONTENT)
}
