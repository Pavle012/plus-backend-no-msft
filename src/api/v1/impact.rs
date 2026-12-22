use aide::{
	OperationIo,
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::State,
	http::StatusCode,
	response::{IntoResponse, Response}
};
use entities::prelude::Subscription;
use schemars::JsonSchema;
use sea_orm::{
	ConnectionTrait,
	DatabaseConnection,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryResult,
	Statement,
	Value as DbValue
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		admin_alerts,
		permissions::{Caller, Require, has, perm}
	},
	store::{pricing::normalise_code, subscriptions::will_renew}
};

const CHAT: u64 = perm::USE_SPECIAL_CHAT | perm::ACT_AS_DELEGATE;

#[derive(Debug, Clone, Copy)]
enum Gate {
	All(u64),
	Any(u64)
}

impl Gate {
	fn passes(self, bits: u64) -> bool {
		match self {
			Self::All(required) => has(bits, required),
			Self::Any(any) => has(bits, perm::ADMINISTRATOR) || bits & any != 0
		}
	}
}

const CHECKS: &[(&str, Gate)] = &[
	("deleteCosmetic", Gate::All(perm::MANAGE_COSMETICS)),
	("updateCosmetic", Gate::All(perm::MANAGE_COSMETICS)),
	("deleteCosmeticSet", Gate::All(perm::MANAGE_COSMETICS)),
	("deleteBundle", Gate::All(perm::MANAGE_COSMETICS)),
	("deleteCollection", Gate::All(perm::MANAGE_COSMETICS)),
	("revokeAdminGrant", Gate::All(perm::MANAGE_PLAYERS)),
	("revokeAdminGrantBulk", Gate::All(perm::MANAGE_PLAYERS)),
	(
		"adminRemovePlayerFromGroup",
		Gate::All(perm::MANAGE_PLAYERS)
	),
	("adminRemovePlayerFriend", Gate::All(perm::MANAGE_PLAYERS)),
	("adminRemovePlayerBlock", Gate::All(perm::MANAGE_PLAYERS)),
	("adminCancelFriendRequest", Gate::All(perm::MANAGE_PLAYERS)),
	("adminUnlinkPlayerAccount", Gate::All(perm::MANAGE_PLAYERS)),
	("deleteEvent", Gate::All(perm::MANAGE_EVENTS)),
	("deleteGiftCode", Gate::All(perm::MANAGE_EVENTS)),
	("revokeGiftCode", Gate::All(perm::MANAGE_EVENTS)),
	("bulkGiftCodes", Gate::All(perm::MANAGE_EVENTS)),
	("deleteGiftCodeGroup", Gate::All(perm::MANAGE_EVENTS)),
	("unlistProduct", Gate::All(perm::MANAGE_STORE)),
	("deleteDiscount", Gate::All(perm::MANAGE_DISCOUNTS)),
	("deleteReferral", Gate::All(perm::MANAGE_REFERRALS)),
	(
		"adminCancelSubscription",
		Gate::Any(perm::MANAGE_STORE | perm::MANAGE_PLAYERS)
	),
	("deleteTrackedLink", Gate::All(perm::MANAGE_LINKS)),
	("deleteAnalyticsNote", Gate::All(perm::VIEW_ANALYTICS)),
	("deleteAnalyticsNoteTag", Gate::All(perm::VIEW_ANALYTICS)),
	("deleteRole", Gate::All(perm::MANAGE_ROLES)),
	("assignRole", Gate::All(perm::MANAGE_ROLES)),
	("unassignRole", Gate::All(perm::MANAGE_ROLES)),
	("revokeApiToken", Gate::All(perm::MANAGE_API_TOKENS)),
	("deleteGroupMessage", Gate::Any(CHAT)),
	("removeGroupMember", Gate::Any(CHAT)),
	("claimSpecialChatGroup", Gate::Any(CHAT)),
	("removeFriend", Gate::Any(CHAT)),
	("blockPlayer", Gate::Any(CHAT))
];

const PERMISSION_NAMES: &[(u64, &str)] = &[
	(perm::ADMINISTRATOR, "Administrator"),
	(perm::MANAGE_ROLES, "Manage roles"),
	(perm::VIEW_ANALYTICS, "View analytics"),
	(perm::MANAGE_COSMETICS, "Manage cosmetics"),
	(perm::MANAGE_STORE, "Manage store"),
	(perm::MANAGE_PLAYERS, "Manage players"),
	(perm::MANAGE_LINKS, "Manage links"),
	(perm::VIEW_PLAYERS, "View players"),
	(perm::MANAGE_API_TOKENS, "Manage API tokens"),
	(perm::USE_SPECIAL_CHAT, "Use Special Chat"),
	(perm::VIEW_REVENUE, "View revenue"),
	(perm::VIEW_ORDERS, "View orders"),
	(perm::MANAGE_DISCOUNTS, "Manage discounts"),
	(perm::MANAGE_REFERRALS, "Manage referrals"),
	(perm::MANAGE_EVENTS, "Manage events"),
	(perm::ACT_AS_DELEGATE, "Act as delegate"),
	(perm::EQUIP_ANY_COSMETIC, "Equip any cosmetic"),
	(perm::VIEW_SUPPORT, "View support"),
	(perm::MANAGE_SUPPORT, "Manage support"),
	(perm::MANAGE_SUPPORT_RULES, "Manage support rules"),
	(perm::ASSIGN_SUPPORT, "Assign support"),
	(perm::SUPPORT_DEV, "Support developer"),
	(perm::SUPPORT_AGENT, "Support agent"),
	(perm::MODERATE_CHAT, "Moderate chat"),
	(perm::VIEW_REPORTS, "View reports"),
	(perm::VIEW_ISSUES, "View issues"),
	(perm::MANAGE_ISSUES, "Manage issues")
];

const EXPANDED: &str = "SELECT c.id FROM cosmetic c WHERE c.id = ANY($2) OR c.group_id \
                        IN (SELECT group_id FROM cosmetic WHERE id = ANY($2) AND \
                        group_id IS NOT NULL)";

#[derive(thiserror::Error, Debug, OperationIo)]
pub(in crate::api) enum ImpactError {
	#[error("There's no confirm check for {0}")]
	Unknown(String),
	#[error("Authenticated player does not have permission")]
	PlayerDenied,
	#[error("API token does not have permission")]
	TokenDenied,
	#[error("{0} is missing or invalid")]
	BadInput(&'static str),
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr)
}

impl IntoResponse for ImpactError {
	fn into_response(self) -> Response {
		crate::api::admin_error_response(
			match self {
				Self::Unknown(_) | Self::BadInput(_) => StatusCode::BAD_REQUEST,
				Self::PlayerDenied | Self::TokenDenied => StatusCode::FORBIDDEN,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR
			},
			self
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ImpactRequest {
	operation_id: String,
	#[serde(default)]
	input: Map<String, Value>
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub(in crate::api) struct Impact {
	pub(in crate::api) operation_id: String,
	pub(in crate::api) prompt: Option<String>,
	pub(in crate::api) counts: Map<String, Value>
}

fn impact_doc(op: TransformOperation) -> TransformOperation {
	op.id("getImpact")
		.summary("What a confirm action would change")
		.description(
			"Counts what a destructive or bulk action would touch before anyone \
			 confirms it: owners who lose a cosmetic, players and items a bulk revoke \
			 touches, discoveries a set delete wipes, claims and redemptions on an \
			 event or gift code, uses of a discount or creator code, members of a role \
			 and the permissions they lose, and a subscription's plan and renewal date. \
			 A bulk revoke also counts grants per cosmetic (`per_cosmetic`) and says \
			 whether it will alert admins (`alerts_admins`); a role delete counts, per \
			 permission, how many members lose it and how many keep it from another \
			 role (`per_permission`). \
			 `operation_id` is the action's operation ID (or its MCP tool name) and \
			 `input` is the action's input as its MCP tool takes it: path parameters by \
			 name and the request body under `body`. `prompt` is the confirm question \
			 with the numbers filled in, or null when there's nothing to count. The \
			 numbers are what was true when asked. Needs the permission of the action \
			 asked about."
		)
		.tag("audit")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/admin/impact", post_with(self::impact, self::impact_doc))
}

#[tracing::instrument(level = "debug", skip(state, auth))]
async fn impact(
	State(state): State<ApiState>,
	auth: Require<0>,
	Json(request): Json<ImpactRequest>
) -> Result<Json<Impact>, ImpactError> {
	let Require(caller, bits) = auth;
	let (op, gate) = check(&request.operation_id)
		.ok_or_else(|| ImpactError::Unknown(request.operation_id.clone()))?;
	if !gate.passes(bits) {
		return Err(match caller {
			Caller::Player(_) => ImpactError::PlayerDenied,
			Caller::Key { .. } => ImpactError::TokenDenied
		});
	}
	let mut impact = assess(&state.database, op, &request.input).await?;
	if op == "revokeAdminGrantBulk" {
		let count = |key: &str| {
			impact
				.counts
				.get(key)
				.and_then(Value::as_u64)
				.and_then(|count| usize::try_from(count).ok())
				.unwrap_or_default()
		};
		let alerts = admin_alerts::large_revoke(
			&state.settings.get().admin.alerts,
			count("players"),
			count("items")
		);
		impact.counts.insert("alerts_admins".to_owned(), json!(alerts));
	}
	Ok(Json(impact))
}

fn check(given: &str) -> Option<(&'static str, Gate)> {
	CHECKS
		.iter()
		.find(|(op, _)| *op == given || snake(op) == given)
		.copied()
}

fn snake(op: &str) -> String {
	let mut name = String::with_capacity(op.len() + 8);
	for character in op.chars() {
		if character.is_ascii_uppercase() {
			name.push('_');
		}
		name.push(character.to_ascii_lowercase());
	}
	name
}

pub(in crate::api) async fn assess(
	db: &DatabaseConnection,
	op: &str,
	input: &Map<String, Value>
) -> Result<Impact, ImpactError> {
	let body = input.get("body").unwrap_or(&Value::Null);
	let found = match op {
		"deleteCosmetic" => delete_cosmetic(db, body).await?,
		"updateCosmetic" => disable_cosmetic(db, body).await?,
		"deleteCosmeticSet" => delete_set(db, body).await?,
		"deleteBundle" => delete_bundle(db, body).await?,
		"deleteCollection" => delete_collection(db, input).await?,
		"revokeAdminGrant" => revoke_grant(db, body).await?,
		"revokeAdminGrantBulk" => revoke_bulk(db, body).await?,
		"deleteEvent" => delete_event(db, input).await?,
		"deleteGiftCode" => delete_gift_code(db, input).await?,
		"revokeGiftCode" => revoke_gift_code(db, input, body).await?,
		"bulkGiftCodes" => bulk_gift_codes(db, body).await?,
		"deleteGiftCodeGroup" => delete_gift_code_group(db, input).await?,
		"unlistProduct" => unlist_product(db, input).await?,
		"deleteDiscount" => delete_discount(db, input).await?,
		"deleteReferral" => delete_referral(db, input).await?,
		"adminCancelSubscription" => cancel_subscription(db, input, body).await?,
		"deleteRole" => delete_role(db, input).await?,
		"assignRole" => change_role(db, input, true).await?,
		"unassignRole" => change_role(db, input, false).await?,
		_ => None
	};
	let (prompt, counts) = found.map_or((None, Map::new()), |(prompt, counts)| {
		(Some(prompt), counts)
	});
	Ok(Impact {
		operation_id: op.to_owned(),
		prompt,
		counts
	})
}

type Found = Option<(String, Map<String, Value>)>;

fn found(prompt: String, counts: Value) -> Found {
	match counts {
		Value::Object(counts) => Some((prompt, counts)),
		_ => Some((prompt, Map::new()))
	}
}

fn int(value: &Value, key: &'static str) -> Result<i32, ImpactError> {
	let field = value.get(key).ok_or(ImpactError::BadInput(key))?;
	field
		.as_i64()
		.or_else(|| field.as_str().and_then(|text| text.trim().parse().ok()))
		.and_then(|number| i32::try_from(number).ok())
		.ok_or(ImpactError::BadInput(key))
}

fn text<'a>(value: &'a Value, key: &'static str) -> Result<&'a str, ImpactError> {
	value
		.get(key)
		.and_then(Value::as_str)
		.ok_or(ImpactError::BadInput(key))
}

fn uuid(value: &Value, key: &'static str) -> Result<Uuid, ImpactError> {
	text(value, key)
		.ok()
		.and_then(|raw| Uuid::parse_str(raw).ok())
		.ok_or(ImpactError::BadInput(key))
}

fn ints(value: &Value, key: &'static str) -> Result<Vec<i32>, ImpactError> {
	value
		.get(key)
		.and_then(Value::as_array)
		.ok_or(ImpactError::BadInput(key))?
		.iter()
		.map(|item| {
			item.as_i64()
				.and_then(|number| i32::try_from(number).ok())
				.ok_or(ImpactError::BadInput(key))
		})
		.collect()
}

fn uuids(value: &Value, key: &'static str) -> Result<Vec<Uuid>, ImpactError> {
	value
		.get(key)
		.and_then(Value::as_array)
		.ok_or(ImpactError::BadInput(key))?
		.iter()
		.map(|item| {
			item.as_str()
				.and_then(|raw| Uuid::parse_str(raw).ok())
				.ok_or(ImpactError::BadInput(key))
		})
		.collect()
}

fn flag(value: &Value, key: &str) -> bool {
	value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn object(input: &Map<String, Value>) -> Value { Value::Object(input.clone()) }

fn plural(count: i64, one: &str, many: &str) -> String {
	if count == 1 {
		format!("1 {one}")
	} else {
		format!("{count} {many}")
	}
}

fn players(count: i64) -> String { plural(count, "player", "players") }

async fn row(
	db: &DatabaseConnection,
	sql: &str,
	values: Vec<DbValue>
) -> Result<Option<QueryResult>, DbErr> {
	db.query_one(Statement::from_sql_and_values(
		DbBackend::Postgres,
		sql,
		values
	))
	.await
}

async fn count(
	db: &DatabaseConnection,
	sql: &str,
	values: Vec<DbValue>
) -> Result<i64, DbErr> {
	Ok(match row(db, sql, values).await? {
		Some(row) => row.try_get_by_index::<Option<i64>>(0)?.unwrap_or(0),
		None => 0
	})
}

async fn two(
	db: &DatabaseConnection,
	sql: &str,
	values: Vec<DbValue>
) -> Result<(i64, i64), DbErr> {
	Ok(match row(db, sql, values).await? {
		Some(row) => (
			row.try_get_by_index::<Option<i64>>(0)?.unwrap_or(0),
			row.try_get_by_index::<Option<i64>>(1)?.unwrap_or(0)
		),
		None => (0, 0)
	})
}

async fn owners(
	db: &DatabaseConnection,
	cosmetic_id: i32,
	group: bool
) -> Result<i64, DbErr> {
	count(
		db,
		"SELECT COUNT(DISTINCT o.player_id) FROM player_owned_cosmetic o JOIN cosmetic \
		 c ON c.id = o.cosmetic_id WHERE c.id = $1 OR ($2 AND c.group_id = (SELECT \
		 group_id FROM cosmetic WHERE id = $1))",
		vec![cosmetic_id.into(), group.into()]
	)
	.await
}

async fn delete_cosmetic(
	db: &DatabaseConnection,
	body: &Value
) -> Result<Found, ImpactError> {
	let id = int(body, "cosmetic_id")?;
	let permanent = flag(body, "permanent");
	let whole_group = flag(body, "whole_group");
	let owners = owners(db, id, whole_group || !permanent).await?;
	let prompt = if permanent {
		format!(
			"Delete this cosmetic for good? {} who own it lose it, and it can't be \
			 undone.",
			players(owners)
		)
	} else {
		format!(
			"Disable this cosmetic? It leaves the store and the client. {} who own it \
			 keep it.",
			players(owners)
		)
	};
	Ok(found(
		prompt,
		json!({ "owners": owners, "permanent": permanent })
	))
}

async fn disable_cosmetic(
	db: &DatabaseConnection,
	body: &Value
) -> Result<Found, ImpactError> {
	if body.get("enabled") != Some(&Value::Bool(false)) {
		return Ok(None);
	}
	let owners = owners(db, int(body, "cosmetic_id")?, true).await?;
	Ok(found(
		format!(
			"Disable this cosmetic? It leaves the store and the client. {} who own it \
			 keep it.",
			players(owners)
		),
		json!({ "owners": owners })
	))
}

async fn delete_set(db: &DatabaseConnection, body: &Value) -> Result<Found, ImpactError> {
	let discoveries = count(
		db,
		"SELECT COUNT(*) FROM player_set_discovery WHERE set_id = $1",
		vec![int(body, "id")?.into()]
	)
	.await?;
	Ok(found(
		format!(
			"Delete this set? This also wipes the discovery of it for {}.",
			players(discoveries)
		),
		json!({ "discoveries": discoveries })
	))
}

async fn delete_bundle(
	db: &DatabaseConnection,
	body: &Value
) -> Result<Found, ImpactError> {
	let (buyers, cosmetics) = two(
		db,
		"SELECT (SELECT COUNT(DISTINCT COALESCE(l.recipient_id, t.player_id)) FROM \
		 transaction_line l JOIN \"transaction\" t ON t.id = l.transaction_id WHERE \
		 l.bundle_id = $1 AND l.status = 'completed' AND l.returned_at IS NULL), (SELECT \
		 COUNT(DISTINCT c.group_id) + COUNT(DISTINCT c.id) FILTER (WHERE c.group_id IS \
		 NULL) FROM bundles_cosmetics b JOIN cosmetic c ON c.id = b.cosmetic_id WHERE \
		 b.bundle_id = $1)",
		vec![int(body, "bundle_id")?.into()]
	)
	.await?;
	Ok(found(
		format!(
			"Delete this bundle? Nobody can buy it after this. {} bought it and keep \
			 its {}.",
			players(buyers),
			plural(cosmetics, "cosmetic", "cosmetics")
		),
		json!({ "buyers": buyers, "cosmetics": cosmetics })
	))
}

async fn delete_collection(
	db: &DatabaseConnection,
	input: &Map<String, Value>
) -> Result<Found, ImpactError> {
	let products = count(
		db,
		"SELECT (SELECT COUNT(DISTINCT group_id) + COUNT(*) FILTER (WHERE group_id IS \
		 NULL) FROM cosmetic WHERE collection = $1) + (SELECT COUNT(*) FROM bundles WHERE \
		 collection = $1)",
		vec![int(&object(input), "id")?.into()]
	)
	.await?;
	Ok(found(
		format!(
			"Delete this collection? Its {} stay, just outside any collection.",
			plural(products, "product", "products")
		),
		json!({ "products": products })
	))
}

async fn revoke_grant(
	db: &DatabaseConnection,
	body: &Value
) -> Result<Found, ImpactError> {
	let items = count(
		db,
		&format!(
			"SELECT COUNT(*) FROM player_owned_cosmetic o JOIN \"user\" u ON u.id = \
			 o.player_id WHERE u.minecraft_uuid = $1 AND o.cosmetic_id IN ({EXPANDED})"
		),
		vec![
			uuid(body, "player")?.into(),
			vec![int(body, "cosmetic_id")?].into(),
		]
	)
	.await?;
	let prompt = if items == 0 {
		"Revoke this cosmetic? They don't own it, so nothing changes.".to_owned()
	} else {
		format!(
			"Revoke this cosmetic? They lose {}, paid ones included.",
			plural(items, "item", "items")
		)
	};
	Ok(found(prompt, json!({ "items": items })))
}

async fn revoke_bulk(
	db: &DatabaseConnection,
	body: &Value
) -> Result<Found, ImpactError> {
	let listed = uuids(body, "players")?;
	let cosmetic_ids = ints(body, "cosmetic_ids")?;
	let cosmetics = i64::try_from(cosmetic_ids.len()).unwrap_or(i64::MAX);
	let listed_count = i64::try_from(listed.len()).unwrap_or(i64::MAX);
	let (owners, items) = two(
		db,
		&format!(
			"SELECT COUNT(DISTINCT o.player_id), COUNT(*) FROM player_owned_cosmetic o \
			 JOIN \"user\" u ON u.id = o.player_id WHERE u.minecraft_uuid = ANY($1) AND \
			 o.cosmetic_id IN ({EXPANDED})"
		),
		vec![listed.clone().into(), cosmetic_ids.clone().into()]
	)
	.await?;
	let per_cosmetic: Vec<Value> = CosmeticGrants::find_by_statement(
		Statement::from_sql_and_values(
			DbBackend::Postgres,
			"SELECT l.id, COALESCE(g.name, c.name) AS name, COUNT(o.player_id)::bigint AS \
			 grants FROM (SELECT DISTINCT unnest($2::int4[]) AS id) l JOIN cosmetic c ON \
			 c.id = l.id LEFT JOIN cosmetic_group g ON g.id = c.group_id LEFT JOIN cosmetic \
			 e ON e.id = c.id OR (c.group_id IS NOT NULL AND e.group_id = c.group_id) LEFT \
			 JOIN player_owned_cosmetic o ON o.cosmetic_id = e.id AND o.player_id IN \
			 (SELECT id FROM \"user\" WHERE minecraft_uuid = ANY($1)) GROUP BY l.id, g.name, \
			 c.name ORDER BY l.id",
			[listed.into(), cosmetic_ids.into()]
		)
	)
	.all(db)
	.await?
	.into_iter()
	.map(|row| json!({ "id": row.id, "name": row.name, "grants": row.grants }))
	.collect();
	Ok(found(
		format!(
			"Remove {} from {}? That takes {} away in all.",
			plural(cosmetics, "cosmetic", "cosmetics"),
			players(owners),
			plural(items, "item", "items")
		),
		json!({
			"cosmetics": cosmetics,
			"players_listed": listed_count,
			"players": owners,
			"items": items,
			"per_cosmetic": per_cosmetic
		})
	))
}

async fn delete_event(
	db: &DatabaseConnection,
	input: &Map<String, Value>
) -> Result<Found, ImpactError> {
	let (claimers, claims) = two(
		db,
		"SELECT COUNT(DISTINCT user_id), COUNT(*) FROM event_claim WHERE event_id = $1",
		vec![int(&object(input), "id")?.into()]
	)
	.await?;
	Ok(found(
		format!("Delete this event? {} claimed it.", players(claimers)),
		json!({ "claims": claims, "players": claimers })
	))
}

async fn delete_gift_code(
	db: &DatabaseConnection,
	input: &Map<String, Value>
) -> Result<Found, ImpactError> {
	let (redeemers, redemptions) = two(
		db,
		"SELECT COUNT(DISTINCT user_id), COUNT(*) FROM gift_code_redemption WHERE \
		 gift_code_id = $1 AND revoked_at IS NULL",
		vec![int(&object(input), "id")?.into()]
	)
	.await?;
	Ok(found(
		format!(
			"Delete this gift code? {} redeemed it and keep what they got.",
			players(redeemers)
		),
		json!({ "players": redeemers, "redemptions": redemptions })
	))
}

async fn revoke_gift_code(
	db: &DatabaseConnection,
	input: &Map<String, Value>,
	body: &Value
) -> Result<Found, ImpactError> {
	let id = int(&object(input), "id")?;
	let (redeemers, redemptions) =
		match body.get("players").filter(|players| !players.is_null()) {
			Some(_) =>
				two(
					db,
					"SELECT COUNT(DISTINCT r.user_id), COUNT(*) FROM gift_code_redemption r \
					 JOIN \"user\" u ON u.id = r.user_id WHERE r.gift_code_id = $1 AND \
					 r.revoked_at IS NULL AND u.minecraft_uuid = ANY($2)",
					vec![id.into(), uuids(body, "players")?.into()]
				)
				.await?,
			None =>
				two(
					db,
					"SELECT COUNT(DISTINCT user_id), COUNT(*) FROM gift_code_redemption \
					 WHERE gift_code_id = $1 AND revoked_at IS NULL",
					vec![id.into()]
				)
				.await?,
		};
	Ok(found(
		format!(
			"Revoke {} of this gift code from {}? They lose what it gave them, \
			 except anything they also got another way. External rewards stay.",
			plural(redemptions, "redemption", "redemptions"),
			players(redeemers)
		),
		json!({ "players": redeemers, "redemptions": redemptions })
	))
}

async fn bulk_gift_codes(
	db: &DatabaseConnection,
	body: &Value
) -> Result<Found, ImpactError> {
	let action = text(body, "action")?;
	if !matches!(action, "delete" | "revoke") {
		return Ok(None);
	}
	let ids = ints(body, "ids")?;
	let codes = i64::try_from(ids.len()).unwrap_or(i64::MAX);
	let (redeemers, redemptions) = two(
		db,
		"SELECT COUNT(DISTINCT user_id), COUNT(*) FROM gift_code_redemption WHERE \
		 gift_code_id = ANY($1) AND revoked_at IS NULL",
		vec![ids.into()]
	)
	.await?;
	let codes_text = plural(codes, "gift code", "gift codes");
	let prompt = if action == "revoke" {
		format!(
			"Revoke {} of these {codes_text} from {}? They lose what the codes gave \
			 them, except anything they also got another way. External rewards stay.",
			plural(redemptions, "redemption", "redemptions"),
			players(redeemers)
		)
	} else {
		format!(
			"Delete these {codes_text}? {} redeemed them and keep what they got.",
			players(redeemers)
		)
	};
	Ok(found(
		prompt,
		json!({ "codes": codes, "players": redeemers, "redemptions": redemptions })
	))
}

async fn delete_gift_code_group(
	db: &DatabaseConnection,
	input: &Map<String, Value>
) -> Result<Found, ImpactError> {
	let row = row(
		db,
		"SELECT (SELECT COUNT(*) FROM gift_code WHERE group_id = $1), (SELECT \
		 COUNT(DISTINCT user_id) FROM gift_code_redemption WHERE group_id = $1 AND \
		 revoked_at IS NULL), (SELECT COUNT(*) FROM gift_code_redemption WHERE group_id \
		 = $1 AND revoked_at IS NULL)",
		vec![int(&object(input), "id")?.into()]
	)
	.await?;
	let column = |index| -> Result<i64, DbErr> {
		Ok(match &row {
			Some(row) => row.try_get_by_index::<Option<i64>>(index)?.unwrap_or(0),
			None => 0
		})
	};
	let (codes, redeemers, redemptions) = (column(0)?, column(1)?, column(2)?);
	Ok(found(
		format!(
			"Delete this gift code group and its {}? {} redeemed one and keep what they \
			 got.",
			plural(codes, "code", "codes"),
			players(redeemers)
		),
		json!({ "codes": codes, "players": redeemers, "redemptions": redemptions })
	))
}

async fn unlist_product(
	db: &DatabaseConnection,
	input: &Map<String, Value>
) -> Result<Found, ImpactError> {
	let input = object(input);
	if text(&input, "kind")? != "bundles" {
		return Ok(None);
	}
	let subscriptions = count(
		db,
		"SELECT COUNT(*) FROM subscription WHERE bundle_id = $1 AND status NOT IN \
		 ('canceled', 'expired') AND (current_period_end IS NULL OR current_period_end > \
		 now())",
		vec![int(&input, "id")?.into()]
	)
	.await?;
	Ok(found(
		format!(
			"Unlist this product from the store? Its PayNow product is deleted. It has \
			 {}.",
			plural(subscriptions, "active subscription", "active subscriptions")
		),
		json!({ "active_subscriptions": subscriptions })
	))
}

async fn delete_discount(
	db: &DatabaseConnection,
	input: &Map<String, Value>
) -> Result<Found, ImpactError> {
	let (uses, codes) = two(
		db,
		"SELECT (SELECT COUNT(*) FROM discount_redemption WHERE discount_id = $1), \
		 (SELECT COUNT(*) FROM referral WHERE discount_id = $1)",
		vec![int(&object(input), "id")?.into()]
	)
	.await?;
	let mut prompt = format!(
		"Delete this discount? It was used {}.",
		plural(uses, "time", "times")
	);
	if codes > 0 {
		prompt.push_str(&format!(
			" {} point at it.",
			plural(codes, "creator code", "creator codes")
		));
	}
	Ok(found(
		prompt,
		json!({ "uses": uses, "creator_codes": codes })
	))
}

async fn delete_referral(
	db: &DatabaseConnection,
	input: &Map<String, Value>
) -> Result<Found, ImpactError> {
	let orders = count(
		db,
		"SELECT COUNT(*) FROM \"transaction\" WHERE referral_code = $1",
		vec![normalise_code(text(&object(input), "code")?).into()]
	)
	.await?;
	Ok(found(
		format!(
			"Delete this creator code? It's on {}. Its tracked links stop crediting it.",
			plural(orders, "order", "orders")
		),
		json!({ "orders": orders })
	))
}

async fn cancel_subscription(
	db: &DatabaseConnection,
	input: &Map<String, Value>,
	body: &Value
) -> Result<Found, ImpactError> {
	let Some(subscription) = Subscription::find_by_id(int(&object(input), "id")?)
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let bundle = match subscription.bundle_id {
		Some(id) => row(db, "SELECT name FROM bundles WHERE id = $1", vec![id.into()])
			.await?
			.map(|row| row.try_get_by_index::<String>(0))
			.transpose()?,
		None => None
	};
	let plan = bundle.unwrap_or_else(|| subscription.product_id.clone());
	let at_period_end = flag(body, "at_period_end");
	let renews = will_renew(&subscription);
	let staff_grant = subscription.provider_subscription_id.is_none();
	let date = subscription
		.current_period_end
		.map(|end| end.format("%b %-d, %Y").to_string());
	let prompt = match (at_period_end, renews, &date) {
		(false, _, _) if staff_grant => format!(
			"End {plan} now? Staff granted it, so what it gave is taken back."
		),
		(true, true, Some(date)) =>
			format!("Cancel {plan}? It stops renewing and ends on {date}."),
		(true, true, None) => format!("Cancel {plan}? It stops renewing."),
		(true, false, Some(date)) =>
			format!("Cancel {plan}? It doesn't renew and ends on {date}."),
		(true, false, None) => format!("Cancel {plan}? It doesn't renew."),
		(false, true, Some(date)) =>
			format!("Cancel {plan} now? It was set to renew on {date}."),
		(false, false, Some(date)) =>
			format!("Cancel {plan} now? It was set to end on {date}."),
		(false, _, None) => format!("Cancel {plan} now?")
	};
	Ok(found(
		prompt,
		json!({
			"plan": plan,
			"status": subscription.status,
			"renews": renews,
			"renews_at": subscription.current_period_end.filter(|_| renews),
			"ends_at": subscription.current_period_end.filter(|_| !renews),
			"at_period_end": at_period_end
		})
	))
}

fn permission_names(bits: u64) -> Vec<&'static str> {
	PERMISSION_NAMES
		.iter()
		.filter(|(bit, _)| bits & bit != 0)
		.map(|(_, name)| *name)
		.collect()
}

fn listed(names: &[&str]) -> String {
	match names {
		[] => "no permissions".to_owned(),
		[one] => (*one).to_owned(),
		[rest @ .., last] => format!("{} and {last}", rest.join(", "))
	}
}

#[derive(Debug, FromQueryResult)]
struct Member {
	others: i64
}

#[derive(Debug, FromQueryResult)]
struct CosmeticGrants {
	id: i32,
	name: Option<String>,
	grants: i64
}

fn role_bits(raw: i64) -> u64 { u64::from_ne_bytes(raw.to_ne_bytes()) }

async fn role_permissions(
	db: &DatabaseConnection,
	id: i32
) -> Result<Option<u64>, DbErr> {
	Ok(row(db, "SELECT permissions FROM role WHERE id = $1", vec![
		id.into(),
	])
	.await?
	.map(|row| row.try_get_by_index::<i64>(0))
	.transpose()?
	.map(role_bits))
}

async fn delete_role(
	db: &DatabaseConnection,
	input: &Map<String, Value>
) -> Result<Found, ImpactError> {
	let id = int(&object(input), "id")?;
	let Some(bits) = role_permissions(db, id).await? else {
		return Ok(None);
	};
	let name = row(db, "SELECT name FROM role WHERE id = $1", vec![id.into()])
		.await?
		.map(|row| row.try_get_by_index::<String>(0))
		.transpose()?;
	let members = Member::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT COALESCE(bit_or(r.permissions), 0)::bigint AS others FROM user_role m \
		 LEFT JOIN user_role o ON o.user_id = m.user_id AND o.role_id <> m.role_id LEFT \
		 JOIN role r ON r.id = o.role_id WHERE m.role_id = $1 GROUP BY m.user_id",
		[id.into()]
	))
	.all(db)
	.await?;
	let lost = members
		.iter()
		.map(|member| lost_bits(bits, role_bits(member.others)))
		.fold(0, |all, bits| all | bits);
	let names = permission_names(lost);
	let count = i64::try_from(members.len()).unwrap_or(i64::MAX);
	let losses: Vec<(&str, i64)> = PERMISSION_NAMES
		.iter()
		.filter(|(bit, _)| bits & bit != 0)
		.map(|(bit, permission)| {
			let lose = members
				.iter()
				.filter(|member| lost_bits(bits, role_bits(member.others)) & bit != 0)
				.count();
			(*permission, i64::try_from(lose).unwrap_or(i64::MAX))
		})
		.collect();
	let per_permission: Vec<Value> = losses
		.iter()
		.map(|(permission, lose)| {
			json!({ "permission": permission, "lose": lose, "keep": count - lose })
		})
		.collect();
	let role = name
		.as_deref()
		.map_or_else(|| "this role".to_owned(), |name| format!("the {name} role"));
	let holders = format!(
		"{} {}",
		plural(count, "member", "members"),
		if count == 1 { "holds" } else { "hold" }
	);
	let mut groups: Vec<i64> = losses
		.iter()
		.map(|(_, lose)| *lose)
		.filter(|lose| *lose > 0)
		.collect();
	groups.sort_unstable_by(|a, b| b.cmp(a));
	groups.dedup();
	let prompt = match groups.as_slice() {
		[] => format!("Delete {role}? {holders} it. Nobody loses a permission."),
		[lose] if *lose == count => format!(
			"Delete {role}? {holders} it and {} {}.",
			if count == 1 { "loses" } else { "lose" },
			listed(&names)
		),
		_ => {
			let sentences: Vec<String> = groups
				.iter()
				.map(|group| {
					let lost: Vec<&str> = losses
						.iter()
						.filter(|(_, lose)| lose == group)
						.map(|(permission, _)| *permission)
						.collect();
					let verb = if *group == 1 { "loses" } else { "lose" };
					format!("{group} {verb} {}.", listed(&lost))
				})
				.collect();
			format!("Delete {role}? {holders} it. {}", sentences.join(" "))
		}
	};
	Ok(found(
		prompt,
		json!({
			"role": name,
			"members": count,
			"lost_permissions": names,
			"per_permission": per_permission
		})
	))
}

fn lost_bits(role: u64, others: u64) -> u64 {
	let lost = role & !others;
	if has(others, perm::ADMINISTRATOR) {
		return lost & perm::EQUIP_ANY_COSMETIC;
	}
	lost
}

async fn change_role(
	db: &DatabaseConnection,
	input: &Map<String, Value>,
	giving: bool
) -> Result<Found, ImpactError> {
	let input = object(input);
	let id = int(&input, "id")?;
	let player = uuid(&input, "player")?;
	let Some(bits) = role_permissions(db, id).await? else {
		return Ok(None);
	};
	let others = count(
		db,
		"SELECT COALESCE(bit_or(r.permissions), 0)::bigint FROM user_role m JOIN \
		 \"user\" u ON u.id = m.user_id JOIN role r ON r.id = m.role_id WHERE \
		 u.minecraft_uuid = $1 AND m.role_id <> $2",
		vec![player.into(), id.into()]
	)
	.await?;
	let names = permission_names(lost_bits(bits, role_bits(others)));
	let prompt = match (giving, names.is_empty()) {
		(true, true) => "Give this role to this player? They already have all of its \
		                 permissions."
			.to_owned(),
		(true, false) => format!(
			"Give this role to this player? They get {}.",
			listed(&names)
		),
		(false, true) => "Remove this role from this player? They keep every permission \
		                  through other roles."
			.to_owned(),
		(false, false) => format!(
			"Remove this role from this player? They lose {}.",
			listed(&names)
		)
	};
	let key = if giving {
		"gained_permissions"
	} else {
		"lost_permissions"
	};
	let mut counts = Map::new();
	counts.insert(key.to_owned(), json!(names));
	Ok(Some((prompt, counts)))
}
