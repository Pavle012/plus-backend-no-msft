use entities::{prelude::*, user};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	admin_audit::{Actor, AuditEntry, HighRisk, Via},
	permissions::perm,
	settings::AdminAlerts,
	support::raise_admin_alert
};

pub(crate) const IMPERSONATION: &str = "impersonation";
pub(crate) const ROLE_GIVEN: &str = "role_given";
pub(crate) const ROLE_POWERED: &str = "role_powered";
pub(crate) const API_TOKEN: &str = "api_token";
pub(crate) const SETTINGS: &str = "settings";
pub(crate) const BULK_REVOKE: &str = "bulk_revoke";
pub(crate) const FULL_ACCESS: &str = "full_access";

pub(crate) const POWERFUL: u64 =
	perm::ADMINISTRATOR | perm::MANAGE_ROLES | perm::MANAGE_API_TOKENS;

const IMPERSONATE_ROUTE: &str = "/v1/admin/players/{uuid}/impersonate";
const SETTINGS_ROUTE: &str = "/v1/admin/settings";
const READ_ONLY: &str = "read_only";

#[derive(Debug, Clone)]
pub(crate) struct AlertContext {
	pub actor: Option<Actor>,
	pub via: Via,
	pub client_name: Option<String>
}

pub(crate) fn wide_token(limits: &AdminAlerts, bits: u64) -> bool {
	bits.count_ones() >= limits.token_bit_count || bits & limits.token_bits != 0
}

pub(crate) fn large_revoke(limits: &AdminAlerts, players: usize, grants: usize) -> bool {
	players >= limits.bulk_revoke_players || grants >= limits.bulk_revoke_grants
}

pub(crate) fn by_route(entry: &AuditEntry) -> Option<HighRisk> {
	let body = entry.input.get("body");
	let field = |key: &str| body.and_then(|body| body.get(key)).cloned();
	match (entry.method.as_str(), entry.route.as_str()) {
		("POST", IMPERSONATE_ROUTE) => {
			let player = entry.target.get("uuid").cloned().unwrap_or(Value::Null);
			Some(HighRisk {
				action: IMPERSONATION,
				object: format!("impersonation:{}", player.as_str().unwrap_or_default()),
				details: json!({
					"player": player,
					"mode": field("mode")
						.filter(|mode| !mode.is_null())
						.unwrap_or_else(|| json!(READ_ONLY)),
					"reason": field("reason"),
				})
			})
		}
		("PATCH", SETTINGS_ROUTE) => {
			let keys: Vec<String> = body
				.and_then(Value::as_object)
				.map(|map| map.keys().cloned().collect())
				.unwrap_or_default();
			Some(HighRisk {
				action: SETTINGS,
				object: SETTINGS.to_owned(),
				details: json!({ "keys": keys })
			})
		}
		_ => None
	}
}

pub(crate) async fn raise(
	state: &ApiState,
	context: AlertContext,
	audit_id: i64,
	alert: HighRisk
) {
	let db = &state.database;
	let mut data = match alert.details {
		Value::Object(map) => map,
		_ => Map::new()
	};
	let (actor_user_id, api_token_id) = match context.actor {
		Some(Actor::Player(id)) => (Some(id), None),
		Some(Actor::Token(id)) => (None, Some(id)),
		None => (None, None)
	};
	let actor_name = match actor_user_id {
		Some(id) => User::find_by_id(id)
			.one(db)
			.await
			.ok()
			.flatten()
			.and_then(|player| player.username),
		None => None
	};
	let player_name = match data
		.get("player")
		.and_then(Value::as_str)
		.and_then(|uuid| Uuid::parse_str(uuid).ok())
	{
		Some(uuid) => User::find()
			.filter(user::Column::MinecraftUuid.eq(uuid))
			.one(db)
			.await
			.ok()
			.flatten()
			.and_then(|player| player.username),
		None => None
	};
	let via = match context.via {
		Via::Panel => "panel",
		Via::Mcp => "mcp",
		Via::Api => "api"
	};
	data.insert("action".to_owned(), json!(alert.action));
	data.insert("object".to_owned(), json!(alert.object));
	data.insert("audit_id".to_owned(), json!(audit_id));
	data.insert("actor_user_id".to_owned(), json!(actor_user_id));
	data.insert("api_token_id".to_owned(), json!(api_token_id));
	data.insert("actor_name".to_owned(), json!(actor_name));
	data.insert("player_name".to_owned(), json!(player_name));
	data.insert("via".to_owned(), json!(via));
	data.insert("client_name".to_owned(), json!(context.client_name));
	raise_admin_alert(state, Value::Object(data)).await;
}

pub(crate) fn describe(data: &Value) -> String {
	let text = |key: &str| data.get(key).and_then(Value::as_str);
	let count = |key: &str| data.get(key).and_then(Value::as_u64).unwrap_or_default();
	let who = match text("actor_name") {
		Some(name) => name.to_owned(),
		None if data.get("api_token_id").is_some_and(|id| !id.is_null()) =>
			"An API token".to_owned(),
		None => "Someone".to_owned()
	};
	let player = text("player_name").unwrap_or("a player");
	let role = text("role").unwrap_or("a");
	let what = match text("action") {
		Some(IMPERSONATION) => {
			let mode = match text("mode") {
				Some("full") => " in full mode",
				Some(READ_ONLY) => " in read-only mode",
				_ => ""
			};
			match text("reason") {
				Some(reason) => format!("{who} signed in as {player}{mode}. Reason: {reason}"),
				None => format!("{who} signed in as {player}{mode}.")
			}
		}
		Some(ROLE_GIVEN) => format!("{who} gave {player} the {role} role."),
		Some(ROLE_POWERED) => {
			let members = count("members");
			let noun = if members == 1 { "member" } else { "members" };
			format!(
				"{who} gave the {role} role admin-level permissions. It has {members} {noun}."
			)
		}
		Some(API_TOKEN) => match text("label") {
			Some(label) => format!("{who} created an API token with wide permissions: {label}."),
			None => format!("{who} created an API token with wide permissions.")
		},
		Some(SETTINGS) => format!("{who} changed server settings."),
		Some(BULK_REVOKE) => format!(
			"{who} removed {} cosmetics from {} players.",
			count("grants"),
			count("players")
		),
		Some(FULL_ACCESS) => match text("client") {
			Some(client) => format!("{who} gave {client} full access again."),
			None => format!("{who} gave an MCP client full access again.")
		},
		_ => format!("{who} made a change that needs a look.")
	};
	match (text("via"), text("client_name")) {
		(Some("mcp"), Some(client)) => format!("{what} Sent through {client}."),
		(Some("mcp"), None) => format!("{what} Sent through an MCP client."),
		_ => what
	}
}
