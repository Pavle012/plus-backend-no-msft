use std::collections::HashMap;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	support_incidents,
	support_issues,
	support_projects,
	support_release_watches,
	support_staff_status,
	support_test_builds,
	support_tickets,
	user,
	user_role
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Select,
	Set,
	Statement,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::{flags, perm},
	support::{
		SupportError,
		SupportResult,
		github::GitHubStatus,
		releases::{CheckStatus, check_statuses},
		settings::{SupportSettings, valid_repo},
		staff::{access::StaffGate, macros::IdPath, views::user_names}
	}
};

pub(super) type ProjectReadGate = StaffGate<
	{
		perm::VIEW_SUPPORT
			| perm::MANAGE_SUPPORT
			| perm::SUPPORT_DEV
			| perm::MANAGE_SUPPORT_RULES
	}
>;
type ProjectListGate = StaffGate<
	{
		perm::VIEW_SUPPORT
			| perm::MANAGE_SUPPORT
			| perm::SUPPORT_DEV
			| perm::MANAGE_SUPPORT_RULES
			| perm::MANAGE_ISSUES
	}
>;
pub(super) type ProjectWriteGate = StaffGate<{ perm::MANAGE_SUPPORT_RULES }>;

const MAX_SLUG: usize = 64;
const MAX_NAME: usize = 100;
const MAX_REF: usize = 100;
const MAX_ENTRY: usize = 64;
pub(in crate::api::support) const MAX_MOD_IDS: usize = 500;
const MAX_KEYWORDS: usize = 50;
const MAX_MAINTAINERS: usize = 20;
const STAFF_BITS: u64 = perm::ADMINISTRATOR
	| perm::VIEW_SUPPORT
	| perm::MANAGE_SUPPORT
	| perm::MANAGE_SUPPORT_RULES
	| perm::ASSIGN_SUPPORT;
const OPEN_ISSUES_SQL: &str = "SELECT project_id AS key, count(*) AS n FROM \
                               support_issues WHERE project_id = ANY($1) AND state = \
                               'open' AND gone_at IS NULL GROUP BY project_id";
const FILED_TODAY_SQL: &str =
	"SELECT lower(repo) AS key, count(*) AS n FROM support_issues WHERE agent_run_id IS \
	 NOT NULL AND created_by IS NULL AND filed_at >= date_trunc('day', now() AT TIME \
	 ZONE 'UTC') AT TIME ZONE 'UTC' GROUP BY lower(repo)";

const RECENT_TICKETS_SQL: &str = "SELECT project AS key, count(*) AS n FROM \
                                  support_tickets, unnest(project_ids) AS project WHERE \
                                  project = ANY($1) AND created_at >= now() - interval \
                                  '30 days' GROUP BY project";

#[derive(Debug, FromQueryResult)]
struct ProjectCount {
	key: Uuid,
	n: i64
}

#[derive(Debug, FromQueryResult)]
struct RepoCount {
	key: String,
	n: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Maintainer {
	id: i32,
	name: Option<String>,
	outside: bool,
	away_until: Option<DateTime<FixedOffset>>
}

#[derive(
	Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum ReleaseSource {
	Modrinth,
	GithubReleases,
	#[serde(rename = "self")]
	SelfHosted,
	#[default]
	None,
	OneclientBundles
}

impl ReleaseSource {
	pub(in crate::api) fn as_str(self) -> &'static str {
		match self {
			Self::Modrinth => "modrinth",
			Self::GithubReleases => "github_releases",
			Self::SelfHosted => "self",
			Self::None => "none",
			Self::OneclientBundles => "oneclient_bundles"
		}
	}

	pub(in crate::api) fn parse(value: &str) -> Self {
		match value {
			"modrinth" => Self::Modrinth,
			"github_releases" => Self::GithubReleases,
			"self" => Self::SelfHosted,
			"oneclient_bundles" => Self::OneclientBundles,
			_ => Self::None
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ProjectPage {
	items: Vec<ProjectView>,
	github: GitHubStatus
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ProjectView {
	id: Uuid,
	slug: String,
	name: String,
	github_repo: Option<String>,
	release_source: ReleaseSource,
	release_ref: Option<String>,
	in_oneclient_bundles: bool,
	mod_ids: Vec<String>,
	keywords: Vec<String>,
	maintainer_ids: Vec<i32>,
	maintainer_names: Vec<Option<String>>,
	maintainers: Vec<Maintainer>,
	archived: bool,
	open_issues: i64,
	filed_today: i64,
	daily_cap: u32,
	ticket_count_30d: i64,
	release_checks: Vec<CheckStatus>,
	release_check_failures: u32,
	last_release: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ProjectInput {
	slug: String,
	name: String,
	github_repo: Option<String>,
	#[serde(default)]
	release_source: ReleaseSource,
	release_ref: Option<String>,
	#[serde(default)]
	in_oneclient_bundles: bool,
	#[serde(default)]
	mod_ids: Vec<String>,
	#[serde(default)]
	keywords: Vec<String>,
	#[serde(default)]
	maintainer_ids: Vec<i32>,
	#[serde(default)]
	archived: bool
}

struct Clean {
	slug: String,
	name: String,
	github_repo: Option<String>,
	release_source: ReleaseSource,
	release_ref: Option<String>,
	in_oneclient_bundles: bool,
	mod_ids: Vec<String>,
	keywords: Vec<String>,
	maintainer_ids: Vec<i32>,
	archived: bool
}

fn valid_slug(slug: &str) -> bool {
	!slug.is_empty()
		&& slug.len() <= MAX_SLUG
		&& !slug.starts_with('-')
		&& !slug.ends_with('-')
		&& !slug.contains("--")
		&& slug.bytes().all(|byte| {
			byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
		})
}

pub(in crate::api::support) fn valid_mod_id(id: &str) -> bool {
	!id.is_empty()
		&& id.len() <= MAX_ENTRY
		&& id.bytes().all(|byte| {
			byte.is_ascii_lowercase()
				|| byte.is_ascii_digit()
				|| matches!(byte, b'_' | b'-' | b'.')
		})
}

fn valid_modrinth_ref(value: &str) -> bool {
	!value.is_empty()
		&& value.len() <= MAX_REF
		&& value
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn unique<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
	let mut kept = Vec::new();
	for item in items {
		if !kept.contains(&item) {
			kept.push(item);
		}
	}
	kept
}

fn trimmed(value: Option<String>) -> Option<String> {
	value
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty())
}

fn allowed_repo(
	settings: &SupportSettings,
	repo: &str,
	current: Option<&str>
) -> SupportResult<String> {
	if let Some(current) = current.filter(|current| current.eq_ignore_ascii_case(repo)) {
		return Ok(current.to_owned());
	}
	if !valid_repo(repo) {
		return Err(SupportError::invalid(
			"github_repo must look like owner/repo"
		));
	}
	settings
		.github_repos
		.iter()
		.find(|allowed| allowed.eq_ignore_ascii_case(repo))
		.cloned()
		.ok_or_else(|| {
			SupportError::unprocessable(
				"repo_not_allowed",
				"That repo isn't on the support allowlist. Add it in Support settings first."
			)
		})
}

fn clean(
	input: ProjectInput,
	settings: &SupportSettings,
	current_repo: Option<&str>
) -> SupportResult<Clean> {
	let slug = input.slug.trim().to_owned();
	if !valid_slug(&slug) {
		return Err(SupportError::invalid(
			"slug must be lowercase letters, digits and single hyphens, up to 64 \
			 characters"
		));
	}
	let name = input.name.trim().to_owned();
	if name.is_empty() || name.chars().count() > MAX_NAME {
		return Err(SupportError::invalid("name must be 1 to 100 characters"));
	}
	let github_repo = match trimmed(input.github_repo) {
		Some(repo) => Some(allowed_repo(settings, &repo, current_repo)?),
		None => None
	};
	let release_ref = trimmed(input.release_ref);
	let release_ref = match input.release_source {
		ReleaseSource::Modrinth => match release_ref {
			Some(value) if valid_modrinth_ref(&value) => Some(value),
			_ => {
				return Err(SupportError::invalid(
					"A Modrinth project needs its project ID in release_ref"
				));
			}
		},
		ReleaseSource::GithubReleases => match release_ref {
			Some(value) if valid_repo(&value) => Some(value),
			_ => {
				return Err(SupportError::invalid(
					"GitHub releases need owner/repo in release_ref"
				));
			}
		},
		_ => None
	};
	let mod_ids: Vec<String> =
		unique(input.mod_ids.iter().map(|id| id.trim().to_lowercase()));
	if mod_ids.len() > MAX_MOD_IDS || !mod_ids.iter().all(|id| valid_mod_id(id)) {
		return Err(SupportError::invalid(
			"mod_ids must be up to 500 mod IDs of lowercase letters, digits, _, - and ."
		));
	}
	let keywords: Vec<String> = unique(
		input
			.keywords
			.iter()
			.map(|word| word.trim().to_lowercase())
			.filter(|word| !word.is_empty())
	);
	if keywords.len() > MAX_KEYWORDS
		|| keywords.iter().any(|word| word.chars().count() > MAX_ENTRY)
	{
		return Err(SupportError::invalid(
			"keywords must be up to 50 entries of at most 64 characters"
		));
	}
	let maintainer_ids = unique(input.maintainer_ids);
	if maintainer_ids.len() > MAX_MAINTAINERS {
		return Err(SupportError::invalid(
			"A project can list at most 20 maintainers"
		));
	}
	Ok(Clean {
		slug,
		name,
		github_repo,
		in_oneclient_bundles: input.in_oneclient_bundles
			&& input.release_source != ReleaseSource::OneclientBundles,
		release_source: input.release_source,
		release_ref,
		mod_ids,
		keywords,
		maintainer_ids,
		archived: input.archived
	})
}

async fn check_clashes(
	db: &impl ConnectionTrait,
	clean: &Clean,
	own_id: Option<Uuid>
) -> SupportResult<()> {
	let others = |select: Select<SupportProjects>| match own_id {
		Some(id) => select.filter(support_projects::Column::Id.ne(id)),
		None => select
	};
	let slug_taken = others(
		SupportProjects::find().filter(support_projects::Column::Slug.eq(&clean.slug))
	)
	.count(db)
	.await? > 0;
	if slug_taken {
		return Err(SupportError::conflict(
			"slug_taken",
			"Another project already uses that slug"
		));
	}
	if !clean.mod_ids.is_empty() {
		let clash = others(
			SupportProjects::find()
				.filter(
					support_projects::Column::ReleaseSource
						.ne(ReleaseSource::OneclientBundles.as_str())
				)
				.filter(Expr::cust_with_values(
					"support_projects.mod_ids && $1::text[]",
					[clean.mod_ids.clone()]
				))
		)
		.one(db)
		.await?;
		if let Some(clash) = clash {
			return Err(SupportError::conflict(
				"mod_id_taken",
				format!("{} already lists one of those mod IDs", clash.name)
			));
		}
	}
	if !clean.maintainer_ids.is_empty() {
		let found = User::find()
			.select_only()
			.column(user::Column::Id)
			.filter(user::Column::Id.is_in(clean.maintainer_ids.clone()))
			.count(db)
			.await?;
		if found != clean.maintainer_ids.len() as u64 {
			return Err(SupportError::invalid(
				"maintainer_ids lists an unknown user"
			));
		}
	}
	Ok(())
}

async fn release_bundled(
	db: &impl ConnectionTrait,
	project: &support_projects::Model
) -> SupportResult<()> {
	if project.mod_ids.is_empty()
		|| project.release_source == ReleaseSource::OneclientBundles.as_str()
	{
		return Ok(());
	}
	let bundles = SupportProjects::find()
		.filter(
			support_projects::Column::ReleaseSource
				.eq(ReleaseSource::OneclientBundles.as_str())
		)
		.filter(support_projects::Column::Id.ne(project.id))
		.all(db)
		.await?;
	for bundle in bundles {
		let kept: Vec<String> = bundle
			.mod_ids
			.iter()
			.filter(|id| !project.mod_ids.contains(id))
			.cloned()
			.collect();
		if kept.len() == bundle.mod_ids.len() {
			continue;
		}
		let mut active: support_projects::ActiveModel = bundle.into();
		active.mod_ids = Set(kept);
		active.update(db).await?;
	}
	Ok(())
}

async fn staff_bits(
	db: &impl ConnectionTrait,
	users: &[i32]
) -> SupportResult<HashMap<i32, u64>> {
	let mut bits: HashMap<i32, u64> = HashMap::new();
	if users.is_empty() {
		return Ok(bits);
	}
	let roles: HashMap<i32, u64> = Role::find()
		.all(db)
		.await?
		.iter()
		.map(|role| (role.id, flags(role)))
		.collect();
	for member in UserRole::find()
		.filter(user_role::Column::UserId.is_in(users.iter().copied()))
		.all(db)
		.await?
	{
		*bits.entry(member.user_id).or_default() |=
			roles.get(&member.role_id).copied().unwrap_or(0);
	}
	Ok(bits)
}

async fn views(
	db: &impl ConnectionTrait,
	daily_cap: u32,
	projects: Vec<support_projects::Model>
) -> SupportResult<Vec<ProjectView>> {
	let maintainer_ids: Vec<i32> = projects
		.iter()
		.flat_map(|project| project.maintainer_ids.iter().copied())
		.collect();
	let names = user_names(db, maintainer_ids.iter().copied()).await?;
	let bits = staff_bits(db, &maintainer_ids).await?;
	let away: HashMap<i32, DateTime<FixedOffset>> = SupportStaffStatus::find()
		.filter(support_staff_status::Column::UserId.is_in(maintainer_ids.clone()))
		.filter(support_staff_status::Column::AwayUntil.gt(Utc::now().fixed_offset()))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|status| Some((status.user_id, status.away_until?)))
		.collect();
	let project_ids: Vec<Uuid> = projects.iter().map(|project| project.id).collect();
	let recent: HashMap<Uuid, i64> = ProjectCount::find_by_statement(
		Statement::from_sql_and_values(DbBackend::Postgres, RECENT_TICKETS_SQL, [
			project_ids.clone().into()
		])
	)
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.key, row.n))
	.collect();
	let open: HashMap<Uuid, i64> = ProjectCount::find_by_statement(
		Statement::from_sql_and_values(DbBackend::Postgres, OPEN_ISSUES_SQL, [
			project_ids.into()
		])
	)
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.key, row.n))
	.collect();
	let filed: HashMap<String, i64> = RepoCount::find_by_statement(
		Statement::from_string(DbBackend::Postgres, FILED_TODAY_SQL)
	)
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.key, row.n))
	.collect();
	let checks: HashMap<Uuid, CheckStatus> =
		check_statuses(db, projects.iter().map(|project| project.id).collect()).await?;
	Ok(projects
		.into_iter()
		.map(|project| ProjectView {
			ticket_count_30d: recent.get(&project.id).copied().unwrap_or(0),
			release_check_failures: checks
				.get(&project.id)
				.map_or(0, |check| check.failures),
			last_release: checks
				.get(&project.id)
				.and_then(|check| check.latest.clone()),
			release_checks: checks.get(&project.id).cloned().into_iter().collect(),
			maintainer_names: project
				.maintainer_ids
				.iter()
				.map(|id| names.get(id).cloned())
				.collect(),
			maintainers: project
				.maintainer_ids
				.iter()
				.map(|&id| Maintainer {
					id,
					name: names.get(&id).cloned(),
					outside: bits.get(&id).copied().unwrap_or(0) & STAFF_BITS == 0,
					away_until: away.get(&id).copied()
				})
				.collect(),
			open_issues: open.get(&project.id).copied().unwrap_or(0),
			filed_today: project
				.github_repo
				.as_ref()
				.and_then(|repo| filed.get(&repo.to_lowercase()))
				.copied()
				.unwrap_or(0),
			daily_cap,
			release_source: ReleaseSource::parse(&project.release_source),
			id: project.id,
			slug: project.slug,
			name: project.name,
			github_repo: project.github_repo,
			release_ref: project.release_ref,
			in_oneclient_bundles: project.in_oneclient_bundles,
			mod_ids: project.mod_ids,
			keywords: project.keywords,
			maintainer_ids: project.maintainer_ids,
			archived: project.archived
		})
		.collect())
}

async fn one_view(
	db: &impl ConnectionTrait,
	daily_cap: u32,
	project: support_projects::Model
) -> SupportResult<ProjectView> {
	views(db, daily_cap, vec![project])
		.await?
		.pop()
		.ok_or_else(|| SupportError::internal("project view missing"))
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportProjects")
		.summary("Projects tickets are routed to")
		.description(
			"Every project, archived ones included, by name. `maintainer_names` lines \
			 up with `maintainer_ids` (null for an unknown user). `maintainers` has the \
			 same people with `outside` set for anyone whose roles hold no support bit \
			 other than `SUPPORT_DEV`, and `away_until` while they're away. \
			 `open_issues` counts the project's open issues that still exist on GitHub. \
			 `filed_today` counts issues the agent filed in the project's repo since \
			 00:00 UTC, against `daily_cap` (setting `support.issues.daily_cap`). \
			 `github` says whether GitHub works: `ok` is false while the app isn't \
			 configured or calls have failed for 10 minutes, and `last_success_at` is \
			 the last call that worked. Requires `VIEW_SUPPORT`, `MANAGE_SUPPORT`, \
			 `SUPPORT_DEV`, `MANAGE_SUPPORT_RULES` or `MANAGE_ISSUES`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	_staff: ProjectListGate
) -> SupportResult<Json<ProjectPage>> {
	let projects = SupportProjects::find()
		.order_by_asc(support_projects::Column::Name)
		.all(&state.database)
		.await?;
	let daily_cap = state.settings.get().support.issues.daily_cap;
	Ok(Json(ProjectPage {
		items: views(&state.database, daily_cap, projects).await?,
		github: state.support_runtime.github().status()
	}))
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportProject")
		.summary("One project")
		.description(
			"Requires `VIEW_SUPPORT`, `MANAGE_SUPPORT`, `SUPPORT_DEV` or \
			 `MANAGE_SUPPORT_RULES`."
		)
		.tag("support")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	_staff: ProjectReadGate,
	Path(path): Path<IdPath>
) -> SupportResult<Json<ProjectView>> {
	let project = SupportProjects::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let daily_cap = state.settings.get().support.issues.daily_cap;
	Ok(Json(one_view(&state.database, daily_cap, project).await?))
}

pub(super) fn post_doc(op: TransformOperation) -> TransformOperation {
	op.id("createSupportProject")
		.summary("Add a project")
		.description(
			"`release_ref` is the Modrinth project ID for `modrinth` and `owner/repo` \
			 for `github_releases`, and is dropped for other sources. `github_repo` \
			 must be on the GitHub allowlist (`422 repo_not_allowed`). A mod ID can \
			 point at one project only (`409 mod_id_taken`), except that a mod ID the \
			 OneClient bundles project lists moves to the new project. `409 slug_taken` \
			 when the slug is in use. `maintainer_ids` are in notification order. \
			 Requires `MANAGE_SUPPORT_RULES`."
		)
		.tag("support")
}

pub(super) async fn post(
	State(state): State<ApiState>,
	_staff: ProjectWriteGate,
	Json(body): Json<ProjectInput>
) -> SupportResult<(StatusCode, Json<ProjectView>)> {
	let settings = state.settings.get();
	let clean = clean(body, &settings.support, None)?;
	let db = &state.database;
	check_clashes(db, &clean, None).await?;
	let created = support_projects::ActiveModel {
		id: Set(Uuid::now_v7()),
		slug: Set(clean.slug),
		name: Set(clean.name),
		github_repo: Set(clean.github_repo),
		release_source: Set(clean.release_source.as_str().to_owned()),
		release_ref: Set(clean.release_ref),
		in_oneclient_bundles: Set(clean.in_oneclient_bundles),
		mod_ids: Set(clean.mod_ids),
		keywords: Set(clean.keywords),
		maintainer_ids: Set(clean.maintainer_ids),
		archived: Set(clean.archived)
	}
	.insert(db)
	.await?;
	release_bundled(db, &created).await?;
	Ok((
		StatusCode::CREATED,
		Json(one_view(db, settings.support.issues.daily_cap, created).await?)
	))
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportProject")
		.summary("Change a project")
		.description(
			"Replaces the whole project, with the same checks as creating one. Set \
			 `archived` to hide it from the player's project picker and from routing. \
			 The OneClient bundles project keeps its `mod_ids`, which come from the \
			 bundled mod list, and ignores the ones sent. Requires \
			 `MANAGE_SUPPORT_RULES`."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	_staff: ProjectWriteGate,
	Path(path): Path<IdPath>,
	Json(body): Json<ProjectInput>
) -> SupportResult<Json<ProjectView>> {
	let settings = state.settings.get();
	let db = &state.database;
	let found = SupportProjects::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let mut clean = clean(body, &settings.support, found.github_repo.as_deref())?;
	let synced = found.release_source == ReleaseSource::OneclientBundles.as_str()
		&& clean.release_source == ReleaseSource::OneclientBundles;
	if synced {
		clean.mod_ids.clear();
	}
	check_clashes(db, &clean, Some(found.id)).await?;
	let mut active: support_projects::ActiveModel = found.into();
	active.slug = Set(clean.slug);
	active.name = Set(clean.name);
	active.github_repo = Set(clean.github_repo);
	active.release_source = Set(clean.release_source.as_str().to_owned());
	active.release_ref = Set(clean.release_ref);
	active.in_oneclient_bundles = Set(clean.in_oneclient_bundles);
	if !synced {
		active.mod_ids = Set(clean.mod_ids);
	}
	active.keywords = Set(clean.keywords);
	active.maintainer_ids = Set(clean.maintainer_ids);
	active.archived = Set(clean.archived);
	let updated = active.update(db).await?;
	release_bundled(db, &updated).await?;
	Ok(Json(
		one_view(db, settings.support.issues.daily_cap, updated).await?
	))
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportProject")
		.summary("Delete an unused project")
		.description(
			"Only a project nothing points at can be deleted: no tickets, rules, \
			 incidents, issues, test builds or release watches. Otherwise `409 in_use`; \
			 archive it instead. Requires `MANAGE_SUPPORT_RULES`."
		)
		.tag("support")
}

async fn in_use(db: &impl ConnectionTrait, id: Uuid) -> SupportResult<bool> {
	let tickets = SupportTickets::find()
		.filter(Expr::cust_with_values(
			"$1 = ANY(support_tickets.project_ids)",
			[id]
		))
		.select_only()
		.column(support_tickets::Column::Id)
		.count(db)
		.await?;
	let rules = SupportRules::find()
		.filter(Expr::cust_with_values(
			"jsonb_exists(COALESCE(support_rules.set -> 'project_ids', '[]'::jsonb), $1)",
			[id.to_string()]
		))
		.count(db)
		.await?;
	let incidents = SupportIncidents::find()
		.filter(support_incidents::Column::ProjectId.eq(id))
		.count(db)
		.await?;
	let issues = SupportIssues::find()
		.filter(support_issues::Column::ProjectId.eq(id))
		.count(db)
		.await?;
	let builds = SupportTestBuilds::find()
		.filter(support_test_builds::Column::ProjectId.eq(id))
		.count(db)
		.await?;
	let watches = SupportReleaseWatches::find()
		.filter(support_release_watches::Column::ProjectId.eq(id))
		.count(db)
		.await?;
	Ok(tickets + rules + incidents + issues + builds + watches > 0)
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	_staff: ProjectWriteGate,
	Path(path): Path<IdPath>
) -> SupportResult<StatusCode> {
	let db = &state.database;
	SupportProjects::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if in_use(db, path.id).await? {
		return Err(SupportError::conflict(
			"in_use",
			"Tickets or other records use this project. Archive it instead."
		));
	}
	SupportProjects::delete_by_id(path.id).exec(db).await?;
	Ok(StatusCode::NO_CONTENT)
}
