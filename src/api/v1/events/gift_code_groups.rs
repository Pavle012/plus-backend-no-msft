use std::{
	collections::{HashMap, HashSet},
	sync::{LazyLock, Mutex, PoisonError},
	time::Duration,
};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{gift_code, gift_code_group, prelude::*};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ActiveValue, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
	DbErr, EntityTrait, Order, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Select, Set,
	TransactionTrait,
	prelude::{DateTimeWithTimeZone, Expr},
	sea_query::{Func, LockBehavior, LockType, OnConflict, extension::postgres::PgExpr as _},
};
use serde::{Deserialize, Serialize};
use serde_json::{from_value, to_value};
use uuid::Uuid;

use super::{
	EventError,
	gift_code_revoke::delete_group,
	gift_codes::{CODE_LENGTHS, CodeStatus, checked_prefix, checked_settings},
	rewards::Reward,
};
use crate::{
	api::{
		ApiState,
		admin_audit,
		permissions::{Caller, Require, perm},
		v1::discounts::{enabled_by_default, escape_like},
	},
	utils::{
		code::{CODE_ALPHABET, prefixed_code},
		pagination::{NumberedPage, PageQuery, fetch_page},
	},
};

const DEFAULT_CODE_LENGTH: usize = 8;
const MAX_CODES_PER_REQUEST: usize = 1_000_000;
const INLINE_GENERATION: usize = 20_000;
const GENERATION_CHUNK: usize = 5_000;
const STALLED_CHUNKS: usize = 8;
const LOCKED_RETRIES: usize = 40;
const LOCKED_RETRY_DELAY: Duration = Duration::from_millis(250);
const GENERATION_RETRIES: usize = 10;
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
const RESCAN_EVERY: Duration = Duration::from_secs(5 * 60);
const GUESSES_PER_CODE: f64 = 1_000_000.0;
const MAX_RECIPIENT: usize = 64;
const MAX_NOTES: usize = 2_000;

const USED_UP: &str = "EXISTS (SELECT 1 FROM gift_code AS c WHERE c.group_id = gift_code_group.id) \
	AND NOT EXISTS (SELECT 1 FROM gift_code AS c WHERE c.group_id = gift_code_group.id \
	AND c.redemptions < gift_code_group.max_redemptions)";
const TOTAL_REDEMPTIONS: &str = "(SELECT COALESCE(SUM(c.redemptions), 0) FROM gift_code AS c WHERE c.group_id = gift_code_group.id)";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum RecipientKind {
	Creator,
	Partner,
	Event,
	Giveaway,
	Internal,
	#[default]
	Other,
}

impl RecipientKind {
	fn label(self) -> &'static str {
		match self {
			Self::Creator => "creator",
			Self::Partner => "partner",
			Self::Event => "event",
			Self::Giveaway => "giveaway",
			Self::Internal => "internal",
			Self::Other => "other",
		}
	}

	fn parse(value: &str) -> Self {
		match value {
			"creator" => Self::Creator,
			"partner" => Self::Partner,
			"event" => Self::Event,
			"giveaway" => Self::Giveaway,
			"internal" => Self::Internal,
			_ => Self::Other,
		}
	}
}

fn one_per_player_by_default() -> bool {
	true
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateGroupBody {
	name: String,
	#[serde(default)]
	prefix: Option<String>,
	rewards: Vec<Reward>,
	#[serde(default)]
	max_redemptions: Option<i32>,
	#[serde(default)]
	starts_at: Option<DateTimeWithTimeZone>,
	#[serde(default)]
	ends_at: Option<DateTimeWithTimeZone>,
	#[serde(default = "enabled_by_default")]
	enabled: bool,
	#[serde(default)]
	code_length: Option<usize>,
	#[serde(default)]
	recipient_kind: RecipientKind,
	#[serde(default)]
	recipient: Option<String>,
	#[serde(default)]
	notes: Option<String>,
	#[serde(default = "one_per_player_by_default")]
	one_per_player: bool,
	count: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateGroupBody {
	name: String,
	rewards: Vec<Reward>,
	#[serde(default)]
	max_redemptions: Option<i32>,
	#[serde(default)]
	starts_at: Option<DateTimeWithTimeZone>,
	#[serde(default)]
	ends_at: Option<DateTimeWithTimeZone>,
	#[serde(default = "enabled_by_default")]
	enabled: bool,
	#[serde(default)]
	recipient_kind: RecipientKind,
	#[serde(default)]
	recipient: Option<String>,
	#[serde(default)]
	notes: Option<String>,
	#[serde(default = "one_per_player_by_default")]
	one_per_player: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AddCodesBody {
	count: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
struct AddCodesResult {
	created: usize,
	pending: i32,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PlayerRef {
	uuid: Uuid,
	username: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GroupView {
	id: i32,
	name: String,
	prefix: Option<String>,
	rewards: Vec<Reward>,
	max_redemptions: Option<i32>,
	starts_at: Option<DateTimeWithTimeZone>,
	ends_at: Option<DateTimeWithTimeZone>,
	enabled: bool,
	code_length: i32,
	recipient_kind: RecipientKind,
	recipient: Option<String>,
	notes: Option<String>,
	one_per_player: bool,
	status: CodeStatus,
	pending_codes: i32,
	codes: i64,
	exported_codes: i64,
	redeemed_codes: i64,
	redemptions: i64,
	created_by: Option<PlayerRef>,
	created_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RecipientView {
	recipient_kind: RecipientKind,
	recipient: Option<String>,
	groups: i64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum GroupSort {
	#[default]
	Newest,
	Oldest,
	MostRedeemed,
	Name,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct GroupFilter {
	search: Option<String>,
	status: Option<CodeStatus>,
	recipient_kind: Option<RecipientKind>,
	recipient: Option<String>,
	#[serde(default)]
	sort: GroupSort,
}

#[derive(Debug, Default, Clone, Copy)]
struct GroupStats {
	codes: i64,
	exported_codes: i64,
	redeemed_codes: i64,
	redemptions: i64,
	fewest_redemptions: Option<i32>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/gift-code-groups",
			get_with(self::list, self::list_doc).post_with(self::create, self::create_doc),
		)
		.api_route(
			"/admin/gift-code-groups/recipients",
			get_with(self::recipients, self::recipients_doc),
		)
		.api_route(
			"/admin/gift-code-groups/{id}",
			get_with(self::get, self::get_doc)
				.post_with(self::update, self::update_doc)
				.delete_with(self::remove, self::remove_doc),
		)
		.api_route(
			"/admin/gift-code-groups/{id}/codes",
			post_with(self::add_codes, self::add_codes_doc),
		)
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGiftCodeGroups")
		.summary("List gift code groups")
		.description(
			"Lists groups of generated gift codes with how many codes each has, \
			 how many were exported and how many were redeemed, paged by `nb` \
			 per 1-indexed `page`. `recipient` matches ignoring case. Requires \
			 `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn recipients_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGiftCodeRecipients")
		.summary("List who gift code groups are for")
		.description(
			"Every recipient kind and name in use, with how many groups each \
			 has. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getGiftCodeGroup")
		.summary("Get a gift code group")
		.description("Requires `MANAGE_EVENTS`.")
		.tag("gift codes")
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createGiftCodeGroup")
		.summary("Generate a group of gift codes")
		.description(
			"Creates a group and `count` (1 to 1,000,000) unique codes in it, \
			 each `PREFIX-` followed by `code_length` (6 to 16, 8 by default) \
			 random uppercase letters and digits. The random part must leave at \
			 least a million unused combinations per code. Up to 20,000 codes \
			 are made before this returns; more are made in the background and \
			 `pending_codes` counts down. Every code uses the group's rewards \
			 and schedule, and `max_redemptions` applies to each code. Requires \
			 `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateGiftCodeGroup")
		.summary("Replace a gift code group's settings")
		.description(
			"Replaces the group's settings, which every code in it uses. The \
			 prefix and code length can't change. Disabling a group stops all \
			 of its codes without touching their own switches. Requires \
			 `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteGiftCodeGroup")
		.summary("Delete a gift code group")
		.description(
			"Deletes the group, every code in it and their redemptions. What \
			 was already granted is kept. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn add_codes_doc(op: TransformOperation) -> TransformOperation {
	op.id("addGiftCodeGroupCodes")
		.summary("Generate more codes in a group")
		.description(
			"Adds `count` (1 to 1,000,000) new codes to the group, in the \
			 background past 20,000. `pending` is how many are still to come. \
			 Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Query(filter): Query<GroupFilter>,
	Query(page): Query<PageQuery>,
) -> Result<Json<NumberedPage<GroupView>>, EventError> {
	let rows = fetch_page(
		filtered(&filter, Utc::now().fixed_offset()),
		&state.database,
		page,
	)
	.await?;
	let stats = stats_for(&state.database, rows.items.iter().map(|group| group.id)).await?;
	let creators = creators_of(&state.database, rows.items.iter()).await?;

	let mut items = Vec::with_capacity(rows.items.len());
	for group in rows.items {
		let own = stats.get(&group.id).copied().unwrap_or_default();
		let creator = group.created_by.and_then(|id| creators.get(&id));
		items.push(view(group, own, creator)?);
	}

	Ok(Json(NumberedPage {
		items,
		total_items: rows.total_items,
		total_pages: rows.total_pages,
	}))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn recipients(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
) -> Result<Json<Vec<RecipientView>>, EventError> {
	let rows = GiftCodeGroup::find()
		.select_only()
		.column(gift_code_group::Column::RecipientKind)
		.column(gift_code_group::Column::Recipient)
		.column_as(Expr::cust("COUNT(*)"), "groups")
		.group_by(gift_code_group::Column::RecipientKind)
		.group_by(gift_code_group::Column::Recipient)
		.order_by(Expr::cust("COUNT(*)"), Order::Desc)
		.into_tuple::<(String, Option<String>, i64)>()
		.all(&state.database)
		.await?;

	Ok(Json(
		rows.into_iter()
			.map(|(kind, recipient, groups)| RecipientView {
				recipient_kind: RecipientKind::parse(&kind),
				recipient,
				groups,
			})
			.collect(),
	))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn get(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
) -> Result<Json<GroupView>, EventError> {
	let group = GiftCodeGroup::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(EventError::GroupNotFound)?;

	Ok(Json(full_view(&state.database, group).await?))
}

#[tracing::instrument(level = "debug", skip(state, auth))]
async fn create(
	State(state): State<ApiState>,
	auth: Require<{ perm::MANAGE_EVENTS }>,
	Json(body): Json<CreateGroupBody>,
) -> Result<Json<GroupView>, EventError> {
	let prefix = checked_prefix(body.prefix.as_deref())?;
	let code_length = body.code_length.unwrap_or(DEFAULT_CODE_LENGTH);
	if !CODE_LENGTHS.contains(&code_length) {
		return Err(EventError::Invalid("Code length must be 6 to 16"));
	}
	checked_count(body.count, code_length, 0)?;
	checked_settings(
		&state.database,
		&body.name,
		&body.rewards,
		body.max_redemptions,
		body.starts_at,
		body.ends_at,
	)
	.await?;
	let recipient = checked_recipient(body.recipient.as_deref())?;
	let notes = checked_notes(body.notes.as_deref())?;
	let created_by = match auth.0 {
		Caller::Player(player) => Some(player.id),
		Caller::Key { .. } => None,
	};

	let group = gift_code_group::ActiveModel {
		id: ActiveValue::NotSet,
		name: Set(body.name.trim().to_owned()),
		prefix: Set(prefix),
		rewards: Set(to_value(&body.rewards)?),
		max_redemptions: Set(body.max_redemptions),
		starts_at: Set(body.starts_at),
		ends_at: Set(body.ends_at),
		enabled: Set(body.enabled),
		code_length: Set(i32::try_from(code_length).unwrap_or_default()),
		recipient_kind: Set(body.recipient_kind.label().to_owned()),
		recipient: Set(recipient),
		notes: Set(notes),
		one_per_player: Set(body.one_per_player),
		pending_codes: Set(i32::try_from(body.count).unwrap_or(i32::MAX)),
		created_by: Set(created_by),
		created_at: ActiveValue::NotSet,
	}
	.insert(&state.database)
	.await?;
	admin_audit::note_target("gift_code_group_id", group.id);
	start_generation(&state.database, group.id, body.count, false).await?;

	let group = GiftCodeGroup::find_by_id(group.id)
		.one(&state.database)
		.await?
		.ok_or(EventError::GroupNotFound)?;
	Ok(Json(full_view(&state.database, group).await?))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn update(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
	Json(body): Json<UpdateGroupBody>,
) -> Result<Json<GroupView>, EventError> {
	checked_settings(
		&state.database,
		&body.name,
		&body.rewards,
		body.max_redemptions,
		body.starts_at,
		body.ends_at,
	)
	.await?;
	let recipient = checked_recipient(body.recipient.as_deref())?;
	let notes = checked_notes(body.notes.as_deref())?;

	let group = GiftCodeGroup::update(gift_code_group::ActiveModel {
		id: ActiveValue::Unchanged(id),
		name: Set(body.name.trim().to_owned()),
		rewards: Set(to_value(&body.rewards)?),
		max_redemptions: Set(body.max_redemptions),
		starts_at: Set(body.starts_at),
		ends_at: Set(body.ends_at),
		enabled: Set(body.enabled),
		recipient_kind: Set(body.recipient_kind.label().to_owned()),
		recipient: Set(recipient),
		notes: Set(notes),
		one_per_player: Set(body.one_per_player),
		..Default::default()
	})
	.exec(&state.database)
	.await
	.map_err(|error| match error {
		DbErr::RecordNotUpdated => EventError::GroupNotFound,
		error => error.into(),
	})?;

	Ok(Json(full_view(&state.database, group).await?))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn remove(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
) -> Result<StatusCode, EventError> {
	if !delete_group(&state.database, id).await? {
		return Err(EventError::GroupNotFound);
	}

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn add_codes(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
	Json(body): Json<AddCodesBody>,
) -> Result<Json<AddCodesResult>, EventError> {
	let txn = state.database.begin().await?;
	let group = GiftCodeGroup::find_by_id(id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(EventError::GroupNotFound)?;
	let existing = GiftCode::find()
		.filter(gift_code::Column::GroupId.eq(id))
		.count(&txn)
		.await?;
	let existing = usize::try_from(existing)
		.unwrap_or(usize::MAX)
		.saturating_add(usize::try_from(group.pending_codes).unwrap_or_default());
	checked_count(
		body.count,
		usize::try_from(group.code_length).unwrap_or(DEFAULT_CODE_LENGTH),
		existing,
	)?;
	let added = i32::try_from(body.count).unwrap_or(i32::MAX);
	GiftCodeGroup::update_many()
		.col_expr(
			gift_code_group::Column::PendingCodes,
			Expr::col(gift_code_group::Column::PendingCodes).add(added),
		)
		.filter(gift_code_group::Column::Id.eq(id))
		.exec(&txn)
		.await?;
	txn.commit().await?;

	let created =
		start_generation(&state.database, id, body.count, group.pending_codes > 0).await?;
	let pending = GiftCodeGroup::find_by_id(id)
		.one(&state.database)
		.await?
		.map_or(0, |group| group.pending_codes);

	Ok(Json(AddCodesResult { created, pending }))
}

fn min_code_length(total: usize) -> usize {
	#[expect(
		clippy::cast_precision_loss,
		reason = "an order of magnitude is enough"
	)]
	let needed = total.max(1) as f64 * GUESSES_PER_CODE;
	let alphabet = f64::from(u32::try_from(CODE_ALPHABET.len()).unwrap_or(u32::MAX));
	(1..=*CODE_LENGTHS.end())
		.find(|&length| alphabet.powi(i32::try_from(length).unwrap_or(i32::MAX)) >= needed)
		.unwrap_or(*CODE_LENGTHS.end())
		.max(*CODE_LENGTHS.start())
}

fn checked_count(count: usize, code_length: usize, existing: usize) -> Result<(), EventError> {
	if !(1..=MAX_CODES_PER_REQUEST).contains(&count) {
		return Err(EventError::Invalid(
			"Generate 1 to 1,000,000 codes at a time",
		));
	}
	let needed = min_code_length(existing.saturating_add(count));
	if code_length < needed {
		return Err(EventError::CodeTooShort(needed));
	}

	Ok(())
}

fn checked_recipient(recipient: Option<&str>) -> Result<Option<String>, EventError> {
	let recipient = recipient.map(str::trim).filter(|text| !text.is_empty());
	if recipient.is_some_and(|text| text.chars().count() > MAX_RECIPIENT) {
		return Err(EventError::Invalid("Keep who it's for under 64 characters"));
	}

	Ok(recipient.map(str::to_owned))
}

fn checked_notes(notes: Option<&str>) -> Result<Option<String>, EventError> {
	let notes = notes.map(str::trim).filter(|text| !text.is_empty());
	if notes.is_some_and(|text| text.chars().count() > MAX_NOTES) {
		return Err(EventError::Invalid("Keep notes under 2,000 characters"));
	}

	Ok(notes.map(str::to_owned))
}

async fn start_generation(
	db: &DatabaseConnection,
	group_id: i32,
	count: usize,
	already_running: bool,
) -> Result<usize, EventError> {
	let mut created = 0;
	if count <= INLINE_GENERATION && !already_running {
		match generate_pending(db, group_id, Some(count)).await {
			Ok(inline) => created = inline,
			Err(error) => tracing::warn!(%error, group_id, "gift code generation failed, retrying"),
		}
	}
	if created < count {
		spawn_worker(db, group_id);
	}

	Ok(created)
}

static WORKERS: LazyLock<Mutex<HashSet<i32>>> = LazyLock::new(Mutex::default);

fn claim_worker(group_id: i32, running: bool) -> bool {
	let mut workers = WORKERS.lock().unwrap_or_else(PoisonError::into_inner);
	if running {
		workers.insert(group_id)
	} else {
		workers.remove(&group_id)
	}
}

fn spawn_worker(db: &DatabaseConnection, group_id: i32) {
	if !claim_worker(group_id, true) {
		return;
	}
	let db = db.clone();
	tokio::spawn(async move {
		loop {
			generate_with_retries(&db, group_id).await;
			claim_worker(group_id, false);
			let unfinished = GiftCodeGroup::find_by_id(group_id)
				.filter(gift_code_group::Column::PendingCodes.gt(0))
				.count(&db)
				.await
				.is_ok_and(|count| count > 0);
			if !unfinished || !claim_worker(group_id, true) {
				return;
			}
		}
	});
}

async fn generate_with_retries(db: &DatabaseConnection, group_id: i32) {
	let mut delay = FIRST_RETRY_DELAY;
	for _ in 0..GENERATION_RETRIES {
		match generate_pending(db, group_id, None).await {
			Ok(_) => return,
			Err(error) => {
				tracing::warn!(%error, group_id, "gift code generation failed, retrying");
				tokio::time::sleep(delay).await;
				delay = (delay * 2).min(MAX_RETRY_DELAY);
			}
		}
	}
	tracing::error!(
		group_id,
		"gift code generation gave up until the next restart"
	);
}

pub(in crate::api) fn resume_gift_code_generation(db: DatabaseConnection) {
	tokio::spawn(async move {
		let mut every = tokio::time::interval(RESCAN_EVERY);
		loop {
			every.tick().await;
			match GiftCodeGroup::find()
				.filter(gift_code_group::Column::PendingCodes.gt(0))
				.select_only()
				.column(gift_code_group::Column::Id)
				.into_tuple::<i32>()
				.all(&db)
				.await
			{
				Ok(pending) => {
					for group_id in pending {
						spawn_worker(&db, group_id);
					}
				}
				Err(error) => {
					tracing::warn!(%error, "could not look up unfinished gift code groups");
				}
			}
		}
	});
}

async fn generate_pending(
	db: &DatabaseConnection,
	group_id: i32,
	limit: Option<usize>,
) -> Result<usize, DbErr> {
	let mut created = 0;
	let mut stalled = 0;
	let mut skipped = 0;
	loop {
		let wanted = match limit {
			Some(limit) if created >= limit => return Ok(created),
			Some(limit) => (limit - created).min(GENERATION_CHUNK),
			None => GENERATION_CHUNK,
		};
		let txn = db.begin().await?;
		let Some(group) = GiftCodeGroup::find_by_id(group_id)
			.filter(gift_code_group::Column::PendingCodes.gt(0))
			.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
			.one(&txn)
			.await?
		else {
			txn.commit().await?;
			let unfinished = GiftCodeGroup::find_by_id(group_id)
				.filter(gift_code_group::Column::PendingCodes.gt(0))
				.count(db)
				.await? > 0;
			skipped += 1;
			if !unfinished || (limit.is_some() && skipped > LOCKED_RETRIES) {
				return Ok(created);
			}
			tokio::time::sleep(LOCKED_RETRY_DELAY).await;
			continue;
		};
		skipped = 0;
		let batch = usize::try_from(group.pending_codes)
			.unwrap_or_default()
			.min(wanted);
		let inserted = insert_codes(&txn, &group, batch).await?;
		GiftCodeGroup::update_many()
			.col_expr(
				gift_code_group::Column::PendingCodes,
				Func::greatest([
					Expr::col(gift_code_group::Column::PendingCodes)
						.sub(i32::try_from(inserted).unwrap_or(i32::MAX))
						.into(),
					Expr::value(0),
				])
				.into(),
			)
			.filter(gift_code_group::Column::Id.eq(group_id))
			.exec(&txn)
			.await?;
		txn.commit().await?;

		created += inserted;
		stalled = if inserted == 0 { stalled + 1 } else { 0 };
		if stalled >= STALLED_CHUNKS {
			tracing::error!(group_id, "gift code generation keeps colliding, stopping");
			return Ok(created);
		}
	}
}

async fn insert_codes(
	db: &impl ConnectionTrait,
	group: &gift_code_group::Model,
	count: usize,
) -> Result<usize, DbErr> {
	let length = usize::try_from(group.code_length).unwrap_or(DEFAULT_CODE_LENGTH);
	let mut batch = HashSet::with_capacity(count);
	while batch.len() < count {
		batch.insert(prefixed_code(group.prefix.as_deref(), length));
	}
	let rows = batch.into_iter().map(|code| gift_code::ActiveModel {
		id: ActiveValue::NotSet,
		code: Set(code),
		name: ActiveValue::NotSet,
		rewards: ActiveValue::NotSet,
		max_redemptions: ActiveValue::NotSet,
		starts_at: ActiveValue::NotSet,
		ends_at: ActiveValue::NotSet,
		enabled: Set(true),
		created_at: ActiveValue::NotSet,
		group_id: Set(Some(group.id)),
		redemptions: Set(0),
		first_exported_at: ActiveValue::NotSet,
	});
	let inserted = GiftCode::insert_many(rows)
		.on_conflict(
			OnConflict::column(gift_code::Column::Code)
				.do_nothing()
				.to_owned(),
		)
		.exec_without_returning(db)
		.await?;

	Ok(usize::try_from(inserted).unwrap_or_default())
}

fn view(
	group: gift_code_group::Model,
	stats: GroupStats,
	creator: Option<&(Uuid, Option<String>)>,
) -> Result<GroupView, EventError> {
	let now = Utc::now().fixed_offset();
	let status = if !group.enabled {
		CodeStatus::Disabled
	} else if group.ends_at.is_some_and(|ends_at| ends_at <= now) {
		CodeStatus::Ended
	} else if group
		.max_redemptions
		.zip(stats.fewest_redemptions)
		.is_some_and(|(max, fewest)| fewest >= max)
	{
		CodeStatus::UsedUp
	} else if group.starts_at.is_some_and(|starts_at| starts_at > now) {
		CodeStatus::Upcoming
	} else {
		CodeStatus::Active
	};
	Ok(GroupView {
		id: group.id,
		name: group.name,
		prefix: group.prefix,
		rewards: from_value(group.rewards)?,
		max_redemptions: group.max_redemptions,
		starts_at: group.starts_at,
		ends_at: group.ends_at,
		enabled: group.enabled,
		code_length: group.code_length,
		recipient_kind: RecipientKind::parse(&group.recipient_kind),
		recipient: group.recipient,
		notes: group.notes,
		one_per_player: group.one_per_player,
		status,
		pending_codes: group.pending_codes,
		codes: stats.codes,
		exported_codes: stats.exported_codes,
		redeemed_codes: stats.redeemed_codes,
		redemptions: stats.redemptions,
		created_by: creator.map(|(uuid, username)| PlayerRef {
			uuid: *uuid,
			username: username.clone(),
		}),
		created_at: group.created_at,
	})
}

async fn full_view(
	db: &impl ConnectionTrait,
	group: gift_code_group::Model,
) -> Result<GroupView, EventError> {
	let stats = stats_for(db, [group.id]).await?;
	let creators = creators_of(db, [&group].into_iter()).await?;
	let own = stats.get(&group.id).copied().unwrap_or_default();
	let creator = group.created_by.and_then(|id| creators.get(&id)).cloned();
	view(group, own, creator.as_ref())
}

async fn creators_of<'a>(
	db: &impl ConnectionTrait,
	groups: impl Iterator<Item = &'a gift_code_group::Model>,
) -> Result<HashMap<i32, (Uuid, Option<String>)>, DbErr> {
	let ids: Vec<i32> = groups.filter_map(|group| group.created_by).collect();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}

	Ok(User::find()
		.filter(entities::user::Column::Id.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.map(|player| (player.id, (player.minecraft_uuid, player.username)))
		.collect())
}

async fn stats_for(
	db: &impl ConnectionTrait,
	ids: impl IntoIterator<Item = i32>,
) -> Result<HashMap<i32, GroupStats>, DbErr> {
	let ids: Vec<i32> = ids.into_iter().collect();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}

	Ok(GiftCode::find()
		.select_only()
		.column(gift_code::Column::GroupId)
		.column_as(Expr::cust("COUNT(*)"), "codes")
		.column_as(
			Expr::cust("COUNT(*) FILTER (WHERE first_exported_at IS NOT NULL)"),
			"exported_codes",
		)
		.column_as(
			Expr::cust("COUNT(*) FILTER (WHERE redemptions > 0)"),
			"redeemed_codes",
		)
		.column_as(
			Expr::cust("COALESCE(SUM(redemptions), 0)::bigint"),
			"redemptions",
		)
		.column_as(Expr::cust("MIN(redemptions)"), "fewest_redemptions")
		.filter(gift_code::Column::GroupId.is_in(ids))
		.group_by(gift_code::Column::GroupId)
		.into_tuple::<(i32, i64, i64, i64, i64, Option<i32>)>()
		.all(db)
		.await?
		.into_iter()
		.map(
			|(id, codes, exported_codes, redeemed_codes, redemptions, fewest_redemptions)| {
				(
					id,
					GroupStats {
						codes,
						exported_codes,
						redeemed_codes,
						redemptions,
						fewest_redemptions,
					},
				)
			},
		)
		.collect())
}

fn filtered(filter: &GroupFilter, now: DateTimeWithTimeZone) -> Select<GiftCodeGroup> {
	let mut query = GiftCodeGroup::find();
	if let Some(search) = filter
		.search
		.as_deref()
		.map(str::trim)
		.filter(|text| !text.is_empty())
	{
		let pattern = format!("%{}%", escape_like(search));
		query = query.filter(
			Condition::any()
				.add(
					Expr::col((GiftCodeGroup, gift_code_group::Column::Name))
						.ilike(pattern.as_str()),
				)
				.add(
					Expr::col((GiftCodeGroup, gift_code_group::Column::Prefix))
						.ilike(pattern.as_str()),
				)
				.add(
					Expr::col((GiftCodeGroup, gift_code_group::Column::Recipient))
						.ilike(pattern.as_str()),
				)
				.add(
					Expr::col((GiftCodeGroup, gift_code_group::Column::Notes))
						.ilike(pattern.as_str()),
				),
		);
	}
	if let Some(kind) = filter.recipient_kind {
		query = query.filter(gift_code_group::Column::RecipientKind.eq(kind.label()));
	}
	if let Some(recipient) = filter
		.recipient
		.as_deref()
		.map(str::trim)
		.filter(|text| !text.is_empty())
	{
		query = query.filter(
			Expr::col((GiftCodeGroup, gift_code_group::Column::Recipient))
				.ilike(escape_like(recipient)),
		);
	}
	if let Some(status) = filter.status {
		query = query.filter(status_condition(status, now));
	}

	match filter.sort {
		GroupSort::Newest => query.order_by_desc(gift_code_group::Column::Id),
		GroupSort::Oldest => query.order_by_asc(gift_code_group::Column::Id),
		GroupSort::MostRedeemed => query
			.order_by(Expr::cust(TOTAL_REDEMPTIONS), Order::Desc)
			.order_by_desc(gift_code_group::Column::Id),
		GroupSort::Name => query
			.order_by_asc(gift_code_group::Column::Name)
			.order_by_desc(gift_code_group::Column::Id),
	}
}

fn status_condition(status: CodeStatus, now: DateTimeWithTimeZone) -> Condition {
	let enabled = || gift_code_group::Column::Enabled.eq(true);
	let running = || {
		Condition::any()
			.add(gift_code_group::Column::EndsAt.is_null())
			.add(gift_code_group::Column::EndsAt.gt(now))
	};
	let used_up = || {
		Condition::all()
			.add(gift_code_group::Column::MaxRedemptions.is_not_null())
			.add(Expr::cust(USED_UP))
	};

	match status {
		CodeStatus::Disabled => Condition::all().add(gift_code_group::Column::Enabled.eq(false)),
		CodeStatus::Ended => Condition::all()
			.add(enabled())
			.add(gift_code_group::Column::EndsAt.lte(now)),
		CodeStatus::UsedUp => Condition::all()
			.add(enabled())
			.add(running())
			.add(used_up()),
		CodeStatus::Upcoming => Condition::all()
			.add(enabled())
			.add(running())
			.add(used_up().not())
			.add(gift_code_group::Column::StartsAt.gt(now)),
		CodeStatus::Active => Condition::all()
			.add(enabled())
			.add(running())
			.add(used_up().not())
			.add(
				Condition::any()
					.add(gift_code_group::Column::StartsAt.is_null())
					.add(gift_code_group::Column::StartsAt.lte(now)),
			),
	}
}
