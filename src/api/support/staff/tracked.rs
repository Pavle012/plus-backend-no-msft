use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use schemars::JsonSchema;
use sea_orm::TransactionTrait;
use serde::Deserialize;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		agent::tracked::{self, Actor, TrackedFields, TrackedList},
		releases,
		snooze,
		staff::access::{ManageGate, Need, StaffGate}
	}
};

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TrackedPath {
	id: Uuid,
	key: String
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("putSupportTrackedIssue")
		.summary("Create or change one tracked issue")
		.description(
			"Same fields and checks as the agent's `support_agent_issues` for one \
			 `key`: `title`, `state`, `resolution`, `resolution_detail`, \
			 `snooze_release`, `issue_ref` (`{repo, number}` of a GitHub issue linked \
			 to the ticket). Fields left out keep their value. Resolutions follow the \
			 ticket's staff rules: `duplicate` and `known_issue` are refused, \
			 `bug_filed` needs a filed issue linked to the ticket (`422 no_issue`). The \
			 agent's resolve and hold gates don't apply, but on a resolved or closed \
			 ticket every issue must stay `done` (`409 resolved`), since resolving or \
			 closing a ticket marks its unfinished issues `done` with the ticket's \
			 resolution (`wont_fix` when it has none). An `open` issue wakes the agent \
			 with `tracked_open`, and reopens a `pending` or `on_hold` ticket (an \
			 `on_hold` one unless it's in an incident). Any other change leaves the \
			 ticket's status alone, also when it ends the release wait the ticket was \
			 on hold for. Answers the ticket's full list. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TrackedPath>,
	Json(body): Json<TrackedFields>
) -> SupportResult<Json<TrackedList>> {
	let cipher = state.support_runtime.cipher()?;
	let change = tracked::clean(&path.key, &body, None)?;
	let txn = state.database.begin().await?;
	let ticket = releases::lock_ticket(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	let written = tracked::write(
		&txn,
		cipher,
		ticket,
		vec![change],
		Actor::Staff(staff.user.id)
	)
	.await?;
	txn.commit().await?;
	let done = &written.reconciled;
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&done.ticket);
	snooze::wake_after(&state, &done.ticket, done.wake, done.moved).await;
	Ok(Json(TrackedList {
		tracked_issues: written.tracked_issues
	}))
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportTrackedIssue")
		.summary("Delete one tracked issue")
		.description(
			"`404` when the ticket has no such key. The ticket's status doesn't change, \
			 also when it was on hold only for this issue's release. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TrackedPath>
) -> SupportResult<StatusCode> {
	let key = tracked::clean_key(&path.key)?;
	let txn = state.database.begin().await?;
	let ticket = releases::lock_ticket(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Manage).await?;
	let done = tracked::remove(&txn, ticket, &key, staff.user.id).await?;
	txn.commit().await?;
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&done.ticket);
	snooze::wake_after(&state, &done.ticket, done.wake, done.moved).await;
	Ok(StatusCode::NO_CONTENT)
}
