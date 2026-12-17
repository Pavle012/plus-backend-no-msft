use std::collections::{HashMap, HashSet};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, RawQuery, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{gift_code, gift_code_group, gift_code_redemption, prelude::*};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ActiveValue, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait,
	JoinType, Order, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
	RelationTrait, Select, Set, SqlErr,
	prelude::{DateTimeWithTimeZone, Expr, Json as JsonValue},
	sea_query::{Func, NullOrdering, SelectStatement, extension::postgres::PgExpr as _},
};
use serde::{Deserialize, Serialize};
use serde_json::{from_value, to_value};
use uuid::Uuid;

use super::{
	EventError,
	gift_code_revoke::{RevokeSummary, delete_codes, revoke_codes},
	rewards::{self, Granted, Reward},
};
use crate::{
	api::{
		ApiState,
		admin_audit,
		permissions::{Caller, Require, perm},
		v1::discounts::{enabled_by_default, escape_like},
	},
	store::pricing::normalise_code,
	utils::{
		code::prefixed_code,
		pagination::{NumberedPage, PageQuery, fetch_page},
	},
};

const GENERATED_LENGTH: usize = 12;
const MAX_REWARDS: usize = 20;
const MAX_BULK_IDS: usize = 1000;
const GENERATE_ATTEMPTS: usize = 8;
pub(super) const CODE_LENGTHS: std::ops::RangeInclusive<usize> = 6..=16;
const PREFIX_LENGTHS: std::ops::RangeInclusive<usize> = 2..=12;

#[derive(Debug, Deserialize, JsonSchema)]
struct GiftCodeBody {
	/// Generated when left out on create, kept when left out on update.
	#[serde(default)]
	code: Option<String>,
	name: String,
	rewards: Vec<Reward>,
	/// Across all players. Unlimited when left out.
	#[serde(default)]
	max_redemptions: Option<i32>,
	#[serde(default)]
	starts_at: Option<DateTimeWithTimeZone>,
	#[serde(default)]
	ends_at: Option<DateTimeWithTimeZone>,
	#[serde(default = "enabled_by_default")]
	enabled: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct GroupRef {
	id: i32,
	name: String,
	prefix: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GiftCodeView {
	id: i32,
	code: String,
	name: String,
	group: Option<GroupRef>,
	rewards: Vec<Reward>,
	max_redemptions: Option<i32>,
	starts_at: Option<DateTimeWithTimeZone>,
	ends_at: Option<DateTimeWithTimeZone>,
	enabled: bool,
	status: CodeStatus,
	redemptions: i32,
	first_exported_at: Option<DateTimeWithTimeZone>,
	created_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum CodeList {
	Page(NumberedPage<GiftCodeView>),
	Ungrouped(Vec<GiftCodeView>),
}

#[derive(Debug, Serialize, JsonSchema)]
struct RedemptionView {
	player: Uuid,
	username: Option<String>,
	granted: Vec<Granted>,
	redeemed_at: DateTimeWithTimeZone,
	revoked_at: Option<DateTimeWithTimeZone>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum CodeStatus {
	Active,
	Disabled,
	Upcoming,
	Ended,
	UsedUp,
}

impl CodeStatus {
	pub(super) fn label(self) -> &'static str {
		match self {
			Self::Active => "active",
			Self::Disabled => "disabled",
			Self::Upcoming => "upcoming",
			Self::Ended => "ended",
			Self::UsedUp => "used_up",
		}
	}
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum CodeSort {
	#[default]
	Newest,
	Oldest,
	MostRedeemed,
	EndingSoonest,
	Code,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
pub(super) struct CodeFilter {
	search: Option<String>,
	status: Option<CodeStatus>,
	pub(super) group_id: Option<i32>,
	#[serde(default)]
	pub(super) ungrouped: bool,
	#[serde(default)]
	sort: CodeSort,
}


#[derive(Debug, Deserialize, JsonSchema)]
struct GenerateQuery {
	prefix: Option<String>,
	length: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GeneratedCode {
	code: String,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum BulkAction {
	Enable,
	Disable,
	Delete,
	Revoke,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BulkBody {
	ids: Vec<i32>,
	action: BulkAction,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BulkResult {
	affected: u64,
	revoked: Option<RevokeSummary>,
}

pub(super) struct Settings {
	pub(super) name: String,
	pub(super) rewards: JsonValue,
	pub(super) max_redemptions: Option<i32>,
	pub(super) starts_at: Option<DateTimeWithTimeZone>,
	pub(super) ends_at: Option<DateTimeWithTimeZone>,
	pub(super) enabled: bool,
}

impl Settings {
	pub(super) fn of(code: &gift_code::Model, group: Option<&gift_code_group::Model>) -> Self {
		match group {
			Some(group) => Self {
				name: group.name.clone(),
				rewards: group.rewards.clone(),
				max_redemptions: group.max_redemptions,
				starts_at: group.starts_at,
				ends_at: group.ends_at,
				enabled: code.enabled && group.enabled,
			},
			None => Self {
				name: code.name.clone().unwrap_or_default(),
				rewards: code
					.rewards
					.clone()
					.unwrap_or_else(|| JsonValue::Array(Vec::new())),
				max_redemptions: code.max_redemptions,
				starts_at: code.starts_at,
				ends_at: code.ends_at,
				enabled: code.enabled,
			},
		}
	}

	pub(super) fn status(&self, redemptions: i32, now: DateTimeWithTimeZone) -> CodeStatus {
		if !self.enabled {
			CodeStatus::Disabled
		} else if self.ends_at.is_some_and(|ends_at| ends_at <= now) {
			CodeStatus::Ended
		} else if self.max_redemptions.is_some_and(|max| redemptions >= max) {
			CodeStatus::UsedUp
		} else if self.starts_at.is_some_and(|starts_at| starts_at > now) {
			CodeStatus::Upcoming
		} else {
			CodeStatus::Active
		}
	}
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/gift-codes",
			get_with(self::list, self::list_doc).post_with(self::create, self::create_doc),
		)
		.api_route(
			"/admin/gift-codes/generate",
			get_with(self::generate, self::generate_doc),
		)
		.api_route(
			"/admin/gift-codes/bulk",
			post_with(self::bulk, self::bulk_doc),
		)
		.api_route(
			"/admin/gift-codes/{id}",
			post_with(self::update, self::update_doc).delete_with(self::remove, self::remove_doc),
		)
		.api_route(
			"/admin/gift-codes/{id}/redemptions",
			get_with(self::redemptions, self::redemptions_doc),
		)
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGiftCodes")
		.summary("List gift codes")
		.description(
			"Lists gift codes, paged by `nb` per 1-indexed `page` and narrowed \
			 by any of the query fields. `group_id` keeps one group's codes and \
			 `ungrouped` keeps codes outside any group. A grouped code shows its \
			 group's name, rewards and schedule. Without any query string it \
			 returns every code outside a group as a plain array, newest first, \
			 for older dashboards. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createGiftCode")
		.summary("Create a gift code")
		.description(
			"Creates a code that grants every one of its `rewards`, the same \
			 rewards an event hands out, once per player. A `code` of 4 to 32 \
			 letters, digits or hyphens is stored uppercase; left out, one is \
			 generated. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn generate_doc(op: TransformOperation) -> TransformOperation {
	op.id("generateGiftCode")
		.summary("Suggest an unused gift code")
		.description(
			"Returns a random code no gift code uses yet, from uppercase letters \
			 and digits without look-alike characters. `prefix` is 2 to 12 \
			 letters or digits and is joined with a hyphen; `length` is 6 to 16 \
			 random characters, 12 by default. Nothing is saved. Requires \
			 `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn bulk_doc(op: TransformOperation) -> TransformOperation {
	op.id("bulkGiftCodes")
		.summary("Enable, disable, delete or revoke many gift codes")
		.description(
			"Applies `action` to up to 1000 gift codes by id and returns how \
			 many changed. Deleting keeps what players already received. \
			 `revoke` takes back what each code granted and disables it, as \
			 the single-code revoke does, and returns what was taken back in \
			 `revoked`. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateGiftCode")
		.summary("Replace a gift code")
		.description(
			"Replaces a gift code's settings. Leaving `code` out keeps it. \
			 Redemptions already made are kept. Codes in a group are changed \
			 through the group instead. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteGiftCode")
		.summary("Delete a gift code")
		.description(
			"Deletes a gift code and its redemptions. What was already granted \
			 is kept. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

fn redemptions_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGiftCodeRedemptions")
		.summary("List a gift code's redemptions")
		.description(
			"Lists who redeemed a gift code and what they received, oldest first. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	RawQuery(raw): RawQuery,
	Query(filter): Query<CodeFilter>,
	Query(page): Query<PageQuery>,
) -> Result<Json<CodeList>, EventError> {
	if raw.is_none_or(|raw| raw.is_empty()) {
		return GiftCode::find()
			.filter(gift_code::Column::GroupId.is_null())
			.order_by_desc(gift_code::Column::CreatedAt)
			.all(&state.database)
			.await?
			.into_iter()
			.map(|code| view(code, None))
			.collect::<Result<_, _>>()
			.map(|codes| Json(CodeList::Ungrouped(codes)));
	}
	let rows = fetch_page(
		sorted(matching(&filter, Utc::now().fixed_offset()), filter.sort),
		&state.database,
		page,
	)
	.await?;
	let groups = groups_of(&state.database, rows.items.iter()).await?;

	let mut items = Vec::with_capacity(rows.items.len());
	for code in rows.items {
		let group = code.group_id.and_then(|id| groups.get(&id));
		items.push(view(code, group)?);
	}

	Ok(Json(CodeList::Page(NumberedPage {
		items,
		total_items: rows.total_items,
		total_pages: rows.total_pages,
	})))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn create(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Json(body): Json<GiftCodeBody>,
) -> Result<Json<GiftCodeView>, EventError> {
	let mut row = checked_row(&state.database, &body, ActiveValue::NotSet).await?;
	if body.code.is_none() {
		row.code = Set(unused_code(&state.database, None, GENERATED_LENGTH).await?);
	}
	let code = row.insert(&state.database).await.map_err(code_conflict)?;
	admin_audit::note_target("gift_code_id", code.id);

	Ok(Json(view(code, None)?))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn generate(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Query(query): Query<GenerateQuery>,
) -> Result<Json<GeneratedCode>, EventError> {
	let prefix = checked_prefix(query.prefix.as_deref())?;
	let length = query.length.unwrap_or(GENERATED_LENGTH);
	if !CODE_LENGTHS.contains(&length) {
		return Err(EventError::Invalid("Code length must be 6 to 16"));
	}
	let code = unused_code(&state.database, prefix.as_deref(), length).await?;

	Ok(Json(GeneratedCode { code }))
}

#[tracing::instrument(level = "debug", skip(state, auth))]
async fn bulk(
	State(state): State<ApiState>,
	auth: Require<{ perm::MANAGE_EVENTS }>,
	Json(body): Json<BulkBody>,
) -> Result<Json<BulkResult>, EventError> {
	if body.ids.is_empty() || body.ids.len() > MAX_BULK_IDS {
		return Err(EventError::Invalid("Pick 1 to 1000 gift codes"));
	}
	if matches!(body.action, BulkAction::Revoke) {
		let staff = match auth.0 {
			Caller::Player(player) => Some(player.id),
			Caller::Key { .. } => None,
		};
		let (summary, codes) = revoke_codes(&state, &body.ids, None, true, staff).await?;
		return Ok(Json(BulkResult {
			affected: u64::try_from(codes).unwrap_or_default(),
			revoked: Some(summary),
		}));
	}
	let ids = gift_code::Column::Id.is_in(body.ids);
	let affected = match body.action {
		BulkAction::Revoke => 0,
		BulkAction::Delete => delete_codes(&state.database, ids).await?,
		BulkAction::Enable | BulkAction::Disable => {
			GiftCode::update_many()
				.col_expr(
					gift_code::Column::Enabled,
					Expr::value(matches!(body.action, BulkAction::Enable)),
				)
				.filter(ids)
				.exec(&state.database)
				.await?
				.rows_affected
		}
	};

	Ok(Json(BulkResult {
		affected,
		revoked: None,
	}))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn update(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
	Json(body): Json<GiftCodeBody>,
) -> Result<Json<GiftCodeView>, EventError> {
	let existing = GiftCode::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(EventError::NotFound)?;
	if existing.group_id.is_some() {
		return Err(EventError::Invalid(
			"This code belongs to a group, so edit the group instead",
		));
	}
	let row = checked_row(&state.database, &body, ActiveValue::Unchanged(id)).await?;
	let code = GiftCode::update(row)
		.exec(&state.database)
		.await
		.map_err(|error| match error {
			DbErr::RecordNotUpdated => EventError::NotFound,
			error => code_conflict(error),
		})?;

	Ok(Json(view(code, None)?))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn remove(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
) -> Result<StatusCode, EventError> {
	if delete_codes(&state.database, gift_code::Column::Id.eq(id)).await? == 0 {
		return Err(EventError::NotFound);
	}

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn redemptions(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(id): Path<i32>,
) -> Result<Json<Vec<RedemptionView>>, EventError> {
	GiftCodeRedemption::find()
		.filter(gift_code_redemption::Column::GiftCodeId.eq(id))
		.find_also_related(User)
		.order_by_asc(gift_code_redemption::Column::RedeemedAt)
		.all(&state.database)
		.await?
		.into_iter()
		.filter_map(|(redemption, player)| Some((redemption, player?)))
		.map(|(redemption, player)| {
			Ok(RedemptionView {
				player: player.minecraft_uuid,
				username: player.username,
				granted: from_value(redemption.granted)?,
				redeemed_at: redemption.redeemed_at,
				revoked_at: redemption.revoked_at,
			})
		})
		.collect::<Result<_, _>>()
		.map(Json)
}

fn view(
	code: gift_code::Model,
	group: Option<&gift_code_group::Model>,
) -> Result<GiftCodeView, EventError> {
	let settings = Settings::of(&code, group);
	let status = settings.status(code.redemptions, Utc::now().fixed_offset());
	Ok(GiftCodeView {
		id: code.id,
		code: code.code,
		name: settings.name,
		group: group.map(|group| GroupRef {
			id: group.id,
			name: group.name.clone(),
			prefix: group.prefix.clone(),
		}),
		rewards: from_value(settings.rewards)?,
		max_redemptions: settings.max_redemptions,
		starts_at: settings.starts_at,
		ends_at: settings.ends_at,
		enabled: settings.enabled,
		status,
		redemptions: code.redemptions,
		first_exported_at: code.first_exported_at,
		created_at: code.created_at,
	})
}

pub(super) async fn groups_of<'a>(
	db: &impl ConnectionTrait,
	codes: impl Iterator<Item = &'a gift_code::Model>,
) -> Result<HashMap<i32, gift_code_group::Model>, DbErr> {
	let ids: HashSet<i32> = codes.filter_map(|code| code.group_id).collect();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}

	Ok(GiftCodeGroup::find()
		.filter(gift_code_group::Column::Id.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.map(|group| (group.id, group))
		.collect())
}

fn effective(own: gift_code::Column, shared: gift_code_group::Column) -> Expr {
	Expr::expr(Func::coalesce([
		Expr::col((GiftCode, own)).into(),
		Expr::col((GiftCodeGroup, shared)).into(),
	]))
}

pub(super) fn matching(filter: &CodeFilter, now: DateTimeWithTimeZone) -> Select<GiftCode> {
	matching_from(
		GiftCode::find().join(JoinType::LeftJoin, gift_code::Relation::GiftCodeGroup.def()),
		filter,
		now,
	)
}

pub(super) fn matching_from(
	mut query: Select<GiftCode>,
	filter: &CodeFilter,
	now: DateTimeWithTimeZone,
) -> Select<GiftCode> {
	if let Some(search) = filter
		.search
		.as_deref()
		.map(str::trim)
		.filter(|text| !text.is_empty())
	{
		let pattern = format!("%{}%", escape_like(search));
		query = query.filter(
			Condition::any()
				.add(Expr::col((GiftCode, gift_code::Column::Code)).ilike(pattern.as_str()))
				.add(
					effective(gift_code::Column::Name, gift_code_group::Column::Name)
						.ilike(pattern.as_str()),
				)
				.add(
					Expr::col((GiftCodeGroup, gift_code_group::Column::Recipient))
						.ilike(pattern.as_str()),
				)
				.add(
					Expr::col((GiftCodeGroup, gift_code_group::Column::Prefix))
						.ilike(pattern.as_str()),
				),
		);
	}
	if let Some(group_id) = filter.group_id {
		query = query.filter(gift_code::Column::GroupId.eq(group_id));
	} else if filter.ungrouped {
		query = query.filter(gift_code::Column::GroupId.is_null());
	}
	if let Some(status) = filter.status {
		query = query.filter(status_condition(status, now));
	}

	query
}

fn sorted(query: Select<GiftCode>, sort: CodeSort) -> Select<GiftCode> {
	match sort {
		CodeSort::Newest => query.order_by_desc(gift_code::Column::Id),
		CodeSort::Oldest => query.order_by_asc(gift_code::Column::Id),
		CodeSort::MostRedeemed => query
			.order_by_desc(gift_code::Column::Redemptions)
			.order_by_desc(gift_code::Column::Id),
		CodeSort::EndingSoonest => query
			.order_by_with_nulls(
				effective(gift_code::Column::EndsAt, gift_code_group::Column::EndsAt),
				Order::Asc,
				NullOrdering::Last,
			)
			.order_by_desc(gift_code::Column::Id),
		CodeSort::Code => query.order_by_asc(gift_code::Column::Code),
	}
}

fn ids_of(select: Select<GiftCode>) -> SelectStatement {
	select
		.select_only()
		.column(gift_code::Column::Id)
		.into_query()
}

fn status_condition(status: CodeStatus, now: DateTimeWithTimeZone) -> Condition {
	let ends_at = || effective(gift_code::Column::EndsAt, gift_code_group::Column::EndsAt);
	let starts_at = || {
		effective(
			gift_code::Column::StartsAt,
			gift_code_group::Column::StartsAt,
		)
	};
	let max = || {
		effective(
			gift_code::Column::MaxRedemptions,
			gift_code_group::Column::MaxRedemptions,
		)
	};
	let redemptions = || Expr::col((GiftCode, gift_code::Column::Redemptions));
	let group_enabled = || Expr::col((GiftCodeGroup, gift_code_group::Column::Enabled));

	let live = || {
		Condition::all()
			.add(Expr::col((GiftCode, gift_code::Column::Enabled)).eq(true))
			.add(
				Condition::any()
					.add(group_enabled().is_null())
					.add(group_enabled().eq(true)),
			)
	};
	let running = || {
		Condition::any()
			.add(ends_at().is_null())
			.add(ends_at().gt(now))
	};
	let left = || {
		Condition::any()
			.add(max().is_null())
			.add(redemptions().lt(max()))
	};

	match status {
		CodeStatus::Disabled => live().not(),
		CodeStatus::Ended => live().add(ends_at().lte(now)),
		CodeStatus::UsedUp => live()
			.add(running())
			.add(max().is_not_null())
			.add(redemptions().gte(max())),
		CodeStatus::Upcoming => live().add(running()).add(left()).add(starts_at().gt(now)),
		CodeStatus::Active => live().add(running()).add(left()).add(
			Condition::any()
				.add(starts_at().is_null())
				.add(starts_at().lte(now)),
		),
	}
}

fn code_conflict(error: DbErr) -> EventError {
	match error.sql_err() {
		Some(SqlErr::UniqueConstraintViolation(_)) => EventError::CodeTaken,
		_ => error.into(),
	}
}

fn valid_code(code: &str) -> bool {
	(4..=32).contains(&code.len())
		&& code
			.chars()
			.all(|char| char.is_ascii_alphanumeric() || char == '-')
		&& !code.starts_with('-')
		&& !code.ends_with('-')
}

pub(super) fn checked_prefix(prefix: Option<&str>) -> Result<Option<String>, EventError> {
	let Some(prefix) = prefix
		.map(normalise_code)
		.filter(|prefix| !prefix.is_empty())
	else {
		return Ok(None);
	};
	if !PREFIX_LENGTHS.contains(&prefix.len())
		|| !prefix.chars().all(|char| char.is_ascii_alphanumeric())
	{
		return Err(EventError::Invalid(
			"A prefix must be 2 to 12 letters or digits",
		));
	}

	Ok(Some(prefix))
}

pub(super) async fn checked_settings(
	db: &impl ConnectionTrait,
	name: &str,
	rewards: &[Reward],
	max_redemptions: Option<i32>,
	starts_at: Option<DateTimeWithTimeZone>,
	ends_at: Option<DateTimeWithTimeZone>,
) -> Result<(), EventError> {
	if name.trim().is_empty() {
		return Err(EventError::Invalid("Name must not be empty"));
	}
	if rewards.is_empty() || rewards.len() > MAX_REWARDS {
		return Err(EventError::Invalid("A gift code needs 1 to 20 rewards"));
	}
	if max_redemptions.is_some_and(|max| max < 1) {
		return Err(EventError::Invalid("Max redemptions must be at least 1"));
	}
	if let (Some(starts_at), Some(ends_at)) = (starts_at, ends_at)
		&& ends_at <= starts_at
	{
		return Err(EventError::Invalid("A gift code must end after it starts"));
	}
	rewards::validate(db, rewards).await?;

	Ok(())
}

async fn checked_row(
	db: &impl ConnectionTrait,
	body: &GiftCodeBody,
	id: ActiveValue<i32>,
) -> Result<gift_code::ActiveModel, EventError> {
	let code = body.code.as_deref().map(normalise_code);
	if code.as_deref().is_some_and(|code| !valid_code(code)) {
		return Err(EventError::Invalid(
			"A code must be 4 to 32 letters, digits or hyphens, and can't start or end with a hyphen",
		));
	}
	checked_settings(
		db,
		&body.name,
		&body.rewards,
		body.max_redemptions,
		body.starts_at,
		body.ends_at,
	)
	.await?;

	Ok(gift_code::ActiveModel {
		id,
		code: code.map_or(ActiveValue::NotSet, Set),
		name: Set(Some(body.name.trim().to_owned())),
		rewards: Set(Some(to_value(&body.rewards)?)),
		max_redemptions: Set(body.max_redemptions),
		starts_at: Set(body.starts_at),
		ends_at: Set(body.ends_at),
		enabled: Set(body.enabled),
		created_at: ActiveValue::NotSet,
		group_id: ActiveValue::NotSet,
		redemptions: ActiveValue::NotSet,
		first_exported_at: ActiveValue::NotSet,
	})
}

async fn unused_code(
	db: &impl ConnectionTrait,
	prefix: Option<&str>,
	length: usize,
) -> Result<String, EventError> {
	for _ in 0..GENERATE_ATTEMPTS {
		let code = prefixed_code(prefix, length);
		let taken = GiftCode::find()
			.filter(gift_code::Column::Code.eq(&code))
			.count(db)
			.await? > 0;
		if !taken {
			return Ok(code);
		}
	}

	Err(EventError::OutOfCodes)
}
