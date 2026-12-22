use chrono::{TimeDelta, Utc};
use entities::{prelude::*, support_alerts, support_issue_edits};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::{Expr, SimpleExpr}
};
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::alerts::{self, PRIVACY_EDIT_FAILING}
};

pub(in crate::api) const FAILURES_BEFORE_ALERT: i32 = 5;
const MAX_BACKOFF_MINUTES: i64 = 360;
const BATCH: u64 = 20;
const MAX_ERROR_CHARS: usize = 500;

pub(in crate::api) struct Edit {
	pub(in crate::api) issue_id: Uuid,
	pub(in crate::api) repo: String,
	pub(in crate::api) number: i32,
	pub(in crate::api) body: String
}

fn backoff(attempts: i32) -> TimeDelta {
	let minutes = 1_i64 << attempts.clamp(0, 9);
	TimeDelta::minutes(minutes.min(MAX_BACKOFF_MINUTES))
}

pub(in crate::api) async fn queue(
	db: &impl ConnectionTrait,
	edit: Edit
) -> Result<support_issue_edits::Model, DbErr> {
	SupportIssueEdits::delete_many()
		.filter(support_issue_edits::Column::IssueId.eq(edit.issue_id))
		.exec(db)
		.await?;
	let now = Utc::now().fixed_offset();
	support_issue_edits::ActiveModel {
		id: Set(Uuid::now_v7()),
		issue_id: Set(edit.issue_id),
		repo: Set(edit.repo),
		number: Set(edit.number),
		body: Set(edit.body),
		attempts: Set(0),
		next_attempt_at: Set(now),
		last_error: Set(None),
		created_at: Set(now)
	}
	.insert(db)
	.await
}

fn for_issue(issue_id: Uuid) -> SimpleExpr {
	Expr::cust_with_values("support_alerts.data->>'issue_id' = $1", [
		issue_id.to_string()
	])
}

async fn clear_alerts(state: &ApiState, issue_id: Uuid) -> Result<(), DbErr> {
	for alert in SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(PRIVACY_EDIT_FAILING))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.filter(for_issue(issue_id))
		.all(&state.database)
		.await?
	{
		let resolved = alerts::resolve(&state.database, alert).await?;
		alerts::announce(&state.support_runtime, &resolved);
	}
	Ok(())
}

pub(in crate::api) async fn attempt(
	state: &ApiState,
	row: support_issue_edits::Model
) -> Result<bool, DbErr> {
	let github = state.support_runtime.github();
	if !github.configured() {
		return Ok(false);
	}
	let issue_id = row.issue_id;
	let txn = state.database.begin().await?;
	let Some(row) = SupportIssueEdits::find_by_id(row.id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(false);
	};
	match github
		.edit_issue_body(&state.client, &row.repo, row.number, &row.body)
		.await
	{
		Ok(()) => {
			SupportIssueEdits::delete_by_id(row.id).exec(&txn).await?;
			txn.commit().await?;
			clear_alerts(state, issue_id).await?;
			Ok(true)
		}
		Err(error) => {
			tracing::warn!(%error, %issue_id, "couldn't edit a GitHub issue after a privacy deletion");
			let attempts = row.attempts.saturating_add(1);
			let repo = row.repo.clone();
			let number = row.number;
			let mut active: support_issue_edits::ActiveModel = row.into();
			active.attempts = Set(attempts);
			active.next_attempt_at = Set((Utc::now() + backoff(attempts)).fixed_offset());
			active.last_error = Set(Some(
				error.to_string().chars().take(MAX_ERROR_CHARS).collect()
			));
			active.update(&txn).await?;
			txn.commit().await?;
			if attempts == FAILURES_BEFORE_ALERT {
				let alert = alerts::raise(
					&state.database,
					PRIVACY_EDIT_FAILING,
					json!({
						"issue_id": issue_id,
						"repo": repo,
						"issue_number": number,
						"attempts": attempts,
					})
				)
				.await?;
				alerts::announce(&state.support_runtime, &alert);
			}
			Ok(false)
		}
	}
}

pub(in crate::api) async fn retry_due(state: &ApiState) -> Result<(), DbErr> {
	if !state.support_runtime.github().configured() {
		return Ok(());
	}
	let due = SupportIssueEdits::find()
		.filter(support_issue_edits::Column::NextAttemptAt.lte(Utc::now().fixed_offset()))
		.order_by_asc(support_issue_edits::Column::NextAttemptAt)
		.limit(BATCH)
		.all(&state.database)
		.await?;
	for row in due {
		attempt(state, row).await?;
	}
	Ok(())
}

pub(in crate::api) async fn pending(
	db: &impl ConnectionTrait
) -> Result<Vec<Uuid>, DbErr> {
	SupportIssueEdits::find()
		.select_only()
		.column(support_issue_edits::Column::IssueId)
		.order_by_asc(support_issue_edits::Column::CreatedAt)
		.into_tuple()
		.all(db)
		.await
}

#[cfg(test)]
mod tests {
	use chrono::TimeDelta;

	use super::backoff;

	#[test]
	fn backoff_doubles_up_to_six_hours() {
		assert_eq!(backoff(1), TimeDelta::minutes(2));
		assert_eq!(backoff(5), TimeDelta::minutes(32));
		assert_eq!(backoff(9), TimeDelta::minutes(360));
		assert_eq!(backoff(40), TimeDelta::minutes(360));
	}
}
