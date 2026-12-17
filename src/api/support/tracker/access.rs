use chrono::{TimeDelta, Utc};
use entities::{github_repos, prelude::*, staff_github_links};
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	QueryFilter,
	Statement,
	TransactionTrait,
	Value as SqlValue
};
use serde_json::Value;
use uuid::Uuid;

use super::github::{ReadError, ReadResult};
use crate::api::{
	ApiState,
	permissions::{has, perm},
	support::staff::access::{SupportStaff, maintained_projects}
};

const PAGE: usize = 100;
const MAX_PAGES: usize = 50;
const RESYNC_AFTER: TimeDelta = TimeDelta::hours(24);

pub(super) const READ_ANY: u64 =
	perm::VIEW_ISSUES | perm::SUPPORT_DEV | perm::VIEW_SUPPORT;
pub(super) const WRITE_ANY: u64 = perm::MANAGE_ISSUES | perm::SUPPORT_DEV;
pub(super) const SAVE_ANY: u64 = perm::VIEW_ISSUES | perm::SUPPORT_DEV;

#[derive(Debug, Clone)]
pub(super) struct Viewer {
	pub(super) user_id: i32,
	pub(super) bits: u64,
	pub(super) view_all: bool,
	pub(super) manage_all: bool,
	pub(super) maintained: Vec<Uuid>,
	pub(super) own_projects: Vec<Uuid>,
	pub(super) github_user_id: Option<i64>,
	pub(super) github_login: Option<String>
}

impl Viewer {
	pub(super) async fn of(
		db: &impl ConnectionTrait,
		staff: &SupportStaff
	) -> Result<Self, DbErr> {
		let bits = staff.bits;
		let projects = maintained_projects(db, staff.user.id).await?;
		let link = StaffGithubLinks::find_by_id(staff.user.id).one(db).await?;
		Ok(Self::new(
			staff.user.id,
			bits,
			projects,
			link.map(|link| (link.github_user_id, link.github_login))
		))
	}

	pub(super) fn new(
		user_id: i32,
		bits: u64,
		projects: Vec<Uuid>,
		link: Option<(i64, String)>
	) -> Self {
		let view_all = has(bits, perm::VIEW_ISSUES) || has(bits, perm::VIEW_SUPPORT);
		let (github_user_id, github_login) = link.unzip();
		let maintained = if has(bits, perm::SUPPORT_DEV) {
			projects.clone()
		} else {
			Vec::new()
		};
		Self {
			user_id,
			bits,
			view_all,
			manage_all: has(bits, perm::MANAGE_ISSUES) && has(bits, perm::VIEW_ISSUES),
			maintained,
			own_projects: projects,
			github_user_id,
			github_login
		}
	}

	pub(super) fn can_manage(&self, project_id: Option<Uuid>) -> bool {
		self.manage_all
			|| project_id.is_some_and(|project| self.maintained.contains(&project))
	}

	pub(super) fn can_save_views(&self) -> bool {
		self.bits & SAVE_ANY != 0 || self.is_admin()
	}

	pub(super) fn is_admin(&self) -> bool { has(self.bits, perm::ADMINISTRATOR) }

	pub(super) fn manages_settings(&self) -> bool { has(self.bits, perm::MANAGE_ISSUES) }

	pub(super) fn visible_sql(&self, first: usize) -> (String, Vec<SqlValue>) {
		let all = first;
		let mine = first + 1;
		let login = first + 2;
		(
			format!(
				"(r.removed_at IS NULL AND NOT r.archived AND r.has_issues AND \
				 g.gone_at IS NULL AND (${all} OR g.project_id = ANY(${mine})) AND (NOT \
				 r.private OR g.project_id = ANY(${mine}) OR EXISTS (SELECT 1 FROM \
				 github_repo_access ra WHERE ra.repo_id = r.id AND ra.github_user_id = \
				 ${login})))"
			),
			vec![
				self.view_all.into(),
				self.maintained.clone().into(),
				self.github_user_id.into(),
			]
		)
	}

	pub(super) fn repo_visible_sql(
		&self,
		alias: &str,
		first: usize
	) -> (String, Vec<SqlValue>) {
		let mine = first;
		let login = first + 1;
		(
			format!(
				"(NOT {alias}.private OR {alias}.project_id = ANY(${mine}) OR EXISTS \
				 (SELECT 1 FROM github_repo_access ra WHERE ra.repo_id = {alias}.id AND \
				 ra.github_user_id = ${login}))"
			),
			vec![self.maintained.clone().into(), self.github_user_id.into()]
		)
	}
}

fn permission_of(entry: &Value) -> &'static str {
	let flag = |name: &str| {
		entry
			.pointer(&format!("/permissions/{name}"))
			.and_then(Value::as_bool)
			.unwrap_or(false)
	};
	if flag("admin") {
		"admin"
	} else if flag("maintain") {
		"maintain"
	} else if flag("push") {
		"write"
	} else if flag("triage") {
		"triage"
	} else {
		"read"
	}
}

pub(super) fn collaborators_of(page: &Value) -> Vec<(i64, &'static str)> {
	page.as_array()
		.map(|entries| {
			entries
				.iter()
				.filter_map(|entry| {
					Some((entry.get("id")?.as_i64()?, permission_of(entry)))
				})
				.collect()
		})
		.unwrap_or_default()
}

fn db_error(error: DbErr) -> ReadError { ReadError::Shape(error.to_string()) }

async fn sync_repo(state: &ApiState, repo: &github_repos::Model) -> ReadResult<()> {
	let github = state.support_runtime.tracker().github();
	let mut found = Vec::new();
	for page in 1..=MAX_PAGES {
		let path = format!(
			"repos/{}/collaborators?affiliation=all&per_page={PAGE}&page={page}",
			repo.full_name
		);
		let body = github.get_ok(repo.installation_id, &path).await?;
		let entries = collaborators_of(&body);
		let count = body.as_array().map_or(0, Vec::len);
		found.extend(entries);
		if count < PAGE {
			break;
		}
	}
	let db = &state.database;
	let txn = db.begin().await.map_err(db_error)?;
	txn.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"DELETE FROM github_repo_access WHERE repo_id = $1",
		[repo.id.into()]
	))
	.await
	.map_err(db_error)?;
	if !found.is_empty() {
		let ids: Vec<i64> = found.iter().map(|(id, _)| *id).collect();
		let permissions: Vec<String> = found
			.iter()
			.map(|(_, permission)| (*permission).to_owned())
			.collect();
		txn.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			concat!(
				"INSERT INTO github_repo_access (repo_id, github_user_id, permission, \
				 synced_at) ",
				"SELECT $1, u.id, u.permission, now() FROM unnest($2::bigint[], \
				 $3::text[]) ",
				"AS u(id, permission) ON CONFLICT (repo_id, github_user_id) DO UPDATE \
				 SET ",
				"permission = EXCLUDED.permission, synced_at = now()"
			),
			[repo.id.into(), ids.into(), permissions.into()]
		))
		.await
		.map_err(db_error)?;
	}
	txn.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"UPDATE github_repos SET access_synced_at = now() WHERE id = $1",
		[repo.id.into()]
	))
	.await
	.map_err(db_error)?;
	txn.commit().await.map_err(db_error)?;
	Ok(())
}

pub(super) async fn sync_pending(state: &ApiState) -> ReadResult<()> {
	let stale = (Utc::now() - RESYNC_AFTER).fixed_offset();
	let repos = GithubRepos::find()
		.filter(github_repos::Column::RemovedAt.is_null())
		.filter(github_repos::Column::Private.eq(true))
		.filter(
			github_repos::Column::AccessSyncedAt
				.is_null()
				.or(github_repos::Column::AccessSyncedAt.lt(stale))
		)
		.all(&state.database)
		.await
		.map_err(db_error)?;
	for repo in repos {
		match sync_repo(state, &repo).await {
			Ok(()) => {}
			Err(error @ ReadError::Paused(_)) => return Err(error),
			Err(error) => {
				tracing::warn!(%error, repo = repo.full_name, "couldn't read a repo's collaborators");
			}
		}
	}
	Ok(())
}

pub(super) async fn unlink(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<bool, DbErr> {
	let result = StaffGithubLinks::delete_many()
		.filter(staff_github_links::Column::UserId.eq(user_id))
		.exec(db)
		.await?;
	Ok(result.rows_affected > 0)
}

#[cfg(test)]
mod tests {
	use serde_json::json;
	use uuid::Uuid;

	use super::{Viewer, collaborators_of};
	use crate::api::permissions::perm;

	#[test]
	fn collaborator_permissions_take_the_highest_flag() {
		let page = json!([
			{ "id": 1, "permissions": { "admin": true, "push": true, "pull": true } },
			{ "id": 2, "permissions": { "push": true, "pull": true } },
			{ "id": 3, "permissions": { "triage": true, "pull": true } },
			{ "id": 4, "permissions": { "pull": true } },
			{ "login": "no-id" }
		]);
		assert_eq!(collaborators_of(&page), vec![
			(1, "admin"),
			(2, "write"),
			(3, "triage"),
			(4, "read")
		]);
	}

	#[test]
	fn rights_follow_the_access_table() {
		let project = Uuid::new_v4();
		let other = Uuid::new_v4();
		let dev =
			Viewer::new(1, perm::VIEW_ISSUES | perm::MANAGE_ISSUES, Vec::new(), None);
		assert!(dev.view_all && dev.can_manage(Some(other)) && dev.can_manage(None));
		let manage_only = Viewer::new(1, perm::MANAGE_ISSUES, Vec::new(), None);
		assert!(!manage_only.view_all && !manage_only.can_manage(Some(other)));
		let maintainer = Viewer::new(1, perm::SUPPORT_DEV, vec![project], None);
		assert!(!maintainer.view_all);
		assert!(
			maintainer.can_manage(Some(project)) && !maintainer.can_manage(Some(other))
		);
		assert!(maintainer.can_save_views());
		let support = Viewer::new(1, perm::VIEW_SUPPORT, Vec::new(), None);
		assert!(
			support.view_all
				&& !support.can_manage(Some(project))
				&& !support.can_save_views()
		);
		let admin = Viewer::new(
			1,
			perm::ADMINISTRATOR,
			Vec::new(),
			Some((9, "octo".to_owned()))
		);
		assert!(
			admin.view_all && admin.can_manage(None) && admin.github_user_id == Some(9)
		);
	}

	#[test]
	fn the_visibility_filter_binds_in_order() {
		let viewer = Viewer::new(1, perm::SUPPORT_DEV, vec![Uuid::nil()], None);
		let (sql, values) = viewer.visible_sql(4);
		assert!(sql.contains("($4 OR g.project_id = ANY($5))"));
		assert!(sql.contains("ra.github_user_id = $6"));
		assert!(sql.contains("NOT r.private"));
		assert!(sql.contains("NOT r.archived") && sql.contains("r.has_issues"));
		assert_eq!(values.len(), 3);
	}
}
