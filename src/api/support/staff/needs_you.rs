use std::{
	collections::{HashMap, HashSet},
	sync::{Arc, LazyLock},
	time::Duration
};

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
	support_needs_you,
	support_projects
};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		incidents::INCIDENT_FIX,
		issue_sync::{DUPLICATE_OF, FIXED_VERSION},
		releases::{self, Published, SOURCE_GITHUB, SOURCE_MODRINTH, SOURCE_SELF},
		staff::{
			access::{StaffGate, SupportStaff},
			issue_admin::{IssueRow, rows},
			views::open_json
		}
	}
};

pub(in crate::api) const GITHUB_PURGE: &str = "github_purge";
pub(in crate::api) const SCAN_DATA_REMOVAL: &str = "scan_data_removal";

const RELEASES_TTL: Duration = Duration::from_secs(30 * 60);

static RELEASES: LazyLock<Cache<Uuid, Arc<Vec<Published>>>> =
	LazyLock::new(|| Cache::builder().time_to_live(RELEASES_TTL).build());

pub(super) type ListGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;
pub(super) type AdminGate = StaffGate<{ perm::ADMINISTRATOR }>;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ItemPath {
	id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct NeedsYouItem {
	id: Uuid,
	kind: String,
	issue_id: Option<Uuid>,
	ticket_id: Option<Uuid>,
	project_id: Option<Uuid>,
	incident_id: Option<Uuid>,
	asked_at: DateTime<FixedOffset>,
	reasked_at: Option<DateTime<FixedOffset>>,
	data: Option<Value>,
	issue: Option<IssueRow>,
	suggested_version: Option<String>,
	suggested_released_at: Option<DateTime<Utc>>
}

struct Viewer {
	user_id: i32,
	admin: bool,
	manage: bool,
	dev: bool
}

impl Viewer {
	fn of(staff: &SupportStaff) -> Self {
		Self {
			user_id: staff.user.id,
			admin: staff.holds(perm::ADMINISTRATOR),
			manage: staff.holds(perm::MANAGE_SUPPORT),
			dev: staff.holds(perm::SUPPORT_DEV)
		}
	}

	fn sees(&self, kind: &str, maintainers: Option<&[i32]>) -> bool {
		match kind {
			GITHUB_PURGE | SCAN_DATA_REMOVAL => self.admin,
			FIXED_VERSION | DUPLICATE_OF => match maintainers {
				Some(ids) if !ids.is_empty() => self.dev && ids.contains(&self.user_id),
				_ => self.manage
			},
			_ => false
		}
	}

	fn sees_incident(&self, creator: Option<i32>) -> bool {
		match creator {
			Some(id) => id == self.user_id,
			None => self.manage
		}
	}
}

fn first_after(published: &[Published], since: DateTime<Utc>) -> Option<&Published> {
	published
		.iter()
		.filter(|release| release.at >= since)
		.min_by_key(|release| release.at)
}

fn warm(state: &ApiState, project: &support_projects::Model) {
	let state = state.clone();
	let project = project.clone();
	tokio::spawn(async move {
		let loaded = RELEASES
			.try_get_with(project.id, async {
				releases::published(&state, &project).await.map(Arc::new)
			})
			.await;
		if let Err(error) = loaded {
			tracing::debug!(%error, project = %project.id, "couldn't load releases for a Needs you suggestion");
		}
	});
}

async fn suggestion(
	state: &ApiState,
	item: &support_needs_you::Model,
	issue: Option<&support_issues::Model>,
	project: Option<&support_projects::Model>
) -> (Option<String>, Option<DateTime<Utc>>) {
	let Some(project) = project.filter(|_| item.kind == FIXED_VERSION) else {
		return (None, None);
	};
	match project.release_source.as_str() {
		SOURCE_SELF => (
			state.support_runtime.backend_version().map(str::to_owned),
			None
		),
		SOURCE_MODRINTH | SOURCE_GITHUB => {
			let Some(published) = RELEASES.get(&project.id).await else {
				warm(state, project);
				return (None, None);
			};
			let since = issue
				.and_then(|issue| issue.closed_at)
				.unwrap_or(item.asked_at)
				.with_timezone(&Utc);
			first_after(&published, since).map_or((None, None), |release| {
				(Some(release.version.clone()), Some(release.at))
			})
		}
		_ => (None, None)
	}
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportNeedsYou")
		.summary("Open Needs you items the caller can act on")
		.description(
			"Oldest first. \"Fixed in which version?\" (`fixed_version`) and \
			 \"Duplicate of which issue?\" (`duplicate_of`) go to the project's \
			 maintainers, or to `MANAGE_SUPPORT` holders when the project has none. \
			 GitHub purge requests (`github_purge`) and `scan-data/` removals \
			 (`scan_data_removal`) go to `ADMINISTRATOR` only, and `data` is returned \
			 decrypted on `scan_data_removal` items. \"Mark the incident fixed?\" \
			 (`incident_fix`, with `incident_id`) goes to the incident's creator, or to \
			 `MANAGE_SUPPORT` holders when it has none, and is done once the incident is \
			 marked fixed or closed. `issue` is the linked issue's row. \
			 On `fixed_version` items, `suggested_version` is the first release the \
			 release check saw after the issue closed and `suggested_released_at` its \
			 release date; for a `self` project it's the version the backend runs, with \
			 no date."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ListGate
) -> SupportResult<Json<Vec<NeedsYouItem>>> {
	let db = &state.database;
	let open = SupportNeedsYou::find()
		.filter(support_needs_you::Column::DoneAt.is_null())
		.order_by_asc(support_needs_you::Column::AskedAt)
		.all(db)
		.await?;
	let project_ids: Vec<Uuid> = open
		.iter()
		.filter_map(|item| item.project_id)
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let projects: HashMap<Uuid, support_projects::Model> = if project_ids.is_empty() {
		HashMap::new()
	} else {
		SupportProjects::find()
			.filter(support_projects::Column::Id.is_in(project_ids))
			.all(db)
			.await?
			.into_iter()
			.map(|project| (project.id, project))
			.collect()
	};
	let incident_ids: Vec<Uuid> = open
		.iter()
		.filter_map(|item| item.incident_id)
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let creators: HashMap<Uuid, Option<i32>> = if incident_ids.is_empty() {
		HashMap::new()
	} else {
		SupportIncidents::find()
			.filter(support_incidents::Column::Id.is_in(incident_ids))
			.all(db)
			.await?
			.into_iter()
			.map(|incident| (incident.id, incident.created_by))
			.collect()
	};
	let viewer = Viewer::of(&staff);
	let shown: Vec<support_needs_you::Model> = open
		.into_iter()
		.filter(|item| {
			if item.kind == INCIDENT_FIX {
				return item
					.incident_id
					.and_then(|id| creators.get(&id))
					.is_some_and(|creator| viewer.sees_incident(*creator));
			}
			let maintainers = item
				.project_id
				.and_then(|id| projects.get(&id))
				.map(|project| project.maintainer_ids.as_slice());
			viewer.sees(&item.kind, maintainers)
		})
		.collect();
	if shown.is_empty() {
		return Ok(Json(Vec::new()));
	}
	let issue_ids: Vec<Uuid> = shown
		.iter()
		.filter_map(|item| item.issue_id)
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let issues: Vec<support_issues::Model> = if issue_ids.is_empty() {
		Vec::new()
	} else {
		SupportIssues::find()
			.filter(support_issues::Column::Id.is_in(issue_ids))
			.all(db)
			.await?
	};
	let models: HashMap<Uuid, support_issues::Model> = issues
		.iter()
		.map(|issue| (issue.id, issue.clone()))
		.collect();
	let issue_rows: HashMap<Uuid, IssueRow> = rows(&state, issues, &staff)
		.await?
		.into_iter()
		.map(|row| (row.id, row))
		.collect();
	let cipher = if shown.iter().any(|item| item.kind == SCAN_DATA_REMOVAL) {
		Some(state.support_runtime.cipher()?)
	} else {
		None
	};
	let mut items = Vec::with_capacity(shown.len());
	for item in shown {
		let issue = item.issue_id.and_then(|id| models.get(&id));
		let project = item.project_id.and_then(|id| projects.get(&id));
		let (suggested_version, suggested_released_at) =
			suggestion(&state, &item, issue, project).await;
		let data = match (&cipher, item.kind == SCAN_DATA_REMOVAL) {
			(Some(cipher), true) => open_json(cipher, item.data.clone())?,
			_ => None
		};
		items.push(NeedsYouItem {
			issue: item.issue_id.and_then(|id| issue_rows.get(&id).cloned()),
			id: item.id,
			kind: item.kind,
			issue_id: item.issue_id,
			ticket_id: item.ticket_id,
			project_id: item.project_id,
			incident_id: item.incident_id,
			asked_at: item.asked_at,
			reasked_at: item.reasked_at,
			data,
			suggested_version,
			suggested_released_at
		});
	}
	Ok(Json(items))
}

pub(super) fn done_doc(op: TransformOperation) -> TransformOperation {
	op.id("markSupportNeedsYouDone")
		.summary("Mark a GitHub purge or scan-data removal item done")
		.description(
			"`ADMINISTRATOR` only. Sets `done_at` and clears `data` in the same \
			 transaction. `409 wrong_kind` for `fixed_version` and `duplicate_of`, \
			 which are answered with `PUT /admin/support/issues/{id}`, and for \
			 `incident_fix`, which is done by marking the incident fixed; `409 done` \
			 when it's already done."
		)
		.tag("support")
}

pub(super) async fn done(
	State(state): State<ApiState>,
	_staff: AdminGate,
	Path(path): Path<ItemPath>
) -> SupportResult<StatusCode> {
	let txn = state.database.begin().await?;
	let item = SupportNeedsYou::find_by_id(path.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if item.kind == INCIDENT_FIX {
		return Err(SupportError::conflict(
			"wrong_kind",
			"Mark the incident fixed instead"
		));
	}
	if !matches!(item.kind.as_str(), GITHUB_PURGE | SCAN_DATA_REMOVAL) {
		return Err(SupportError::conflict(
			"wrong_kind",
			"Answer this one on the issue instead"
		));
	}
	if item.done_at.is_some() {
		return Err(SupportError::conflict("done", "This item is already done"));
	}
	let mut active: support_needs_you::ActiveModel = item.into();
	active.done_at = Set(Some(Utc::now().fixed_offset()));
	active.data = Set(None);
	active.update(&txn).await?;
	txn.commit().await?;
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, Utc};

	use super::{Published, Viewer, first_after};

	fn viewer(admin: bool, manage: bool, dev: bool) -> Viewer {
		Viewer {
			user_id: 7,
			admin,
			manage,
			dev
		}
	}

	#[test]
	fn items_go_to_the_people_who_answer_them() {
		let maintainer = viewer(false, false, true);
		let manager = viewer(false, true, false);
		let admin = viewer(true, true, true);
		assert!(maintainer.sees("fixed_version", Some(&[7, 8])));
		assert!(!maintainer.sees("fixed_version", Some(&[8])));
		assert!(!maintainer.sees("duplicate_of", None));
		assert!(!manager.sees("fixed_version", Some(&[8])));
		assert!(manager.sees("duplicate_of", Some(&[])));
		assert!(manager.sees("fixed_version", None));
		assert!(!manager.sees("github_purge", None));
		assert!(!manager.sees("scan_data_removal", None));
		assert!(admin.sees("github_purge", None));
		assert!(admin.sees("scan_data_removal", None));
		assert!(!admin.sees("fixed_version", Some(&[8])));
		assert!(!admin.sees("something_else", None));
	}

	#[test]
	fn the_suggestion_is_the_first_release_after_the_close() {
		let closed = Utc::now();
		let release = |version: &str, hours: i64| Published {
			version: version.to_owned(),
			at: closed + TimeDelta::hours(hours)
		};
		let published = vec![
			release("1.0.0", -5),
			release("1.0.2", 30),
			release("1.0.1", 2),
		];
		assert_eq!(
			first_after(&published, closed).map(|release| release.version.as_str()),
			Some("1.0.1")
		);
		assert!(first_after(&published, closed + TimeDelta::hours(31)).is_none());
	}
}
