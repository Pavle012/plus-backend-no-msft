use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::{NaiveDate, Utc};
use entities::{prelude::*, support_kb_articles, support_macros};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	Set,
	prelude::DateTimeWithTimeZone
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		contacts,
		kb::{self, CategoryCoverage},
		staff::{
			access::{ManageGate, StaffGate},
			macros::{IdPath, LibraryGate},
			views::user_names
		}
	}
};

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ArticlesQuery {
	fresh: Option<bool>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ArticleView {
	id: Uuid,
	path: String,
	title: String,
	category: Option<String>,
	keywords: Vec<String>,
	url: Option<String>,
	last_commit_at: Option<DateTimeWithTimeZone>,
	confirmed_by: Option<i32>,
	confirmed_by_name: Option<String>,
	confirmed_at: Option<DateTimeWithTimeZone>,
	fresh: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Articles {
	fresh_since: Option<NaiveDate>,
	total: usize,
	articles: Vec<ArticleView>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Coverage {
	fresh_since: Option<NaiveDate>,
	categories: Vec<CategoryCoverage>
}

fn view(
	article: support_kb_articles::Model,
	fresh_since: Option<NaiveDate>,
	help_url: &str
) -> ArticleView {
	ArticleView {
		fresh: kb::is_fresh(&article, kb::cutoff(fresh_since)),
		url: kb::article_url(help_url, &article.path),
		id: article.id,
		path: article.path,
		title: article.title,
		category: article.category,
		keywords: article.keywords,
		last_commit_at: article.last_commit_at,
		confirmed_by: article.confirmed_by,
		confirmed_by_name: None,
		confirmed_at: article.confirmed_at
	}
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportKbArticles")
		.summary("Synced Knowledgebase articles")
		.description(
			"`total` counts the articles listed. An article is fresh when its last \
			 commit or its last re-confirm is on or after `support_kb.fresh_since`. \
			 Stale articles stay out of deflection and the agent's sources. \
			 `fresh=false` lists only the stale ones, `fresh=true` only the fresh ones. \
			 Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	_staff: LibraryGate,
	Query(query): Query<ArticlesQuery>
) -> SupportResult<Json<Articles>> {
	let settings = state.settings.get();
	let fresh_since = settings.support_kb.fresh_since;
	let mut rows = kb::index(&state.database).await?;
	rows.sort_by(|a, b| a.path.cmp(&b.path));
	let confirmers: Vec<i32> = rows.iter().filter_map(|row| row.confirmed_by).collect();
	let names = user_names(&state.database, confirmers).await?;
	let articles: Vec<ArticleView> = rows
		.into_iter()
		.map(|article| view(article, fresh_since, kb::articles_base(&settings.support.help_url, &settings.support_kb)))
		.filter(|article| query.fresh.is_none_or(|fresh| article.fresh == fresh))
		.map(|mut article| {
			article.confirmed_by_name =
				article.confirmed_by.and_then(|id| names.get(&id)).cloned();
			article
		})
		.collect();
	Ok(Json(Articles {
		fresh_since,
		total: articles.len(),
		articles
	}))
}

pub(super) fn sync_doc(op: TransformOperation) -> TransformOperation {
	op.id("syncSupportKb")
		.summary("Sync the Knowledgebase now")
		.description(
			"Starts a Knowledgebase sync right away instead of waiting for the next \
			 scheduled one, and answers `202` without waiting for it to finish. The \
			 sync reads the page list from `llms.txt` at `support_kb.site_url` and \
			 fetches each page as markdown; with `site_url` empty it reads the GitHub \
			 repo `support_kb.repo` instead. `409 syncing` while a sync is already \
			 running, `409 kb_off` when both are empty. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn sync(
	State(state): State<ApiState>,
	_staff: ManageGate
) -> SupportResult<StatusCode> {
	kb::sync_now(&state)?;
	Ok(StatusCode::ACCEPTED)
}

pub(super) fn confirm_doc(op: TransformOperation) -> TransformOperation {
	op.id("confirmSupportKbArticle")
		.summary("Re-confirm an article")
		.description(
			"Records you and the time as the article's last re-confirm, which makes it \
			 fresh again. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn confirm(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>
) -> SupportResult<Json<ArticleView>> {
	let settings = state.settings.get();
	let article = SupportKbArticles::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let mut active: support_kb_articles::ActiveModel = article.into();
	active.confirmed_by = Set(Some(staff.user.id));
	active.confirmed_at = Set(Some(Utc::now().fixed_offset()));
	let confirmed = active.update(&state.database).await?;
	let mut article = view(
		confirmed,
		settings.support_kb.fresh_since,
		kb::articles_base(&settings.support.help_url, &settings.support_kb)
	);
	article.confirmed_by_name = Some(contacts::display_name(&staff.user));
	Ok(Json(article))
}

pub(super) fn coverage_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportKbCoverage")
		.summary("Knowledgebase coverage per category")
		.description(
			"For each ticket category, its macros as the common topics, each with the \
			 article its `kb_url` points to and whether that article is fresh. A topic \
			 counts as covered only with a fresh article. Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn coverage(
	State(state): State<ApiState>,
	_staff: LibraryGate
) -> SupportResult<Json<Coverage>> {
	let settings = state.settings.get();
	let fresh_since = settings.support_kb.fresh_since;
	let macros = SupportMacros::find()
		.filter(support_macros::Column::Category.is_not_null())
		.order_by_asc(support_macros::Column::Name)
		.all(&state.database)
		.await?;
	let articles = kb::index(&state.database).await?;
	Ok(Json(Coverage {
		fresh_since,
		categories: kb::coverage(
			&settings.support.categories,
			&macros,
			&articles,
			kb::cutoff(fresh_since)
		)
	}))
}
