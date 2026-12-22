use std::collections::HashMap;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportResolution, SupportRuleMode},
	support_macros,
	support_rules,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	Set,
	prelude::DateTimeWithTimeZone,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		support::{
			SupportError,
			SupportResult,
			contacts,
			macros::{self, MacroActions, STALE_DAYS},
			settings::SupportSettings,
			staff::{
				access::{ManageGate, Need, StaffGate, SupportStaff},
				rules::may_auto,
				views::{open_json, user_names}
			}
		}
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) type LibraryGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;

const MAX_NAME_CHARS: usize = 100;
const MAX_URL_CHARS: usize = 500;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IdPath {
	pub(super) id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct MacroView {
	id: Uuid,
	name: String,
	body: String,
	category: Option<String>,
	actions: MacroActions,
	resolves: bool,
	resolves_as: Option<SupportResolution>,
	triage: bool,
	kb_url: Option<String>,
	owner_id: Option<i32>,
	owner_name: Option<String>,
	reviewed_at: Option<DateTimeWithTimeZone>,
	reviewed_by: Option<i32>,
	reviewed_by_name: Option<String>,
	stale: bool,
	created_by: Option<i32>,
	updated_at: DateTimeWithTimeZone,
	uses: i32
}

async fn views(
	db: &impl ConnectionTrait,
	rows: Vec<support_macros::Model>
) -> Result<Vec<MacroView>, DbErr> {
	let people: Vec<i32> = rows
		.iter()
		.flat_map(|row| [row.owner_id, row.reviewed_by])
		.flatten()
		.collect();
	let names = user_names(db, people).await?;
	Ok(rows.into_iter().map(|row| view(row, &names)).collect())
}

async fn one_view(
	db: &impl ConnectionTrait,
	found: support_macros::Model
) -> Result<MacroView, DbErr> {
	let names = user_names(
		db,
		[found.owner_id, found.reviewed_by].into_iter().flatten()
	)
	.await?;
	Ok(view(found, &names))
}

fn view(found: support_macros::Model, names: &HashMap<i32, String>) -> MacroView {
	let stale_before = Utc::now() - TimeDelta::days(STALE_DAYS);
	let actions = MacroActions::read(&found.actions);
	MacroView {
		resolves: actions.resolution.is_some(),
		resolves_as: actions.resolution,
		owner_name: found.owner_id.and_then(|id| names.get(&id).cloned()),
		reviewed_by_name: found.reviewed_by.and_then(|id| names.get(&id).cloned()),
		stale: found
			.reviewed_at
			.is_none_or(|reviewed| reviewed.with_timezone(&Utc) < stale_before),
		actions,
		id: found.id,
		name: found.name,
		body: found.body,
		category: found.category,
		triage: found.triage,
		kb_url: found.kb_url,
		owner_id: found.owner_id,
		reviewed_at: found.reviewed_at,
		reviewed_by: found.reviewed_by,
		created_by: found.created_by,
		updated_at: found.updated_at,
		uses: found.uses
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MacroListQuery {
	q: Option<String>,
	category: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct NewMacro {
	name: String,
	body: String,
	category: Option<String>,
	#[serde(default)]
	actions: MacroActions,
	#[serde(default)]
	triage: bool,
	kb_url: Option<String>,
	owner_id: Option<i32>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MacroUpdate {
	name: Option<String>,
	body: Option<String>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	category: Option<Option<String>>,
	actions: Option<MacroActions>,
	triage: Option<bool>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	kb_url: Option<Option<String>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	owner_id: Option<Option<i32>>,
	#[serde(default)]
	reviewed: bool
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RenderQuery {
	ticket_id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Rendered {
	content: String
}

fn check_name(name: &str) -> SupportResult<String> {
	let name = name.trim();
	if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
		return Err(SupportError::invalid(format!(
			"name must be 1 to {MAX_NAME_CHARS} characters"
		)));
	}
	Ok(name.to_owned())
}

fn check_body(body: &str, settings: &SupportSettings) -> SupportResult<()> {
	let max = settings.limits.max_message_chars;
	if body.trim().is_empty() || body.chars().count() > max {
		return Err(SupportError::invalid(format!(
			"body must be 1 to {max} characters"
		)));
	}
	macros::check_template(body).map_err(SupportError::invalid)
}

fn check_category(
	category: Option<String>,
	settings: &SupportSettings
) -> SupportResult<Option<String>> {
	match category.map(|category| category.trim().to_owned()) {
		Some(category) if category.is_empty() => Ok(None),
		Some(category) if !settings.has_category(&category) => Err(
			SupportError::invalid(format!("Unknown category {category}"))
		),
		other => Ok(other)
	}
}

fn check_link(link: Option<String>) -> SupportResult<Option<String>> {
	match link.map(|link| link.trim().to_owned()) {
		Some(link) if link.is_empty() => Ok(None),
		Some(link)
			if !link.starts_with("https://") || link.chars().count() > MAX_URL_CHARS =>
			Err(SupportError::invalid("kb_url must be an https link")),
		other => Ok(other)
	}
}

async fn check_owner(db: &impl ConnectionTrait, owner: Option<i32>) -> SupportResult<()> {
	if let Some(id) = owner
		&& User::find_by_id(id).one(db).await?.is_none()
	{
		return Err(SupportError::invalid("owner_id isn't a known user"));
	}
	Ok(())
}

async fn guard_auto_rules(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	macro_id: Uuid
) -> SupportResult<()> {
	if may_auto(staff) {
		return Ok(());
	}
	let sending = SupportRules::find()
		.filter(support_rules::Column::MacroId.eq(macro_id))
		.filter(support_rules::Column::Mode.eq(SupportRuleMode::AutoReply))
		.count(db)
		.await?;
	if sending > 0 {
		return Err(SupportError::Forbidden(
			"An automatic rule sends this macro, so changing it needs \
			 MANAGE_SUPPORT_RULES"
		));
	}
	Ok(())
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportMacros")
		.summary("Macros, for the picker and the editor")
		.description(
			"`q` searches names, `category` keeps one category (macros with no category \
			 always show). `stale` marks macros not reviewed in 90 days. `resolves` is \
			 true when sending the macro with its actions resolves the ticket, and \
			 `resolves_as` names the resolution. An `auto_reply` rule that sends the \
			 macro uses its own `set` instead of these actions. Requires \
			 `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	_staff: LibraryGate,
	Query(query): Query<MacroListQuery>
) -> SupportResult<Json<Vec<MacroView>>> {
	let mut select = SupportMacros::find().order_by_asc(support_macros::Column::Name);
	if let Some(text) = query
		.q
		.map(|text| text.trim().to_lowercase())
		.filter(|text| !text.is_empty())
	{
		select = select.filter(Expr::cust_with_values(
			"lower(support_macros.name) LIKE $1",
			[format!("%{}%", text.replace(['%', '_'], ""))]
		));
	}
	if let Some(category) = query.category.filter(|category| !category.is_empty()) {
		select = select.filter(
			support_macros::Column::Category
				.eq(category)
				.or(support_macros::Column::Category.is_null())
		);
	}
	let rows = select.all(&state.database).await?;
	Ok(Json(views(&state.database, rows).await?))
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportMacro")
		.summary("One macro")
		.description(
			"`resolves` and `resolves_as` say whether sending the macro with its \
			 actions resolves the ticket and as what. Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	_staff: LibraryGate,
	Path(path): Path<IdPath>
) -> SupportResult<Json<MacroView>> {
	let found = SupportMacros::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	Ok(Json(one_view(&state.database, found).await?))
}

pub(super) fn post_doc(op: TransformOperation) -> TransformOperation {
	op.id("createSupportMacro")
		.summary("Add a macro")
		.description(
			"`body` takes `{{player}}`, `{{ticket}}` and `{{os}}` blocks. An `{{os}}` \
			 block holds variants headed `{{windows}}`, `{{macos}}`, `{{linux}}`, \
			 `{{oneclient}}`, `{{vanilla}}` or a pair such as `{{windows oneclient}}`, \
			 and ends with `{{/os}}`. `actions` takes `status`, `resolution`, \
			 `resolution_detail`, `tags` and `requests`; a resolution resolves the \
			 ticket when the macro is sent. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn post(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Json(body): Json<NewMacro>
) -> SupportResult<(StatusCode, Json<MacroView>)> {
	let settings = state.settings.get();
	let name = check_name(&body.name)?;
	check_body(&body.body, &settings.support)?;
	let category = check_category(body.category, &settings.support)?;
	let kb_url = check_link(body.kb_url)?;
	body.actions.check().map_err(SupportError::invalid)?;
	check_owner(&state.database, body.owner_id).await?;
	let now = Utc::now().fixed_offset();
	let created = SupportMacros::insert(support_macros::ActiveModel {
		id: Set(Uuid::now_v7()),
		name: Set(name),
		body: Set(body.body),
		category: Set(category),
		actions: Set(json!(body.actions)),
		triage: Set(body.triage),
		kb_url: Set(kb_url),
		owner_id: Set(body.owner_id),
		reviewed_at: Set(Some(now)),
		reviewed_by: Set(Some(staff.user.id)),
		created_by: Set(Some(staff.user.id)),
		updated_at: Set(now),
		uses: Set(0)
	})
	.exec_with_returning(&state.database)
	.await?;
	Ok((
		StatusCode::CREATED,
		Json(one_view(&state.database, created).await?)
	))
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportMacro")
		.summary("Change a macro")
		.description(
			"Send only the fields that change. `category`, `kb_url` and `owner_id` take \
			 null to clear. `reviewed: true` marks the macro as reviewed now, which \
			 clears `stale`. Requires `MANAGE_SUPPORT`, and `MANAGE_SUPPORT_RULES` when \
			 an `auto_reply` rule sends the macro."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>,
	Json(body): Json<MacroUpdate>
) -> SupportResult<Json<MacroView>> {
	let settings = state.settings.get();
	let found = SupportMacros::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	guard_auto_rules(&state.database, &staff, found.id).await?;
	let now = Utc::now().fixed_offset();
	let mut active: support_macros::ActiveModel = found.into();
	if let Some(name) = &body.name {
		active.name = Set(check_name(name)?);
	}
	if let Some(text) = body.body {
		check_body(&text, &settings.support)?;
		active.body = Set(text);
	}
	if let Some(category) = body.category {
		active.category = Set(check_category(category, &settings.support)?);
	}
	if let Some(actions) = body.actions {
		actions.check().map_err(SupportError::invalid)?;
		active.actions = Set(json!(actions));
	}
	if let Some(triage) = body.triage {
		active.triage = Set(triage);
	}
	if let Some(link) = body.kb_url {
		active.kb_url = Set(check_link(link)?);
	}
	if let Some(owner) = body.owner_id {
		check_owner(&state.database, owner).await?;
		active.owner_id = Set(owner);
	}
	if body.reviewed {
		active.reviewed_at = Set(Some(now));
		active.reviewed_by = Set(Some(staff.user.id));
	}
	active.updated_at = Set(now);
	let updated = active.update(&state.database).await?;
	Ok(Json(one_view(&state.database, updated).await?))
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportMacro")
		.summary("Delete a macro")
		.description(
			"Rules that sent it keep working and only set their fields. Requires \
			 `MANAGE_SUPPORT`, and `MANAGE_SUPPORT_RULES` when an `auto_reply` rule \
			 sends the macro."
		)
		.tag("support")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>
) -> SupportResult<StatusCode> {
	guard_auto_rules(&state.database, &staff, path.id).await?;
	let deleted = SupportMacros::delete_by_id(path.id)
		.exec(&state.database)
		.await?;
	if deleted.rows_affected == 0 {
		return Err(SupportError::NotFound);
	}
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn render_doc(op: TransformOperation) -> TransformOperation {
	op.id("renderSupportMacro")
		.summary("A macro filled in for a ticket")
		.description(
			"Fills `{{player}}` and `{{ticket}}`, and picks the `{{os}}` variants from \
			 the ticket's log summary, `client_info` and source. Requires \
			 `VIEW_SUPPORT` and access to the ticket."
		)
		.tag("support")
}

pub(in crate::api) async fn rendered_for(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	found: &support_macros::Model,
	ticket: &support_tickets::Model
) -> SupportResult<String> {
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let summary = open_json(cipher, ticket.log_summary.clone())?;
	let info = open_json(cipher, ticket.client_info.clone())?;
	Ok(macros::render(
		&found.body,
		&macros::placeholders(&contact, ticket, summary.as_ref(), info.as_ref())
	))
}

pub(super) async fn render(
	State(state): State<ApiState>,
	StaffGate(staff): LibraryGate,
	Path(path): Path<IdPath>,
	Query(query): Query<RenderQuery>
) -> SupportResult<Json<Rendered>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let found = SupportMacros::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = SupportTickets::find_by_id(query.ticket_id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Read).await?;
	Ok(Json(Rendered {
		content: rendered_for(db, cipher, &found, &ticket).await?
	}))
}
