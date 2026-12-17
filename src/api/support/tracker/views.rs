use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{issue_saved_views, prelude::*};
use rand::Rng;
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	Set,
	sea_query::Condition
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
	access::{SAVE_ANY, Viewer},
	list::{Filters, Sql, check_sort},
	routes::{ReadGate, viewer_of}
};
use crate::api::{
	ApiState,
	support::{SupportError, SupportResult, staff::access::StaffGate}
};

type SaveGate = StaffGate<SAVE_ANY>;

const MAX_NAME_CHARS: usize = 80;
const MAX_OWN_VIEWS: usize = 100;
const SLUG_CHARS: usize = 40;

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ViewItem {
	slug: String,
	name: String,
	built_in: bool,
	mine: bool,
	can_edit: bool,
	filters: Filters,
	sort: String,
	needs_you_count: Option<i64>,
	created_at: DateTime<FixedOffset>,
	updated_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ViewList {
	items: Vec<ViewItem>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ViewPath {
	slug: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ViewBody {
	name: String,
	#[serde(default)]
	filters: Filters,
	#[serde(default = "score_sort")]
	sort: String
}

fn score_sort() -> String { "score".to_owned() }

#[derive(Debug, FromQueryResult)]
struct Count {
	count: i64
}

pub(super) fn filters_of(view: &issue_saved_views::Model) -> Filters {
	serde_json::from_value(view.filters.clone()).unwrap_or_default()
}

pub(super) async fn find(
	db: &impl ConnectionTrait,
	slug: &str
) -> Result<Option<issue_saved_views::Model>, DbErr> {
	IssueSavedViews::find()
		.filter(issue_saved_views::Column::Slug.eq(slug.trim().to_lowercase()))
		.one(db)
		.await
}

fn can_edit(viewer: &Viewer, view: &issue_saved_views::Model) -> bool {
	!view.built_in
		&& viewer.can_save_views()
		&& (view.owner_id == Some(viewer.user_id) || viewer.manages_settings())
}

fn item_of(
	viewer: &Viewer,
	view: issue_saved_views::Model,
	needs_you_count: Option<i64>
) -> ViewItem {
	ViewItem {
		filters: filters_of(&view),
		mine: view.owner_id == Some(viewer.user_id),
		can_edit: can_edit(viewer, &view),
		slug: view.slug,
		name: view.name,
		built_in: view.built_in,
		sort: view.sort,
		needs_you_count,
		created_at: view.created_at,
		updated_at: view.updated_at
	}
}

async fn needs_you_count(
	db: &impl ConnectionTrait,
	viewer: &Viewer
) -> Result<i64, DbErr> {
	let mut sql = Sql::default();
	let rule = sql.needs_you_rule(viewer, "n", "np");
	let text = format!(
		"SELECT count(*) AS count FROM support_needs_you n LEFT JOIN support_projects \
		 np ON np.id = n.project_id WHERE {rule}"
	);
	Ok(Count::find_by_statement(sql.statement(&text))
		.one(db)
		.await?
		.map_or(0, |found| found.count))
}

fn slug_of(name: &str) -> String {
	let mut slug = String::new();
	for character in name.chars().flat_map(char::to_lowercase) {
		if character.is_ascii_alphanumeric() {
			slug.push(character);
		} else if !slug.is_empty() && !slug.ends_with('-') {
			slug.push('-');
		}
		if slug.len() >= SLUG_CHARS {
			break;
		}
	}
	let base = slug.trim_matches('-');
	let suffix: u32 = rand::rng().random();
	if base.is_empty() {
		format!("view-{suffix:08x}")
	} else {
		format!("{base}-{suffix:08x}")
	}
}

fn checked(body: ViewBody) -> SupportResult<(String, Filters, String)> {
	let name = body.name.trim().to_owned();
	if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
		return Err(SupportError::invalid(format!(
			"Give the view a name of 1 to {MAX_NAME_CHARS} characters"
		)));
	}
	let filters = body.filters.saved();
	filters.check()?;
	check_sort(&body.sort)?;
	Ok((name, filters, body.sort))
}

fn stored(filters: &Filters) -> SupportResult<serde_json::Value> {
	serde_json::to_value(filters)
		.map_err(|error| SupportError::Internal(error.to_string()))
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listIssueViews")
		.summary("Built-in views and the caller's saved views")
		.description(
			"Built-ins come first, then the caller's own views by name. \
			 `needs_you_count` is set on the `needs-you` built-in: every open Needs you \
			 item the caller can act on, including ones whose issue they can't see. \
			 `can_edit` is false on built-ins."
		)
		.tag("issues")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	gate: ReadGate
) -> SupportResult<Json<ViewList>> {
	let viewer = viewer_of(&state, &gate).await?;
	let db = &state.database;
	let views = IssueSavedViews::find()
		.filter(
			Condition::any()
				.add(issue_saved_views::Column::BuiltIn.eq(true))
				.add(issue_saved_views::Column::OwnerId.eq(viewer.user_id))
		)
		.order_by_desc(issue_saved_views::Column::BuiltIn)
		.order_by_asc(issue_saved_views::Column::CreatedAt)
		.all(db)
		.await?;
	let count = needs_you_count(db, &viewer).await?;
	let (mut built_in, mut own): (Vec<_>, Vec<_>) =
		views.into_iter().partition(|view| view.built_in);
	let order = ["needs-you", "next", "all-open", "drafts"];
	built_in.sort_by_key(|view| {
		order
			.iter()
			.position(|slug| *slug == view.slug)
			.unwrap_or(order.len())
	});
	own.sort_by_key(|view| view.name.to_lowercase());
	Ok(Json(ViewList {
		items: built_in
			.into_iter()
			.chain(own)
			.map(|view| {
				let count = (view.slug == "needs-you").then_some(count);
				item_of(&viewer, view, count)
			})
			.collect()
	}))
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getIssueView")
		.summary("One saved view")
		.description(
			"Anyone who can use the tracker can open any view by its slug. The issues \
			 it lists still follow the caller's own access."
		)
		.tag("issues")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	gate: ReadGate,
	Path(path): Path<ViewPath>
) -> SupportResult<Json<ViewItem>> {
	let viewer = viewer_of(&state, &gate).await?;
	let db = &state.database;
	let view = find(db, &path.slug).await?.ok_or(SupportError::NotFound)?;
	let count = if view.slug == "needs-you" {
		Some(needs_you_count(db, &viewer).await?)
	} else {
		None
	};
	Ok(Json(item_of(&viewer, view, count)))
}

pub(super) fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createIssueView")
		.summary("Save the current filters and sort as a view")
		.description(
			"The slug comes from the name plus a random suffix. `needs_you`, \
			 `no_open_pr`, `my_projects` and `drafts` are only for built-ins and are \
			 dropped. Up to 100 views each. Needs `VIEW_ISSUES` or `SUPPORT_DEV`."
		)
		.tag("issues")
}

pub(super) async fn create(
	State(state): State<ApiState>,
	StaffGate(staff): SaveGate,
	Json(body): Json<ViewBody>
) -> SupportResult<Json<ViewItem>> {
	let viewer = Viewer::of(&state.database, &staff).await?;
	let (name, filters, sort) = checked(body)?;
	let db = &state.database;
	let owned = IssueSavedViews::find()
		.filter(issue_saved_views::Column::OwnerId.eq(viewer.user_id))
		.count(db)
		.await?;
	if usize::try_from(owned).unwrap_or(usize::MAX) >= MAX_OWN_VIEWS {
		return Err(SupportError::conflict(
			"too_many_views",
			"You have 100 saved views already. Delete one first."
		));
	}
	let now = Utc::now().fixed_offset();
	let view = issue_saved_views::ActiveModel {
		id: Set(Uuid::now_v7()),
		slug: Set(slug_of(&name)),
		name: Set(name),
		owner_id: Set(Some(viewer.user_id)),
		built_in: Set(false),
		filters: Set(stored(&filters)?),
		sort: Set(sort),
		created_at: Set(now),
		updated_at: Set(now)
	}
	.insert(db)
	.await?;
	tracing::info!(by = viewer.user_id, slug = view.slug, "Saved an issue view");
	Ok(Json(item_of(&viewer, view, None)))
}

async fn editable(
	state: &ApiState,
	viewer: &Viewer,
	slug: &str
) -> SupportResult<issue_saved_views::Model> {
	let view = find(&state.database, slug)
		.await?
		.ok_or(SupportError::NotFound)?;
	if view.built_in {
		return Err(SupportError::Forbidden("Built-in views can't be changed"));
	}
	if !can_edit(viewer, &view) {
		return Err(SupportError::Forbidden(
			"Only the view's owner or someone with MANAGE_ISSUES can change it"
		));
	}
	Ok(view)
}

pub(super) fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateIssueView")
		.summary("Rename or change a saved view")
		.description(
			"Replaces the name, filters and sort. The slug stays, so links keep \
			 working. Owner or `MANAGE_ISSUES` only; built-ins are locked."
		)
		.tag("issues")
}

pub(super) async fn update(
	State(state): State<ApiState>,
	StaffGate(staff): SaveGate,
	Path(path): Path<ViewPath>,
	Json(body): Json<ViewBody>
) -> SupportResult<Json<ViewItem>> {
	let viewer = Viewer::of(&state.database, &staff).await?;
	let view = editable(&state, &viewer, &path.slug).await?;
	let (name, filters, sort) = checked(body)?;
	let mut active: issue_saved_views::ActiveModel = view.into();
	active.name = Set(name);
	active.filters = Set(stored(&filters)?);
	active.sort = Set(sort);
	active.updated_at = Set(Utc::now().fixed_offset());
	let view = active.update(&state.database).await?;
	tracing::info!(
		by = viewer.user_id,
		slug = view.slug,
		"Changed an issue view"
	);
	Ok(Json(item_of(&viewer, view, None)))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Deleted {
	deleted: bool
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteIssueView")
		.summary("Delete a saved view")
		.description("Owner or `MANAGE_ISSUES` only. Built-ins can't be deleted.")
		.tag("issues")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): SaveGate,
	Path(path): Path<ViewPath>
) -> SupportResult<Json<Deleted>> {
	let viewer = Viewer::of(&state.database, &staff).await?;
	let view = editable(&state, &viewer, &path.slug).await?;
	IssueSavedViews::delete_by_id(view.id)
		.exec(&state.database)
		.await?;
	tracing::info!(
		by = viewer.user_id,
		slug = view.slug,
		"Deleted an issue view"
	);
	Ok(Json(Deleted { deleted: true }))
}

#[cfg(test)]
mod tests {
	use super::slug_of;

	#[test]
	fn slugs_are_lowercase_dashes_with_a_suffix() {
		let slug = slug_of("  My P0 crashes!! (Chatting) ");
		assert!(slug.starts_with("my-p0-crashes-chatting-"), "{slug}");
		assert_eq!(slug.len(), "my-p0-crashes-chatting-".len() + 8);
		assert!(slug_of("???").starts_with("view-"));
		assert!(slug_of(&"a".repeat(200)).len() <= 40 + 9);
	}
}
