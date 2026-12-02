use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use entities::{analytics_note, event, prelude::*};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait as _, ActiveValue, ColumnTrait as _, Condition, DbErr, EntityTrait,
	QueryFilter as _, QueryOrder as _, Set,
	prelude::DateTimeWithTimeZone,
	sea_query::{Expr, Func},
};
use serde::{Deserialize, Serialize};

use super::{AnalyticsError, AnalyticsPeriod, PrivateAnalyticsAuth};
use crate::api::{ApiState, permissions::Caller};

const MAX_TITLE: usize = 100;
const MAX_BODY: usize = 2000;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct NoteBody {
	starts_at: DateTimeWithTimeZone,
	/// Left out for a single moment.
	ends_at: Option<DateTimeWithTimeZone>,
	title: String,
	body: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct NoteView {
	id: i32,
	starts_at: DateTimeWithTimeZone,
	ends_at: Option<DateTimeWithTimeZone>,
	title: String,
	body: Option<String>,
	/// Username of whoever wrote it, when known.
	author: Option<String>,
	created_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct EventSpan {
	id: i32,
	name: String,
	starts_at: DateTimeWithTimeZone,
	ends_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Markers {
	notes: Vec<NoteView>,
	events: Vec<EventSpan>,
}

pub(super) fn markers_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsMarkers")
		.summary("Notes and events to mark on charts")
		.description(
			"Lists the notes and daily reward events overlapping `start` to \
			 `end` (UTC days, both inclusive), oldest first. Requires `VIEW_ANALYTICS`.",
		)
		.tag("analytics")
}

pub(super) fn create_note_doc(op: TransformOperation) -> TransformOperation {
	op.id("createAnalyticsNote")
		.summary("Add a chart note")
		.description("Adds a note shown on every chart covering its time. Requires `VIEW_ANALYTICS`.")
		.tag("analytics")
}

pub(super) fn update_note_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateAnalyticsNote")
		.summary("Replace a chart note")
		.description("Replaces a note's time and text. Requires `VIEW_ANALYTICS`.")
		.tag("analytics")
}

pub(super) fn delete_note_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteAnalyticsNote")
		.summary("Delete a chart note")
		.description("Requires `VIEW_ANALYTICS`.")
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn markers_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Query(period): Query<AnalyticsPeriod>,
) -> Result<Json<Markers>, AnalyticsError> {
	let period = period.validate()?;
	let start = period.start_timestamp();
	let end = period.end_timestamp_exclusive();

	let mut notes = AnalyticsNote::find().find_also_related(User);
	if let Some(start) = start {
		let last = Func::coalesce([
			Expr::col(analytics_note::Column::EndsAt).into(),
			Expr::col(analytics_note::Column::StartsAt).into(),
		]);
		notes = notes.filter(Expr::expr(last).gte(start));
	}
	if let Some(end) = end {
		notes = notes.filter(analytics_note::Column::StartsAt.lt(end));
	}
	let notes = notes
		.order_by_asc(analytics_note::Column::StartsAt)
		.all(&state.database)
		.await?
		.into_iter()
		.map(|(note, author)| NoteView {
			id: note.id,
			starts_at: note.starts_at,
			ends_at: note.ends_at,
			title: note.title,
			body: note.body,
			author: author.and_then(|author| author.username),
			created_at: note.created_at,
		})
		.collect();

	let mut overlapping = Condition::all();
	if let Some(start) = start {
		overlapping = overlapping.add(event::Column::EndsAt.gt(start));
	}
	if let Some(end) = end {
		overlapping = overlapping.add(event::Column::StartsAt.lt(end));
	}
	let events = Event::find()
		.filter(overlapping)
		.order_by_asc(event::Column::StartsAt)
		.all(&state.database)
		.await?
		.into_iter()
		.map(|event| EventSpan {
			id: event.id,
			name: event.name,
			starts_at: event.starts_at,
			ends_at: event.ends_at,
		})
		.collect();

	Ok(Json(Markers { notes, events }))
}

#[tracing::instrument(level = "debug", skip(state, auth))]
pub(super) async fn create_note_endpoint(
	State(state): State<ApiState>,
	auth: PrivateAnalyticsAuth,
	Json(body): Json<NoteBody>,
) -> Result<StatusCode, AnalyticsError> {
	let mut row = checked_row(body, ActiveValue::NotSet)?;
	row.created_by = Set(match auth.0 {
		Caller::Player(player) => Some(player.id),
		Caller::Key { .. } => None,
	});
	row.insert(&state.database).await?;

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn update_note_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Path(id): Path<i32>,
	Json(body): Json<NoteBody>,
) -> Result<StatusCode, AnalyticsError> {
	AnalyticsNote::update(checked_row(body, ActiveValue::Unchanged(id))?)
		.exec(&state.database)
		.await
		.map_err(|error| match error {
			DbErr::RecordNotUpdated => AnalyticsError::NotFound,
			error => error.into(),
		})?;

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn delete_note_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Path(id): Path<i32>,
) -> Result<StatusCode, AnalyticsError> {
	let result = AnalyticsNote::delete_by_id(id).exec(&state.database).await?;
	if result.rows_affected == 0 {
		return Err(AnalyticsError::NotFound);
	}

	Ok(StatusCode::NO_CONTENT)
}

fn checked_row(
	body: NoteBody,
	id: ActiveValue<i32>,
) -> Result<analytics_note::ActiveModel, AnalyticsError> {
	let title = body.title.trim();
	if title.is_empty() || title.chars().count() > MAX_TITLE {
		return Err(AnalyticsError::InvalidNote("`title` must be 1 to 100 characters"));
	}
	let text = body.body.as_deref().map(str::trim).filter(|text| !text.is_empty());
	if text.is_some_and(|text| text.chars().count() > MAX_BODY) {
		return Err(AnalyticsError::InvalidNote("`body` must be at most 2000 characters"));
	}
	if body.ends_at.is_some_and(|ends_at| ends_at <= body.starts_at) {
		return Err(AnalyticsError::InvalidNote("`ends_at` must be after `starts_at`"));
	}

	Ok(analytics_note::ActiveModel {
		id,
		starts_at: Set(body.starts_at),
		ends_at: Set(body.ends_at),
		title: Set(title.to_owned()),
		body: Set(text.map(str::to_owned)),
		created_by: ActiveValue::NotSet,
		created_at: ActiveValue::NotSet,
	})
}
