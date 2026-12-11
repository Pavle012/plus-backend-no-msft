use std::collections::HashMap;

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Query, State},
	http::StatusCode,
	response::{IntoResponse, Response}
};
use chrono::{DateTime, FixedOffset};
use entities::{
	admin_audit_events, api_token, prelude::*, sea_orm_active_enums::AuditVia, user
};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::{Require, perm}
	},
	utils::pagination::{Cursor, CursorPage, CursorQuery, Page, split_page}
};

const TOKEN_PREFIX: &str = "token:";

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum AuditError {
	#[error("`actor` must be a player UUID or token:<id>")]
	InvalidActor,
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr)
}

impl IntoResponse for AuditError {
	fn into_response(self) -> Response {
		crate::api::admin_error_response(
			match self {
				Self::InvalidActor => StatusCode::BAD_REQUEST,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR
			},
			self
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AuditFilter {
	actor: Option<String>,
	via: Option<AuditVia>,
	route: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AuditEvent {
	id: i64,
	actor_uuid: Option<Uuid>,
	actor_username: Option<String>,
	api_token_id: Option<i32>,
	api_token_label: Option<String>,
	via: AuditVia,
	client_name: Option<String>,
	client_version: Option<String>,
	tool: Option<String>,
	method: String,
	route: String,
	target: Value,
	input: Value,
	status: u16,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, PartialEq, Eq)]
enum ActorFilter {
	Player(Uuid),
	Token(i32)
}

fn parse_actor(raw: &str) -> Result<ActorFilter, AuditError> {
	match raw.strip_prefix(TOKEN_PREFIX) {
		Some(id) => id
			.parse()
			.map(ActorFilter::Token)
			.map_err(|_| AuditError::InvalidActor),
		None => Uuid::parse_str(raw)
			.map(ActorFilter::Player)
			.map_err(|_| AuditError::InvalidActor)
	}
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listAuditEvents")
		.summary("List audit events")
		.description(
			"Lists staff writes to permission-gated routes, newest first: who made \
			 them (a dashboard player or an API token), whether they came from the \
			 panel, MCP or a direct API call, the route and its path IDs, the input \
			 with secrets, file bytes and message text left out, and the response \
			 status. Filter by `actor` (a player UUID, or `token:<id>`), `via` \
			 (`panel`, `mcp` or `api`) and `route` (the exact route template, such \
			 as `/v1/admin/settings`). Pass the returned `cursor` back for the next \
			 page. Requires `ADMINISTRATOR`."
		)
		.tag("audit")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/admin/audit", get_with(self::list, self::list_doc))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::ADMINISTRATOR }>,
	Query(query): Query<CursorQuery>,
	Query(filter): Query<AuditFilter>
) -> Result<Json<CursorPage<AuditEvent>>, AuditError> {
	let page = Page::from(query);
	let mut select = AdminAuditEvents::find();

	if let Some(raw) = filter.actor.as_deref().map(str::trim).filter(|raw| !raw.is_empty()) {
		match parse_actor(raw)? {
			ActorFilter::Token(id) => {
				select = select.filter(admin_audit_events::Column::ApiTokenId.eq(id));
			}
			ActorFilter::Player(uuid) => {
				let Some(player) = User::find()
					.filter(user::Column::MinecraftUuid.eq(uuid))
					.one(&state.database)
					.await?
				else {
					return Ok(Json(CursorPage {
						items: Vec::new(),
						cursor: None
					}));
				};
				select = select.filter(admin_audit_events::Column::ActorUserId.eq(player.id));
			}
		}
	}
	if let Some(via) = filter.via {
		select = select.filter(admin_audit_events::Column::Via.eq(via));
	}
	if let Some(route) = filter.route.as_deref().map(str::trim).filter(|route| !route.is_empty()) {
		select = select.filter(admin_audit_events::Column::Route.eq(route));
	}
	if let Some(cursor) = page.cursor {
		select = select.filter(admin_audit_events::Column::Id.lt(cursor.rank));
	}

	let rows = select
		.order_by_desc(admin_audit_events::Column::Id)
		.limit(page.fetch_limit())
		.all(&state.database)
		.await?;
	let (rows, cursor) = split_page(rows, page, |row| Cursor { rank: row.id, id: 0 });

	let players: HashMap<i32, user::Model> = User::find()
		.filter(user::Column::Id.is_in(rows.iter().filter_map(|row| row.actor_user_id)))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|player| (player.id, player))
		.collect();
	let tokens: HashMap<i32, String> = ApiToken::find()
		.filter(api_token::Column::Id.is_in(rows.iter().filter_map(|row| row.api_token_id)))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|token| (token.id, token.label))
		.collect();

	let items = rows
		.into_iter()
		.map(|row| {
			let player = row.actor_user_id.and_then(|id| players.get(&id));
			AuditEvent {
				id: row.id,
				actor_uuid: player.map(|player| player.minecraft_uuid),
				actor_username: player.and_then(|player| player.username.clone()),
				api_token_id: row.api_token_id,
				api_token_label: row.api_token_id.and_then(|id| tokens.get(&id).cloned()),
				via: row.via,
				client_name: row.client_name,
				client_version: row.client_version,
				tool: row.tool,
				method: row.method,
				route: row.route,
				target: row.target,
				input: row.input,
				status: u16::try_from(row.status).unwrap_or_default(),
				created_at: row.created_at
			}
		})
		.collect();

	Ok(Json(CursorPage { items, cursor }))
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{ActorFilter, parse_actor};

	#[test]
	fn actors_are_player_uuids_or_token_ids() {
		let uuid = Uuid::new_v4();
		assert_eq!(parse_actor(&uuid.to_string()).ok(), Some(ActorFilter::Player(uuid)));
		assert_eq!(parse_actor("token:12").ok(), Some(ActorFilter::Token(12)));
		assert!(parse_actor("token:").is_err());
		assert!(parse_actor("Notch").is_err());
	}
}
