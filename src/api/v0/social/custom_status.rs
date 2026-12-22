use std::time::Duration;

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{Json, extract::State, response::NoContent};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{player_custom_status, prelude::*, user};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter,
	QuerySelect, TransactionTrait,
	sea_query::{OnConflict, extension::postgres::PgFunc},
};
use serde::Deserialize;
use tokio::time::interval;
use tracing::warn;
use uuid::Uuid;

use crate::api::{
	ApiState,
	state::CustomStatus,
	text_filter,
	v0::{
		account::AuthenticatedPlayer,
		social::{
			SocialApiError,
			presence::{PresenceCause, presence_changed},
		},
	},
};

const MAX_TEXT_CHARS: usize = 80;
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize, JsonSchema)]
struct CustomStatusBody {
	text: String,
	#[serde(default)]
	expires_at: Option<DateTime<Utc>>,
}

pub(crate) fn live(
	text: String,
	expires_at: Option<DateTime<FixedOffset>>,
) -> Option<CustomStatus> {
	let custom_status = CustomStatus {
		text,
		expires_at: expires_at.map(|at| at.with_timezone(&Utc)),
	};
	custom_status.is_live(Utc::now()).then_some(custom_status)
}

pub(crate) async fn load(
	db: &impl ConnectionTrait,
	user_id: i32,
) -> Result<Option<CustomStatus>, DbErr> {
	Ok(PlayerCustomStatus::find_by_id(user_id)
		.one(db)
		.await?
		.and_then(|row| live(row.text, row.expires_at)))
}

fn view_doc(op: TransformOperation) -> TransformOperation {
	op.id("getCustomStatus")
		.summary("Get your custom status")
		.description(
			"Your custom status text, or `null` when none is set or it has expired.",
		)
		.tag("social")
}

fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("putCustomStatus")
		.summary("Set your custom status")
		.description(
			"Sets the text friends see next to your status, 1 to 80 characters. \
			 `expires_at` is optional and must be in the future; the status clears itself \
			 then. Friends only see it while you show as online, busy or away. Shares the \
			 status change rate limit; the 429 carries `retry_after` in seconds.",
		)
		.tag("social")
}

fn clear_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteCustomStatus")
		.summary("Clear your custom status")
		.description("Removes your custom status. Shares the status change rate limit.")
		.tag("social")
}

pub(crate) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/account/custom-status",
		get_with(self::view, self::view_doc)
			.put_with(self::update, self::update_doc)
			.delete_with(self::clear, self::clear_doc),
	)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn view(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<Option<CustomStatus>>, SocialApiError> {
	Ok(Json(load(&state.database, player.id).await?))
}

fn validate(
	state: &ApiState,
	body: CustomStatusBody,
) -> Result<CustomStatus, SocialApiError> {
	let text = body.text.trim();
	if text.is_empty() {
		return Err(SocialApiError::invalid(
			"Type a status, or clear it instead.",
		));
	}
	if text.chars().count() > MAX_TEXT_CHARS {
		return Err(SocialApiError::invalid(format!(
			"Keep your status to {MAX_TEXT_CHARS} characters."
		)));
	}
	if text.chars().any(char::is_control) {
		return Err(SocialApiError::invalid(
			"Your status has to fit on one line.",
		));
	}
	if text_filter::check(&state.settings.get().text_filter, text).is_err() {
		return Err(SocialApiError::invalid(
			"That status isn't allowed. Try another one.",
		));
	}
	if body
		.expires_at
		.is_some_and(|expires_at| expires_at <= Utc::now())
	{
		return Err(SocialApiError::invalid(
			"Pick a time in the future for it to clear.",
		));
	}
	Ok(CustomStatus {
		text: text.to_owned(),
		expires_at: body.expires_at,
	})
}

async fn check_limit(state: &ApiState, player_id: i32) -> Result<(), SocialApiError> {
	match state.status_limit.check(player_id).await {
		Some(retry_after) => Err(SocialApiError::RateLimited {
			message: "You're changing your status too quickly. Try again in a moment."
				.to_owned(),
			retry_after,
		}),
		None => Ok(()),
	}
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn update(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	Json(body): Json<CustomStatusBody>,
) -> Result<Json<CustomStatus>, SocialApiError> {
	let custom_status = validate(&state, body)?;
	check_limit(&state, player.id).await?;

	PlayerCustomStatus::insert(player_custom_status::ActiveModel {
		user_id: Set(player.id),
		text: Set(custom_status.text.clone()),
		expires_at: Set(custom_status.expires_at.map(DateTime::<FixedOffset>::from)),
		updated_at: Set(Utc::now().into()),
	})
	.on_conflict(
		OnConflict::column(player_custom_status::Column::UserId)
			.update_columns([
				player_custom_status::Column::Text,
				player_custom_status::Column::ExpiresAt,
				player_custom_status::Column::UpdatedAt,
			])
			.to_owned(),
	)
	.exec_without_returning(&state.database)
	.await?;

	apply(&state, player.minecraft_uuid, Some(custom_status.clone())).await;
	Ok(Json(custom_status))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn clear(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<NoContent, SocialApiError> {
	check_limit(&state, player.id).await?;
	PlayerCustomStatus::delete_by_id(player.id)
		.exec(&state.database)
		.await?;
	apply(&state, player.minecraft_uuid, None).await;
	Ok(NoContent)
}

async fn apply(state: &ApiState, owner: Uuid, custom_status: Option<CustomStatus>) {
	if let Some(runtime) = state.realtime.player_runtime.write().await.get_mut(&owner) {
		runtime.custom_status = custom_status;
	}
	presence_changed(state, owner, PresenceCause::Override).await;
}

pub(in crate::api) fn spawn_custom_status_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = interval(SWEEP_INTERVAL);
		loop {
			interval.tick().await;
			if let Err(error) = sweep(&state).await {
				warn!("Unable to clear expired custom statuses: {error}");
			}
		}
	});
}

async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	let now = Utc::now();
	let txn = state.database.begin().await?;
	let users = PlayerCustomStatus::delete_many()
		.filter(
			player_custom_status::Column::ExpiresAt
				.lte(DateTime::<FixedOffset>::from(now)),
		)
		.exec_with_returning(&txn)
		.await?
		.into_iter()
		.map(|status| status.user_id)
		.collect::<Vec<_>>();
	if users.is_empty() {
		return Ok(());
	}
	let mut players = User::find()
		.select_only()
		.column(user::Column::MinecraftUuid)
		.filter(user::Column::Id.into_expr().eq(PgFunc::any(users)))
		.into_tuple::<Uuid>()
		.all(&txn)
		.await?;
	txn.commit().await?;

	{
		let mut runtimes = state.realtime.player_runtime.write().await;
		players.retain(|player| {
			runtimes.get_mut(player).is_some_and(|runtime| {
				runtime
					.custom_status
					.take_if(|custom_status| !custom_status.is_live(now))
					.is_some()
			})
		});
	}
	for player in players {
		presence_changed(state, player, PresenceCause::Override).await;
	}
	Ok(())
}
