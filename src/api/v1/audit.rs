use std::{collections::HashMap, sync::OnceLock};

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	openapi::OpenApi,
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
	admin_audit_events, api_token, bundles, cosmetic, discount, prelude::*, role,
	sea_orm_active_enums::AuditVia, user
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	Condition,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Select,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		admin_audit::{PLAYER_KIND, target_ref},
		permissions::{Require, RequirePlayer, perm}
	},
	utils::pagination::{Cursor, CursorPage, CursorQuery, Page, split_page}
};

const TOKEN_PREFIX: &str = "token:";
const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

const LABELS: &[(&str, &str)] = &[
	("createAdminGrant", "Gave a cosmetic to a player"),
	("createAdminGrantBulk", "Gave cosmetics to players"),
	("revokeAdminGrant", "Removed a cosmetic from a player"),
	("revokeAdminGrantBulk", "Removed cosmetics from players"),
	("impersonatePlayer", "Signed in as a player"),
	("adminSetPlayerInvites", "Changed a player's invites"),
	("adminLinkPlayerAccount", "Linked an account to a player"),
	("adminUnlinkPlayerAccount", "Unlinked a player's account"),
	("adminRemovePlayerFriend", "Removed a player's friend"),
	("adminRemovePlayerBlock", "Lifted a player's block"),
	("adminRemovePlayerFromGroup", "Removed a player from a group"),
	("adminCancelFriendRequest", "Cancelled a player's friend request"),
	("adminCreatePlayerSubscription", "Gave a player a subscription"),
	("adminCancelSubscription", "Cancelled a subscription"),
	("createCosmetic", "Added a cosmetic"),
	("updateCosmetic", "Changed a cosmetic"),
	("updateCosmeticVariant", "Changed a cosmetic variant"),
	("replaceCosmeticAsset", "Replaced a cosmetic's files"),
	("setCosmeticCover", "Changed a cosmetic's cover"),
	("renderCosmeticCover", "Rendered a cosmetic's cover"),
	("deleteCosmetic", "Deleted a cosmetic"),
	("createCosmeticSet", "Added a set"),
	("updateCosmeticSet", "Changed a set"),
	("deleteCosmeticSet", "Deleted a set"),
	("createBundle", "Added a bundle"),
	("updateBundle", "Changed a bundle"),
	("deleteBundle", "Deleted a bundle"),
	("replaceListing", "Changed a store listing"),
	("unlistProduct", "Took a product off the store"),
	("setRegionalPrice", "Set a regional price"),
	("removeRegionalPrice", "Removed a regional price"),
	("createDiscount", "Added a discount"),
	("updateDiscount", "Changed a discount"),
	("deleteDiscount", "Deleted a discount"),
	("createReferral", "Added a creator code"),
	("updateReferral", "Changed a creator code"),
	("deleteReferral", "Deleted a creator code"),
	("createEvent", "Added an event"),
	("updateEvent", "Changed an event"),
	("deleteEvent", "Deleted an event"),
	("createGiftCode", "Added a gift code"),
	("updateGiftCode", "Changed a gift code"),
	("deleteGiftCode", "Deleted a gift code"),
	("createTrackedLink", "Added a share link"),
	("deleteTrackedLink", "Deleted a share link"),
	("sendGroupMessage", "Sent a chat message"),
	("createRole", "Added a role"),
	("updateRole", "Changed a role"),
	("deleteRole", "Deleted a role"),
	("assignRole", "Gave a player a role"),
	("unassignRole", "Took a role from a player"),
	("createApiToken", "Created an API token"),
	("revokeApiToken", "Revoked an API token"),
	("updateServerSettings", "Changed server settings"),
	("bulkGiftCodes", "Changed gift codes in bulk"),
	("getImpact", "Checked what a confirm action would change"),
	("postSupportStaffMessage", "Wrote on a ticket"),
	("clearSupportScreenFlag", "Cleared a screening flag"),
	("escalateSupportTicket", "Escalated a ticket to dev"),
	("addSupportReleaseWatch", "Asked to message the player when a release is out"),
	("shipSupportProject", "Marked a project release as shipped"),
	("shipSupportIssue", "Marked an issue fix as shipped"),
	("postSupportPanel", "Posted the #support panel"),
	("updateSupportIssue", "Changed an issue"),
	("pinIssue", "Pinned an issue"),
	("unpinIssue", "Unpinned an issue"),
	("clearIssuePriority", "Cleared an issue's priority override"),
	("setIssueRepro", "Set whether an issue has a reproduction"),
	("setIssueRegression", "Set whether an issue is a regression"),
	("previewSendToLinkedTickets", "Previewed which linked tickets a send would reach")
];

const PAST_TENSE: &[(&str, &str)] = &[
	("Accept", "Accepted"),
	("Add", "Added"),
	("Allow", "Allowed"),
	("Answer", "Answered"),
	("Apply", "Applied"),
	("Approve", "Approved"),
	("Ask", "Asked"),
	("Block", "Blocked"),
	("Cancel", "Cancelled"),
	("Change", "Changed"),
	("Claim", "Claimed"),
	("Clear", "Cleared"),
	("Close", "Closed"),
	("Commit", "Committed"),
	("Convert", "Converted"),
	("Count", "Counted"),
	("Create", "Created"),
	("Decline", "Declined"),
	("Delete", "Deleted"),
	("Deny", "Denied"),
	("Detach", "Detached"),
	("Disband", "Disbanded"),
	("Discard", "Discarded"),
	("Disconnect", "Disconnected"),
	("Dismiss", "Dismissed"),
	("Download", "Downloaded"),
	("Edit", "Edited"),
	("End", "Ended"),
	("Exchange", "Exchanged"),
	("Export", "Exported"),
	("File", "Filed"),
	("Find", "Found"),
	("Finish", "Finished"),
	("Flag", "Flagged"),
	("Follow", "Followed"),
	("Generate", "Generated"),
	("Get", "Viewed"),
	("Give", "Gave"),
	("Grant", "Granted"),
	("Hand", "Handed"),
	("Hard-mute", "Hard-muted"),
	("Ignore", "Ignored"),
	("Invite", "Invited"),
	("Keep", "Kept"),
	("Kick", "Kicked"),
	("Leave", "Left"),
	("Lift", "Lifted"),
	("Link", "Linked"),
	("List", "Listed"),
	("Log", "Logged"),
	("Look", "Looked"),
	("Make", "Made"),
	("Mark", "Marked"),
	("Merge", "Merged"),
	("Mint", "Minted"),
	("Mute", "Muted"),
	("Open", "Opened"),
	("Override", "Overrode"),
	("Pass", "Passed"),
	("Pause", "Paused"),
	("Pick", "Picked"),
	("Point", "Pointed"),
	("Post", "Posted"),
	("Preview", "Previewed"),
	("Pull", "Pulled"),
	("Re-confirm", "Re-confirmed"),
	("Record", "Recorded"),
	("Redeem", "Redeemed"),
	("Refresh", "Refreshed"),
	("Refuse", "Refused"),
	("Register", "Registered"),
	("Release", "Released"),
	("Remove", "Removed"),
	("Rename", "Renamed"),
	("Render", "Rendered"),
	("Replace", "Replaced"),
	("Reply", "Replied"),
	("Report", "Reported"),
	("Resolve", "Resolved"),
	("Revoke", "Revoked"),
	("Run", "Ran"),
	("Save", "Saved"),
	("Screen", "Screened"),
	("Search", "Searched"),
	("Send", "Sent"),
	("Set", "Set"),
	("Show", "Showed"),
	("Sign", "Signed"),
	("Split", "Split"),
	("Start", "Started"),
	("Stop", "Stopped"),
	("Suggest", "Suggested"),
	("Summarise", "Summarised"),
	("Swap", "Swapped"),
	("Switch", "Switched"),
	("Sync", "Synced"),
	("Take", "Took"),
	("Tie", "Tied"),
	("Trade", "Traded"),
	("Try", "Tried"),
	("Turn", "Turned"),
	("Unblock", "Unblocked"),
	("Unlink", "Unlinked"),
	("Unmark", "Unmarked"),
	("Unmute", "Unmuted"),
	("Update", "Updated"),
	("Upload", "Uploaded"),
	("Use", "Used"),
	("View", "Viewed"),
	("Watch", "Watched"),
	("Withdraw", "Withdrew"),
	("Write", "Wrote")
];

const CLAUSE_STARTS: &[&str] = &[
	"a", "all", "an", "another", "every", "it", "its", "many", "one", "or", "and", "the",
	"their", "them", "this", "your"
];

#[derive(Debug)]
struct Action {
	operation_id: String,
	summary: Option<String>
}

static ACTIONS: OnceLock<HashMap<(String, String), Action>> = OnceLock::new();

pub(in crate::api) fn index_actions(docs: &[&OpenApi]) {
	let mut actions = HashMap::new();
	for openapi in docs {
		let Ok(document) = serde_json::to_value(openapi) else {
			continue;
		};
		let Some(paths) = document.get("paths").and_then(Value::as_object) else {
			continue;
		};
		for (path, item) in paths {
			for method in METHODS {
				let Some(operation) = item.get(method) else {
					continue;
				};
				let Some(id) = operation.get("operationId").and_then(Value::as_str) else {
					continue;
				};
				actions.insert((method.to_ascii_uppercase(), path.clone()), Action {
					operation_id: id.to_owned(),
					summary: operation
						.get("summary")
						.and_then(Value::as_str)
						.map(str::to_owned)
				});
			}
		}
	}
	let _ = ACTIONS.set(actions);
}

fn action_of(method: &str, route: &str) -> (Option<String>, Option<String>) {
	let Some(action) = ACTIONS
		.get()
		.and_then(|actions| actions.get(&(method.to_owned(), route.to_owned())))
	else {
		return (None, None);
	};
	let label = LABELS
		.iter()
		.find(|(id, _)| *id == action.operation_id)
		.map(|(_, label)| (*label).to_owned())
		.or_else(|| action.summary.as_deref().map(past_tense));
	(Some(action.operation_id.clone()), label)
}

fn past_of(word: &str) -> Option<&'static str> {
	PAST_TENSE
		.iter()
		.find(|(present, _)| present.eq_ignore_ascii_case(word))
		.map(|(_, past)| *past)
}

fn opens_clause(words: &[&str], index: usize) -> bool {
	let after_join = matches!(words[index - 1], "or" | "and") || words[index - 1].ends_with(',');
	let before_object = words[index].ends_with(',')
		|| words
			.get(index + 1)
			.is_some_and(|next| CLAUSE_STARTS.contains(next));
	after_join && before_object
}

fn starts_with_verb(text: &str) -> bool {
	text.split(' ')
		.next()
		.and_then(|word| past_of(word.trim_end_matches(',')))
		.is_some()
}

fn past_tense(summary: &str) -> String {
	let summary = summary
		.split_once(": ")
		.map(|(_, action)| action)
		.filter(|action| starts_with_verb(action))
		.unwrap_or(summary);
	if !starts_with_verb(summary) {
		return summary.to_owned();
	}
	let words: Vec<&str> = summary.split(' ').collect();
	let converted: Vec<String> = words
		.iter()
		.enumerate()
		.map(|(index, word)| {
			let bare = word.trim_end_matches(',');
			let rest = &word[bare.len()..];
			match past_of(bare) {
				Some(past) if index == 0 => format!("{past}{rest}"),
				Some(past) if opens_clause(&words, index) => format!("{}{rest}", past.to_lowercase()),
				_ => (*word).to_owned()
			}
		})
		.collect();
	converted.join(" ")
}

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

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	Ok,
	Failed,
	Denied
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AuditFilter {
	actor: Option<String>,
	via: Option<AuditVia>,
	route: Option<String>,
	target: Option<String>,
	outcome: Option<Outcome>,
	tool: Option<String>,
	from: Option<DateTime<FixedOffset>>,
	to: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MyAuditFilter {
	client: Option<String>,
	tool: Option<String>,
	outcome: Option<Outcome>,
	from: Option<DateTime<FixedOffset>>,
	to: Option<DateTime<FixedOffset>>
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
	operation_id: Option<String>,
	action: Option<String>,
	method: String,
	route: String,
	target: Value,
	targets: Vec<AuditTarget>,
	input: Value,
	status: u16,
	outcome: Outcome,
	confirmed_by: Option<String>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuditTarget {
	kind: String,
	id: String,
	label: Option<String>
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

fn cleaned(raw: Option<&str>) -> Option<&str> { raw.map(str::trim).filter(|raw| !raw.is_empty()) }

fn typed_target(raw: &str) -> Option<String> {
	let (kind, id) = raw.split_once(':')?;
	(!kind.trim().is_empty() && !id.trim().is_empty()).then(|| target_ref(kind, id))
}

fn outcome_of(status: i16) -> Outcome {
	match status {
		401 | 403 => Outcome::Denied,
		400.. => Outcome::Failed,
		_ => Outcome::Ok
	}
}

fn id_text(value: &Value) -> Option<String> {
	match value {
		Value::String(text) => Some(text.clone()),
		Value::Number(number) => Some(number.to_string()),
		_ => None
	}
}

fn targets_of(target: &Value) -> Vec<(String, String)> {
	let Value::Object(target) = target else {
		return Vec::new();
	};
	target
		.iter()
		.flat_map(|(kind, value)| {
			let ids: Vec<String> = match value {
				Value::Array(items) => items.iter().filter_map(id_text).collect(),
				other => id_text(other).into_iter().collect()
			};
			ids.into_iter().map(move |id| (kind.clone(), id))
		})
		.collect()
}

fn numeric(targets: &[(String, String)], wanted: &str) -> Vec<i32> {
	targets
		.iter()
		.filter(|(kind, _)| kind == wanted)
		.filter_map(|(_, id)| id.parse().ok())
		.collect()
}

async fn target_labels(
	state: &ApiState,
	targets: &[(String, String)]
) -> Result<HashMap<(String, String), String>, sea_orm::error::DbErr> {
	let db = &state.database;
	let mut labels = HashMap::new();
	let players: Vec<Uuid> = targets
		.iter()
		.filter(|(kind, _)| kind == PLAYER_KIND)
		.filter_map(|(_, id)| Uuid::parse_str(id).ok())
		.collect();
	if !players.is_empty() {
		for player in User::find()
			.filter(user::Column::MinecraftUuid.is_in(players))
			.all(db)
			.await?
		{
			if let Some(name) = player.username {
				labels.insert(
					(PLAYER_KIND.to_owned(), player.minecraft_uuid.to_string()),
					name
				);
			}
		}
	}
	let ids = numeric(targets, "cosmetic");
	if !ids.is_empty() {
		for row in Cosmetic::find().filter(cosmetic::Column::Id.is_in(ids)).all(db).await? {
			if let Some(name) = row.name {
				labels.insert(("cosmetic".to_owned(), row.id.to_string()), name);
			}
		}
	}
	let ids = numeric(targets, "bundle");
	if !ids.is_empty() {
		for row in Bundles::find().filter(bundles::Column::Id.is_in(ids)).all(db).await? {
			labels.insert(("bundle".to_owned(), row.id.to_string()), row.name);
		}
	}
	let ids = numeric(targets, "discount");
	if !ids.is_empty() {
		for row in Discount::find().filter(discount::Column::Id.is_in(ids)).all(db).await? {
			labels.insert(
				("discount".to_owned(), row.id.to_string()),
				row.code.unwrap_or(row.name)
			);
		}
	}
	let ids = numeric(targets, "role");
	if !ids.is_empty() {
		for row in Role::find().filter(role::Column::Id.is_in(ids)).all(db).await? {
			labels.insert(("role".to_owned(), row.id.to_string()), row.name);
		}
	}
	let ids = numeric(targets, "token");
	if !ids.is_empty() {
		for row in ApiToken::find().filter(api_token::Column::Id.is_in(ids)).all(db).await? {
			labels.insert(("token".to_owned(), row.id.to_string()), row.label);
		}
	}
	Ok(labels)
}

fn outcome_condition(outcome: Outcome) -> Condition {
	let status = admin_audit_events::Column::Status;
	match outcome {
		Outcome::Ok => Condition::all().add(status.between(200, 299)),
		Outcome::Denied => Condition::all().add(status.is_in([401, 403])),
		Outcome::Failed => Condition::all()
			.add(status.gte(400))
			.add(status.is_not_in([401, 403]))
	}
}

fn narrow(
	mut select: Select<AdminAuditEvents>,
	tool: Option<&str>,
	outcome: Option<Outcome>,
	from: Option<DateTime<FixedOffset>>,
	to: Option<DateTime<FixedOffset>>
) -> Select<AdminAuditEvents> {
	if let Some(tool) = cleaned(tool) {
		select = select.filter(admin_audit_events::Column::Tool.eq(tool));
	}
	if let Some(outcome) = outcome {
		select = select.filter(outcome_condition(outcome));
	}
	if let Some(from) = from {
		select = select.filter(admin_audit_events::Column::CreatedAt.gte(from));
	}
	if let Some(to) = to {
		select = select.filter(admin_audit_events::Column::CreatedAt.lt(to));
	}
	select
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listAuditEvents")
		.summary("List audit events")
		.description(
			"Lists staff writes to permission-gated routes, newest first: who made \
			 them (a dashboard player or an API token), whether they came from the \
			 panel, MCP or a direct API call, the route and its IDs, a readable \
			 `action`, the input with secrets, file bytes and message text left out, \
			 the response status, and for a confirm tool how the person confirmed it \
			 (`confirmed_by`: `elicitation` or `code`). Filter by `actor` (a player UUID, or \
			 `token:<id>`), `via` (`panel`, `mcp` or `api`), `route` (the exact route \
			 template, such as `/v1/admin/settings`), `target` (what the call was \
			 about, typed as `<kind>:<id>` such as `player:<uuid>`, `cosmetic:12`, \
			 `bundle:12` or `discount:5`, or a bare ID that matches any kind), \
			 `outcome` (`ok`, `failed` or `denied`), `tool` (the MCP tool name) and \
			 `from`/`to` (RFC 3339 times). Pass the returned `cursor` back for the \
			 next page. Requires `ADMINISTRATOR`."
		)
		.tag("audit")
}

fn mine_doc(op: TransformOperation) -> TransformOperation {
	op.id("listMyAuditEvents")
		.summary("List your own audit events")
		.description(
			"Your own audit rows, newest first, from the panel and from MCP clients \
			 you connected. Filter by `client` (the MCP client name, ignoring case, spaces and \
			 punctuation), `tool`, \
			 `outcome` (`ok`, `failed` or `denied`) and `from`/`to` (RFC 3339 \
			 times). Never returns anyone else's rows. Pass the returned `cursor` \
			 back for the next page."
		)
		.tag("audit")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/admin/audit", get_with(self::list, self::list_doc))
		.api_route("/admin/audit/mine", get_with(self::mine, self::mine_doc))
}

fn empty() -> Json<CursorPage<AuditEvent>> {
	Json(CursorPage {
		items: Vec::new(),
		cursor: None
	})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::ADMINISTRATOR }>,
	Query(query): Query<CursorQuery>,
	Query(filter): Query<AuditFilter>
) -> Result<Json<CursorPage<AuditEvent>>, AuditError> {
	let mut select = AdminAuditEvents::find();

	if let Some(raw) = cleaned(filter.actor.as_deref()) {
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
					return Ok(empty());
				};
				select = select.filter(admin_audit_events::Column::ActorUserId.eq(player.id));
			}
		}
	}
	if let Some(via) = filter.via {
		select = select.filter(admin_audit_events::Column::Via.eq(via));
	}
	if let Some(route) = cleaned(filter.route.as_deref()) {
		select = select.filter(admin_audit_events::Column::Route.eq(route));
	}
	if let Some(target) = cleaned(filter.target.as_deref()) {
		select = select.filter(match typed_target(target) {
			Some(reference) => Expr::cust_with_values(
				"admin_audit_target_refs(admin_audit_events.target) @> ARRAY(SELECT $1)",
				[reference]
			),
			None => Expr::cust_with_values(
				"admin_audit_target_ids(admin_audit_events.target) @> ARRAY(SELECT lower($1))",
				[target.to_owned()]
			)
		});
	}
	let select = narrow(
		select,
		filter.tool.as_deref(),
		filter.outcome,
		filter.from,
		filter.to
	);
	page(&state, select, query).await.map(Json)
}

#[tracing::instrument(level = "debug", skip(state, player))]
async fn mine(
	State(state): State<ApiState>,
	RequirePlayer(player): RequirePlayer<0>,
	Query(query): Query<CursorQuery>,
	Query(filter): Query<MyAuditFilter>
) -> Result<Json<CursorPage<AuditEvent>>, AuditError> {
	let mut select =
		AdminAuditEvents::find().filter(admin_audit_events::Column::ActorUserId.eq(player.id));
	if let Some(client) = cleaned(filter.client.as_deref()) {
		select = select.filter(Expr::cust_with_values(
			"lower(regexp_replace(admin_audit_events.client_name, '[^[:alnum:]]', '', 'g')) = \
			 lower(regexp_replace($1, '[^[:alnum:]]', '', 'g'))",
			[client]
		));
	}
	let select = narrow(
		select,
		filter.tool.as_deref(),
		filter.outcome,
		filter.from,
		filter.to
	);
	page(&state, select, query).await.map(Json)
}

async fn page(
	state: &ApiState,
	mut select: Select<AdminAuditEvents>,
	query: CursorQuery
) -> Result<CursorPage<AuditEvent>, AuditError> {
	let page = Page::from(query);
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
	let targets: Vec<(String, String)> =
		rows.iter().flat_map(|row| targets_of(&row.target)).collect();
	let labels = target_labels(state, &targets).await?;

	let items = rows
		.into_iter()
		.map(|row| {
			let player = row.actor_user_id.and_then(|id| players.get(&id));
			let (operation_id, action) = action_of(&row.method, &row.route);
			let targets = targets_of(&row.target)
				.into_iter()
				.map(|(kind, id)| AuditTarget {
					label: labels.get(&(kind.clone(), id.clone())).cloned(),
					kind,
					id
				})
				.collect();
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
				operation_id,
				action,
				method: row.method,
				route: row.route,
				target: row.target,
				targets,
				input: row.input,
				status: u16::try_from(row.status).unwrap_or_default(),
				outcome: outcome_of(row.status),
				confirmed_by: row.confirmed_by,
				created_at: row.created_at
			}
		})
		.collect();

	Ok(CursorPage { items, cursor })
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
