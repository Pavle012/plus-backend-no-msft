use std::collections::{HashMap, HashSet};

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Query, State}
};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportIncidentStatus,
	support_incidents,
	support_projects
};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{SupportResult, player::SupportPlayer}
};

const MAX_MODS: usize = 500;

#[derive(Debug, Deserialize, JsonSchema)]
struct KnownQuery {
	#[serde(default)]
	mods: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
struct KnownIncident {
	id: Uuid,
	title: String,
	public_message: String,
	project: Option<String>,
	project_id: Option<Uuid>,
	status_url: Option<String>,
	outage: bool,
	affects_you: bool
}

fn mods_of(query: Option<&str>) -> HashSet<String> {
	query
		.unwrap_or_default()
		.split(',')
		.map(|id| id.trim().to_ascii_lowercase())
		.filter(|id| !id.is_empty())
		.take(MAX_MODS)
		.collect()
}

fn known_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportKnownIncidents")
		.summary("Known issues for Support home")
		.description(
			"Active incidents with `show_banner` on, outages included. `mods` is the \
			 comma list of Polyfrost mod IDs the client runs. `affects_you` is true \
			 when the incident's project lists one of them; show those tagged \"You \
			 use {project}\". `project` is the project's name, null for an incident \
			 with no project. Outages and incidents that affect the player come first, \
			 then the rest, newest first. An empty list means nothing to show."
		)
		.tag("support")
}

async fn known(
	State(state): State<ApiState>,
	_player: SupportPlayer,
	Query(query): Query<KnownQuery>
) -> SupportResult<Json<Vec<KnownIncident>>> {
	let db = &state.database;
	let mods = mods_of(query.mods.as_deref());
	let incidents = SupportIncidents::find()
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Active))
		.filter(
			Condition::any()
				.add(support_incidents::Column::ShowBanner.eq(true))
				.add(support_incidents::Column::Outage.eq(true))
		)
		.order_by_desc(support_incidents::Column::CreatedAt)
		.all(db)
		.await?;
	let project_ids: Vec<Uuid> = incidents
		.iter()
		.filter_map(|incident| incident.project_id)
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
	let mut items: Vec<KnownIncident> = incidents
		.into_iter()
		.map(|incident| {
			let project = incident.project_id.and_then(|id| projects.get(&id));
			KnownIncident {
				affects_you: project.is_some_and(|project| {
					project
						.mod_ids
						.iter()
						.any(|id| mods.contains(&id.trim().to_ascii_lowercase()))
				}),
				project: project.map(|project| project.name.clone()),
				project_id: incident.project_id,
				id: incident.id,
				title: incident.title,
				public_message: incident.public_message,
				status_url: incident.status_url,
				outage: incident.outage
			}
		})
		.collect();
	items.sort_by_key(|item| !(item.outage || item.affects_you));
	Ok(Json(items))
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/support/incidents/known", get_with(known, known_doc))
}
