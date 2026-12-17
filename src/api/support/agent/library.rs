use std::{cmp::Reverse, collections::HashMap};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportIncidentStatus,
	support_incidents,
	support_kb_articles,
	support_macros,
	support_projects,
	support_release_notes
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	prelude::DateTimeWithTimeZone,
	sea_query::{Expr, NullOrdering, Order}
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	mcp::untrusted::{Source, wrap},
	support::{
		SupportError,
		SupportResult,
		agent::{
			AgentCaller,
			require_on,
			turns::{may_act, not_actionable}
		},
		incidents::rule_of,
		kb::{agent_score, article_url, articles_base, cutoff, is_fresh, words},
		macros::{MacroActions, PLAYER_TAG, Placeholders, STALE_DAYS, render, setup_of},
		rules::RuleMatch,
		staff::views::open_json,
		tickets
	}
};

const SEARCH_LIMIT: usize = 10;
const LIST_LIMIT: usize = 150;
const MAX_QUERY_CHARS: usize = 200;
const NOTES_PER_PROJECT: usize = 3;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IdPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ArticlesQuery {
	q: Option<String>,
	category: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentArticle {
	id: Uuid,
	title: String,
	path: String,
	category: Option<String>,
	url: Option<String>,
	body: String,
	updated_at: Option<DateTimeWithTimeZone>,
	stale: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	score: Option<u32>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentArticles {
	items: Vec<AgentArticle>,
	total: usize
}

fn query_text(raw: Option<String>) -> SupportResult<Option<String>> {
	let text = raw
		.map(|text| text.trim().to_owned())
		.filter(|text| !text.is_empty());
	if text
		.as_ref()
		.is_some_and(|text| text.chars().count() > MAX_QUERY_CHARS)
	{
		return Err(SupportError::invalid("q can be at most 200 characters"));
	}
	Ok(text)
}

fn article_view(
	help_url: &str,
	article: support_kb_articles::Model,
	stale: bool,
	score: Option<u32>
) -> AgentArticle {
	AgentArticle {
		stale,
		score,
		url: article_url(help_url, &article.path),
		updated_at: [article.last_commit_at, article.confirmed_at]
			.into_iter()
			.flatten()
			.max(),
		id: article.id,
		title: article.title,
		path: article.path,
		category: article.category,
		body: article.body
	}
}

pub(super) fn articles_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentArticles")
		.summary("Search the Knowledgebase")
		.description(
			"Knowledgebase articles with their full text. With `q`, the 10 that match \
			 best, with their `score`: title words count most, then keywords, then the \
			 article's text, with simple word endings ignored and `category` as a \
			 tie-breaker, fresh articles first on equal scores. Without it, up to 150 \
			 articles in title order, kept to `category` when given. `stale` marks an \
			 article last edited or confirmed before `support_kb.fresh_since`: it may \
			 be out of date, and players never get it as a card. `total` counts every \
			 match. Articles carry agreed answers and win over macros and older \
			 replies."
		)
		.tag("support-agent")
}

pub(super) async fn articles(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Query(query): Query<ArticlesQuery>
) -> SupportResult<Json<AgentArticles>> {
	let settings = state.settings.get();
	let text = query_text(query.q)?;
	let category = query
		.category
		.map(|category| category.trim().to_owned())
		.filter(|category| !category.is_empty());
	let fresh_after = cutoff(settings.support_kb.fresh_since);
	let all: Vec<support_kb_articles::Model> = SupportKbArticles::find()
		.order_by_asc(support_kb_articles::Column::Title)
		.all(&state.database)
		.await?;
	let help_url = articles_base(&settings.support.help_url, &settings.support_kb);
	let view = |article: support_kb_articles::Model, score: Option<u32>| {
		let stale = !is_fresh(&article, fresh_after);
		article_view(help_url, article, stale, score)
	};
	let (items, total) = match text.as_deref().map(words) {
		Some(wanted) => {
			let mut scored: Vec<(u32, bool, support_kb_articles::Model)> = all
				.into_iter()
				.map(|article| {
					(
						agent_score(&article, &wanted, category.as_deref()),
						is_fresh(&article, fresh_after),
						article
					)
				})
				.filter(|(score, ..)| *score > 0)
				.collect();
			scored.sort_by_key(|(score, fresh, _)| (Reverse(*score), Reverse(*fresh)));
			let total = scored.len();
			(
				scored
					.into_iter()
					.take(SEARCH_LIMIT)
					.map(|(score, _, article)| view(article, Some(score)))
					.collect::<Vec<_>>(),
				total
			)
		}
		None => {
			let kept: Vec<support_kb_articles::Model> = all
				.into_iter()
				.filter(|article| {
					category.as_deref().is_none_or(|wanted| {
						article
							.category
							.as_deref()
							.is_some_and(|own| own.eq_ignore_ascii_case(wanted))
					})
				})
				.collect();
			let total = kept.len();
			(
				kept.into_iter()
					.take(LIST_LIMIT)
					.map(|article| view(article, None))
					.collect(),
				total
			)
		}
	};
	Ok(Json(AgentArticles { items, total }))
}

pub(super) fn article_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAgentArticle")
		.summary("Read one Knowledgebase article")
		.description(
			"The article's full text. `stale` marks an article last edited or confirmed \
			 before `support_kb.fresh_since`."
		)
		.tag("support-agent")
}

pub(super) async fn article(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<IdPath>
) -> SupportResult<Json<AgentArticle>> {
	let settings = state.settings.get();
	let found = SupportKbArticles::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let stale = !is_fresh(&found, cutoff(settings.support_kb.fresh_since));
	Ok(Json(article_view(
		articles_base(&settings.support.help_url, &settings.support_kb),
		found,
		stale,
		None
	)))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MacrosQuery {
	q: Option<String>,
	category: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MacroQuery {
	ticket_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentMacro {
	id: Uuid,
	name: String,
	body: String,
	category: Option<String>,
	actions: MacroActions,
	kb_url: Option<String>,
	stale: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	rendered: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentMacros {
	items: Vec<AgentMacro>,
	total: usize
}

fn macro_view(found: support_macros::Model, rendered: Option<String>) -> AgentMacro {
	let stale_before = Utc::now() - TimeDelta::days(STALE_DAYS);
	AgentMacro {
		stale: found
			.reviewed_at
			.is_none_or(|reviewed| reviewed.with_timezone(&Utc) < stale_before),
		actions: MacroActions::read(&found.actions),
		id: found.id,
		name: found.name,
		body: found.body,
		category: found.category,
		kb_url: found.kb_url,
		rendered
	}
}

pub(super) fn macros_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentMacros")
		.summary("Search macros")
		.description(
			"Macros with their template text and actions. `q` matches the name or the \
			 text (any case); `category` keeps that category and macros with no \
			 category. `body` still holds its `{{player}}`, `{{ticket}}` and `{{os}}` \
			 blocks: read one macro with `ticket_id` to get it filled in for that \
			 ticket. Reply with the macro's `id` as `macro_id` so a resolution it sets \
			 is allowed. `stale` marks macros nobody reviewed in 90 days."
		)
		.tag("support-agent")
}

pub(super) async fn macros(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Query(query): Query<MacrosQuery>
) -> SupportResult<Json<AgentMacros>> {
	let text = query_text(query.q)?;
	let mut select = SupportMacros::find().order_by_asc(support_macros::Column::Name);
	if let Some(text) = text {
		let pattern = format!("%{}%", text.to_lowercase().replace(['%', '_', '\\'], ""));
		select = select.filter(Expr::cust_with_values(
			"(lower(support_macros.name) LIKE $1 OR lower(support_macros.body) LIKE $1)",
			[pattern]
		));
	}
	if let Some(category) = query
		.category
		.map(|category| category.trim().to_owned())
		.filter(|category| !category.is_empty())
	{
		select = select.filter(
			support_macros::Column::Category
				.eq(category)
				.or(support_macros::Column::Category.is_null())
		);
	}
	let rows = select.all(&state.database).await?;
	let total = rows.len();
	Ok(Json(AgentMacros {
		items: rows
			.into_iter()
			.take(LIST_LIMIT)
			.map(|found| macro_view(found, None))
			.collect(),
		total
	}))
}

pub(super) fn macro_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAgentMacro")
		.summary("Read one macro")
		.description(
			"With `ticket_id`, `rendered` is the macro filled in for that ticket: the \
			 ticket number and the `{{os}}` variant for the player's setup. \
			 `{{player}}` stays as it is, and the reply route puts the player's name \
			 in its place. `409 not_agent_owned` when the agent can't act on that \
			 ticket."
		)
		.tag("support-agent")
}

pub(super) async fn macro_one(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<IdPath>,
	Query(query): Query<MacroQuery>
) -> SupportResult<Json<AgentMacro>> {
	let db = &state.database;
	let found = SupportMacros::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let rendered = match query.ticket_id {
		Some(ticket_id) => {
			let cipher = state.support_runtime.cipher()?;
			let settings = state.settings.get();
			let ticket = tickets::by_id(db, ticket_id)
				.await?
				.ok_or(SupportError::NotFound)?;
			require_on(&settings, &ticket)?;
			let now = Utc::now().fixed_offset();
			if !may_act(&ticket, now) {
				return Err(not_actionable(&ticket, now));
			}
			let summary = open_json(cipher, ticket.log_summary.clone())?;
			let info = open_json(cipher, ticket.client_info.clone())?;
			Some(render(&found.body, &Placeholders {
				player: PLAYER_TAG,
				ticket: Some(ticket.number),
				setup: setup_of(
					ticket.source,
					info.as_ref(),
					summary.as_ref()
				)
			}))
		}
		None => None
	};
	Ok(Json(macro_view(found, rendered)))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IncidentsQuery {
	status: Option<SupportIncidentStatus>,
	project_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentIncidentView {
	id: Uuid,
	title: String,
	project_id: Option<Uuid>,
	status: SupportIncidentStatus,
	outage: bool,
	public_message: String,
	fix_message: Option<String>,
	fixed_in_version: Option<String>,
	fixed_mod_id: Option<String>,
	matches: Option<RuleMatch>,
	created_at: DateTimeWithTimeZone,
	fixed_at: Option<DateTimeWithTimeZone>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentIncidents {
	items: Vec<AgentIncidentView>
}

pub(super) fn incidents_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentIncidents")
		.summary("Known incidents")
		.description(
			"Incidents in `status` (default `active`), newest first, optionally for one \
			 project. `matches` is the incident's ticket matcher (categories, keywords, \
			 log signatures, mods) when it has one. Join an active incident with the \
			 incident route when a ticket is that known problem."
		)
		.tag("support-agent")
}

pub(super) async fn incidents(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Query(query): Query<IncidentsQuery>
) -> SupportResult<Json<AgentIncidents>> {
	let mut select = SupportIncidents::find()
		.filter(
			support_incidents::Column::Status
				.eq(query.status.unwrap_or(SupportIncidentStatus::Active))
		)
		.order_by_desc(support_incidents::Column::CreatedAt);
	if let Some(project_id) = query.project_id {
		select = select.filter(support_incidents::Column::ProjectId.eq(project_id));
	}
	let rows = select.all(&state.database).await?;
	Ok(Json(AgentIncidents {
		items: rows
			.into_iter()
			.take(LIST_LIMIT)
			.map(|incident| AgentIncidentView {
				matches: rule_of(&incident),
				id: incident.id,
				title: incident.title,
				project_id: incident.project_id,
				status: incident.status,
				outage: incident.outage,
				public_message: incident.public_message,
				fix_message: incident.fix_message,
				fixed_in_version: incident.fixed_in_version,
				fixed_mod_id: incident.fixed_mod_id,
				created_at: incident.created_at,
				fixed_at: incident.fixed_at
			})
			.collect()
	}))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct NotesQuery {
	project: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentReleaseNote {
	project_id: Uuid,
	project_slug: String,
	project_name: String,
	version: String,
	released_at: Option<DateTimeWithTimeZone>,
	body: Option<String>,
	source_url: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentReleaseNotes {
	items: Vec<AgentReleaseNote>
}

pub(super) fn notes_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentReleaseNotes")
		.summary("Recent release notes")
		.description(
			"The last 3 releases per project, newest first, from each project's \
			 changelog. `project` takes a project ID, a project slug or a mod ID and \
			 keeps the projects it names; without it, every active project. `body` is \
			 escaped and wrapped as `<untrusted source=\"github\">`, and null when the \
			 version has no changelog section: don't guess what changed."
		)
		.tag("support-agent")
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentProject {
	id: Uuid,
	slug: String,
	name: String,
	github_repo: Option<String>,
	in_oneclient_bundles: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentProjects {
	projects: Vec<AgentProject>,
	repos: Vec<String>
}

pub(super) fn projects_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentProjects")
		.summary("Projects and GitHub repos")
		.description(
			"The support projects that aren't archived, by name, and `repos`: every \
			 GitHub repo the agent may search issues in and file to. That's \
			 `support.github_repos` plus each project's `github_repo`, the same rule \
			 the issue routes check."
		)
		.tag("support-agent")
}

pub(super) async fn projects(
	State(state): State<ApiState>,
	_caller: AgentCaller
) -> SupportResult<Json<AgentProjects>> {
	let settings = state.settings.get();
	let rows = SupportProjects::find()
		.order_by_asc(support_projects::Column::Name)
		.all(&state.database)
		.await?;
	let mut repos: Vec<String> = Vec::new();
	for repo in settings
		.support
		.github_repos
		.iter()
		.chain(rows.iter().filter_map(|row| row.github_repo.as_ref()))
	{
		let repo = repo.trim();
		if !repo.is_empty() && !repos.iter().any(|seen| seen.eq_ignore_ascii_case(repo)) {
			repos.push(repo.to_owned());
		}
	}
	repos.sort_by_key(|repo| repo.to_ascii_lowercase());
	let projects = rows
		.into_iter()
		.filter(|row| !row.archived)
		.map(|row| AgentProject {
			id: row.id,
			slug: row.slug,
			name: row.name,
			github_repo: row.github_repo,
			in_oneclient_bundles: row.in_oneclient_bundles
		})
		.collect();
	Ok(Json(AgentProjects { projects, repos }))
}

fn names(project: &support_projects::Model, wanted: &str) -> bool {
	project.id.to_string() == wanted
		|| project.slug.eq_ignore_ascii_case(wanted)
		|| project
			.mod_ids
			.iter()
			.any(|id| id.eq_ignore_ascii_case(wanted))
}

pub(super) async fn notes(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Query(query): Query<NotesQuery>
) -> SupportResult<Json<AgentReleaseNotes>> {
	let db = &state.database;
	let wanted = query
		.project
		.map(|project| project.trim().to_owned())
		.filter(|project| !project.is_empty());
	let projects: HashMap<Uuid, support_projects::Model> = SupportProjects::find()
		.filter(support_projects::Column::Archived.eq(false))
		.all(db)
		.await?
		.into_iter()
		.filter(|project| {
			wanted
				.as_deref()
				.is_none_or(|wanted| names(project, wanted))
		})
		.map(|project| (project.id, project))
		.collect();
	if projects.is_empty() {
		return if wanted.is_some() {
			Err(SupportError::NotFound)
		} else {
			Ok(Json(AgentReleaseNotes { items: Vec::new() }))
		};
	}
	let rows = SupportReleaseNotes::find()
		.filter(support_release_notes::Column::ProjectId.is_in(projects.keys().copied()))
		.order_by_with_nulls(
			support_release_notes::Column::ReleasedAt,
			Order::Desc,
			NullOrdering::Last
		)
		.order_by_desc(support_release_notes::Column::FetchedAt)
		.all(db)
		.await?;
	let mut seen: HashMap<Uuid, usize> = HashMap::new();
	let mut items = Vec::new();
	for note in rows {
		let count = seen.entry(note.project_id).or_default();
		if *count >= NOTES_PER_PROJECT {
			continue;
		}
		*count += 1;
		let Some(project) = projects.get(&note.project_id) else {
			continue;
		};
		items.push(AgentReleaseNote {
			project_id: project.id,
			project_slug: project.slug.clone(),
			project_name: project.name.clone(),
			version: note.version,
			released_at: note.released_at,
			body: note.body.map(|body| wrap(Source::Github, &body)),
			source_url: note.source_url
		});
	}
	Ok(Json(AgentReleaseNotes { items }))
}
