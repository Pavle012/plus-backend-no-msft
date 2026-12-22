use std::sync::LazyLock;

use aide::{
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation
};
use axum::{
	Json,
	body::Bytes,
	extract::State,
	http::{HeaderMap, StatusCode},
	response::{IntoResponse, Response}
};
use chrono::{TimeDelta, Utc};
use entities::{github_webhook_deliveries, prelude::*};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	Set,
	Statement
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::api::{
	ApiState,
	support::{issue_sync, tracker::webhook}
};

const SIGNATURE_HEADER: &str = "x-hub-signature-256";
const EVENT_HEADER: &str = "x-github-event";
const DELIVERY_HEADER: &str = "x-github-delivery";
const KEEP_FOR: TimeDelta = TimeDelta::days(14);
const MAX_ERROR_CHARS: usize = 500;
const STORE_SQL: &str = concat!(
	"INSERT INTO github_webhook_deliveries ",
	"(delivery_id, event, action, received_at, payload) VALUES ($1, $2, $3, now(), $4) ",
	"ON CONFLICT (delivery_id) DO UPDATE SET event = EXCLUDED.event, ",
	"action = EXCLUDED.action, payload = EXCLUDED.payload, ",
	"received_at = EXCLUDED.received_at, error = NULL ",
	"WHERE github_webhook_deliveries.processed_at IS NULL"
);

static PROCESSING: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn receive_doc(op: TransformOperation) -> TransformOperation {
	op.id("receiveGitHubWebhook")
		.summary("GitHub App webhook deliveries")
		.description(
			"For the GitHub App only. The `X-Hub-Signature-256` signature is checked on \
			 the raw body, then the delivery is stored and answered `202` before it's \
			 processed. A repeat of a delivery that was already processed is skipped. \
			 `issue_comment` bodies aren't stored. `503 github_not_configured` when the \
			 webhook secret isn't set, `401 bad_signature` when the signature doesn't \
			 match, `400 invalid` when the delivery or event header is missing or the \
			 body isn't JSON."
		)
		.tag("webhooks")
}

pub(super) fn public_router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/webhooks/github", post_with(receive, receive_doc))
}

fn refusal(status: StatusCode, code: &str, message: &str) -> Response {
	(status, Json(json!({ "error": code, "message": message }))).into_response()
}

async fn receive(
	State(state): State<ApiState>,
	headers: HeaderMap,
	body: Bytes
) -> Response {
	let github = state.support_runtime.github();
	if !github.webhooks_configured() {
		return refusal(
			StatusCode::SERVICE_UNAVAILABLE,
			"github_not_configured",
			"GitHub webhooks aren't set up yet"
		);
	}
	let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
	if !github.verify_webhook(header(SIGNATURE_HEADER), &body) {
		return refusal(
			StatusCode::UNAUTHORIZED,
			"bad_signature",
			"The webhook signature doesn't match"
		);
	}
	let (Some(delivery_id), Some(event)) = (
		header(DELIVERY_HEADER)
			.map(str::trim)
			.filter(|id| !id.is_empty()),
		header(EVENT_HEADER)
			.map(str::trim)
			.filter(|event| !event.is_empty())
	) else {
		return refusal(
			StatusCode::BAD_REQUEST,
			"invalid",
			"The delivery ID or event header is missing"
		);
	};
	let mut payload: Value = match serde_json::from_slice(&body) {
		Ok(payload) => payload,
		Err(_) =>
			return refusal(StatusCode::BAD_REQUEST, "invalid", "The body isn't JSON"),
	};
	strip_comment_bodies(event, &mut payload);
	let action = payload
		.get("action")
		.and_then(Value::as_str)
		.map(str::to_owned);
	let stored = store(
		&state.database,
		delivery_id,
		event,
		action.as_deref(),
		payload
	)
	.await;
	match stored {
		Ok(true) => {
			let state = state.clone();
			let delivery_id = delivery_id.to_owned();
			tokio::spawn(async move { process(&state, &delivery_id).await });
			StatusCode::ACCEPTED.into_response()
		}
		Ok(false) => StatusCode::ACCEPTED.into_response(),
		Err(error) => {
			tracing::error!(%error, delivery_id, event, "couldn't store a GitHub webhook");
			refusal(
				StatusCode::INTERNAL_SERVER_ERROR,
				"internal",
				"The delivery couldn't be stored"
			)
		}
	}
}

pub(super) fn strip_comment_bodies(event: &str, payload: &mut Value) {
	if event != "issue_comment" {
		return;
	}
	if let Some(comment) = payload.get_mut("comment").and_then(Value::as_object_mut) {
		comment.remove("body");
	}
	if let Some(changes) = payload.get_mut("changes").and_then(Value::as_object_mut) {
		changes.remove("body");
	}
}

async fn store(
	db: &impl ConnectionTrait,
	delivery_id: &str,
	event: &str,
	action: Option<&str>,
	payload: Value
) -> Result<bool, DbErr> {
	let result = db
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			STORE_SQL,
			[
				delivery_id.into(),
				event.into(),
				action.map(str::to_owned).into(),
				payload.into()
			]
		))
		.await?;
	Ok(result.rows_affected() > 0)
}

async fn process(state: &ApiState, delivery_id: &str) {
	let _turn = PROCESSING.lock().await;
	let db = &state.database;
	let row = match GithubWebhookDeliveries::find_by_id(delivery_id.to_owned())
		.one(db)
		.await
	{
		Ok(Some(row)) => row,
		Ok(None) => return,
		Err(error) => {
			tracing::warn!(%error, delivery_id, "couldn't load a GitHub webhook");
			return;
		}
	};
	if row.processed_at.is_some() {
		return;
	}
	let Some(payload) = row.payload.clone() else {
		return;
	};
	let outcome = issue_sync::handle_delivery(state, &row.event, &payload).await;
	let tracked = webhook::handle_delivery(state, &row.event, &payload).await;
	let outcome = outcome.and(tracked);
	let mut active: github_webhook_deliveries::ActiveModel = row.into();
	match outcome {
		Ok(()) => {
			active.processed_at = Set(Some(Utc::now().fixed_offset()));
			active.payload = Set(None);
			active.error = Set(None);
		}
		Err(error) => {
			tracing::warn!(%error, delivery_id, "a GitHub webhook couldn't be applied");
			active.error = Set(Some(
				error.to_string().chars().take(MAX_ERROR_CHARS).collect()
			));
		}
	}
	if let Err(error) = active.update(db).await {
		tracing::warn!(%error, delivery_id, "couldn't mark a GitHub webhook as processed");
	}
}

pub(super) async fn replay(state: &ApiState) {
	let waiting: Vec<String> = match GithubWebhookDeliveries::find()
		.filter(github_webhook_deliveries::Column::ProcessedAt.is_null())
		.filter(github_webhook_deliveries::Column::Payload.is_not_null())
		.order_by_asc(github_webhook_deliveries::Column::ReceivedAt)
		.all(&state.database)
		.await
	{
		Ok(rows) => rows.into_iter().map(|row| row.delivery_id).collect(),
		Err(error) => {
			tracing::warn!(%error, "couldn't load unprocessed GitHub webhooks");
			return;
		}
	};
	for delivery_id in waiting {
		process(state, &delivery_id).await;
	}
}

pub(super) async fn purge(db: &impl ConnectionTrait) -> Result<u64, DbErr> {
	let cutoff = (Utc::now() - KEEP_FOR).fixed_offset();
	Ok(GithubWebhookDeliveries::delete_many()
		.filter(github_webhook_deliveries::Column::ReceivedAt.lt(cutoff))
		.exec(db)
		.await?
		.rows_affected)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::strip_comment_bodies;

	#[test]
	fn comment_bodies_never_reach_the_table() {
		let mut created = json!({
			"action": "created",
			"comment": { "id": 1, "body": "my server is play.example.org" },
			"issue": { "number": 4, "body": "kept" }
		});
		strip_comment_bodies("issue_comment", &mut created);
		assert_eq!(created["comment"], json!({ "id": 1 }));
		assert_eq!(created["issue"]["body"], "kept");
		let mut edited = json!({
			"action": "edited",
			"comment": { "id": 1, "body": "new" },
			"changes": { "body": { "from": "old" } }
		});
		strip_comment_bodies("issue_comment", &mut edited);
		assert_eq!(edited["changes"], json!({}));
		let mut issue =
			json!({ "issue": { "body": "kept" }, "comment": { "body": "x" } });
		strip_comment_bodies("issues", &mut issue);
		assert_eq!(issue["comment"]["body"], "x");
	}
}
