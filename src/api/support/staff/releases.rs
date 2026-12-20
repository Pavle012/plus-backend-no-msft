use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportWatchSource,
	support_issues,
	support_projects
};
use schemars::JsonSchema;
use sea_orm::{ActiveModelTrait, EntityTrait, Set, TransactionTrait};
use serde::Deserialize;
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		releases::{self, Fired, NewWatch, SOURCE_SELF, WatchView},
		staff::{
			TicketPath,
			access::{ManageGate, Need, ReadGate, StaffGate, SupportStaff},
			macros::IdPath
		},
		tickets
	}
};

pub(super) type ShipGate = StaffGate<{ perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AddWatch {
	project_id: Uuid,
	mod_id: Option<String>,
	version: String,
	message: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct WatchPath {
	id: Uuid,
	watch_id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct Shipped {
	version: String,
	mod_id: Option<String>
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(super) struct ShipIssue {
	version: Option<String>,
	mod_id: Option<String>
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportReleaseWatches")
		.summary("A ticket's release watches")
		.description(
			"Every watch on the ticket, fired or not, oldest first. Requires read \
			 access to the ticket."
		)
		.tag("support")
}

pub(super) fn add_doc(op: TransformOperation) -> TransformOperation {
	op.id("addSupportReleaseWatch")
		.summary("Message the player when a release is out")
		.description(
			"Adds a watch on `{project_id, mod_id?, version}`. When that version \
			 reaches the player (release check, or Shipped now), `message` goes to \
			 them, or the project's default release message. It works on any status and \
			 never reopens a ticket. `mod_id` is required for the OneClient bundles \
			 project. A ticket can hold several watches; each fires once. `message` \
			 takes at most 1,000 characters (`422 too_long`). Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("removeSupportReleaseWatch")
		.summary("Remove a release watch")
		.description("`409 fired` once the watch has fired. Requires `MANAGE_SUPPORT`.")
		.tag("support")
}

pub(super) fn project_doc(op: TransformOperation) -> TransformOperation {
	op.id("shipSupportProject")
		.summary("Shipped now for a project")
		.description(
			"Fires every unfired release watch, release snooze and fixed incident on \
			 the project whose version is at or below `version`, without waiting for \
			 the release check. `mod_id` is required for the OneClient bundles project \
			 and only matches that mod. Answers how many fired. Requires \
			 `MANAGE_SUPPORT`, or `SUPPORT_DEV` as a maintainer of the project."
		)
		.tag("support")
}

pub(super) fn issue_doc(op: TransformOperation) -> TransformOperation {
	op.id("shipSupportIssue")
		.summary("Shipped now for an issue")
		.description(
			"Fires the issue's release watches on every linked ticket now. A linked \
			 ticket without one gets one that fires at once. Tickets in an incident are \
			 skipped; they get the incident's fix message instead. Tracked issues that \
			 wait on this fix's release go back to `open` and wake the agent, in an \
			 incident too. Marks the issue's \"Fixed in which version?\" item done. An optional body `{version?, \
			 mod_id?}` first records the version that shipped the fix on the issue \
			 (`mod_id` is required for the OneClient bundles project). `409 no_project` \
			 when the issue has no project. Requires `MANAGE_SUPPORT`, or `SUPPORT_DEV` \
			 as a maintainer of the issue's project."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<Vec<WatchView>>> {
	let ticket = tickets::by_id(&state.database, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&state.database, &ticket, Need::Read).await?;
	Ok(Json(
		releases::watches_of(&state.database, ticket.id).await?
	))
}

pub(super) async fn add(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<AddWatch>
) -> SupportResult<(StatusCode, Json<WatchView>)> {
	let message = releases::clean_message(body.message)?;
	let target =
		releases::target(&state.database, body.project_id, body.mod_id, &body.version)
			.await?;
	let self_hosted = target.project.release_source == SOURCE_SELF;
	let project_id = target.project.id;
	let txn = state.database.begin().await?;
	let ticket = releases::lock_ticket(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	let watch = releases::add_watch(&txn, &ticket, NewWatch {
		target,
		message,
		source: SupportWatchSource::Staff,
		actor: Some(staff.user.id),
		agent_run_id: None,
		test_build_id: None
	})
	.await?;
	txn.commit().await?;
	state.support_runtime.staff_events().ticket_updated(&ticket);
	if self_hosted {
		releases::kick(&state, project_id);
	}
	Ok((StatusCode::CREATED, Json(watch.into())))
}

pub(super) async fn remove(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<WatchPath>
) -> SupportResult<StatusCode> {
	let txn = state.database.begin().await?;
	let ticket = releases::lock_ticket(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	releases::remove_watch(&txn, &ticket, path.watch_id, Some(staff.user.id), None)
		.await?;
	txn.commit().await?;
	state.support_runtime.staff_events().ticket_updated(&ticket);
	Ok(StatusCode::NO_CONTENT)
}

fn may_ship(
	staff: &SupportStaff,
	project: &support_projects::Model
) -> SupportResult<()> {
	if staff.holds(perm::MANAGE_SUPPORT)
		|| (staff.holds(perm::SUPPORT_DEV)
			&& project.maintainer_ids.contains(&staff.user.id))
	{
		Ok(())
	} else {
		Err(SupportError::Forbidden(
			"Only the project's maintainers or MANAGE_SUPPORT can mark it shipped"
		))
	}
}

pub(super) async fn ship_project(
	State(state): State<ApiState>,
	StaffGate(staff): ShipGate,
	Path(path): Path<IdPath>,
	Json(body): Json<Shipped>
) -> SupportResult<Json<Fired>> {
	state.support_runtime.cipher()?;
	let target =
		releases::target(&state.database, path.id, body.mod_id, &body.version).await?;
	may_ship(&staff, &target.project)?;
	Ok(Json(
		releases::shipped(
			&state,
			&target.project,
			&target.version,
			target.mod_id.as_deref()
		)
		.await?
	))
}

pub(super) async fn ship_issue(
	State(state): State<ApiState>,
	StaffGate(staff): ShipGate,
	Path(path): Path<IdPath>,
	body: Option<Json<ShipIssue>>
) -> SupportResult<Json<Fired>> {
	state.support_runtime.cipher()?;
	let body = body.map(|Json(body)| body).unwrap_or_default();
	let issue = SupportIssues::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let project = match issue.project_id {
		Some(id) => SupportProjects::find_by_id(id).one(&state.database).await?,
		None => None
	}
	.ok_or_else(|| {
		SupportError::conflict("no_project", "This issue has no project to ship")
	})?;
	may_ship(&staff, &project)?;
	let issue = match body.version.as_deref() {
		Some(version) => {
			let target =
				releases::target(&state.database, project.id, body.mod_id, version)
					.await?;
			let mut active: support_issues::ActiveModel = issue.into();
			active.fixed_in_version = Set(Some(target.version));
			active.fixed_mod_id = Set(target.mod_id);
			active.update(&state.database).await?
		}
		None => issue
	};
	Ok(Json(
		releases::issue_shipped(&state, &project, &issue, staff.user.id).await?
	))
}
