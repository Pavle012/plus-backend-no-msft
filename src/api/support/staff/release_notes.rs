use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State}
};
use chrono::{DateTime, FixedOffset};
use entities::{prelude::*, support_release_notes};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{SupportResult, staff::access::StaffGate}
};

pub(super) type NotesGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;

const MAX_NOTES: u64 = 200;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct NotesQuery {
	project_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ReleaseNote {
	id: Uuid,
	project_id: Uuid,
	version: String,
	released_at: Option<DateTime<FixedOffset>>,
	body: Option<String>,
	source_url: Option<String>,
	fetched_at: DateTime<FixedOffset>
}

impl From<support_release_notes::Model> for ReleaseNote {
	fn from(note: support_release_notes::Model) -> Self {
		Self {
			id: note.id,
			project_id: note.project_id,
			version: note.version,
			released_at: note.released_at,
			body: note.body,
			source_url: note.source_url,
			fetched_at: note.fetched_at
		}
	}
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportReleaseNotes")
		.summary("Stored release notes")
		.description(
			"Read-only. Newest release first, at most 200, optionally for one \
			 `project_id`. `body` is null when the version has no changelog section. \
			 Requires `VIEW_SUPPORT`, `MANAGE_SUPPORT` or `SUPPORT_DEV`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	_staff: NotesGate,
	Query(query): Query<NotesQuery>
) -> SupportResult<Json<Vec<ReleaseNote>>> {
	let mut select = SupportReleaseNotes::find()
		.order_by_desc(support_release_notes::Column::ReleasedAt)
		.order_by_desc(support_release_notes::Column::FetchedAt)
		.limit(MAX_NOTES);
	if let Some(project_id) = query.project_id {
		select = select.filter(support_release_notes::Column::ProjectId.eq(project_id));
	}
	Ok(Json(
		select
			.all(&state.database)
			.await?
			.into_iter()
			.map(ReleaseNote::from)
			.collect()
	))
}
