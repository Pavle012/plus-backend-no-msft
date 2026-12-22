use std::{
	collections::{HashMap, HashSet},
	fmt::{self, Display, Formatter},
	str::FromStr,
	sync::OnceLock
};

use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	openapi::OpenApi,
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
	response::{IntoResponse, Response}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	admin_audit_events, api_token, bundles, cosmetic, discount, groups, prelude::*, role,
	sea_orm_active_enums::{AuditVia, ImpersonationMode, ImpersonationVia, StaffAccessScope},
	staff_access_log, staff_impersonations, user
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	Condition,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Select,
	sea_query::{Expr, SelectStatement}
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		admin_audit::{Actor, PLAYER_KIND, target_ref},
		permissions::{Require, RequirePlayer, perm}
	},
	utils::pagination::{Cursor, CursorPage, CursorQuery, Page, split_page}
};

const TOKEN_PREFIX: &str = "token:";
const AUDIT_SOURCE: u8 = 1;
const ACCESS_SOURCE: u8 = 0;
const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

const LABELS: &[(&str, &str)] = &[
	("createAdminGrant", "Gave a cosmetic to a player"),
	("createAdminGrantBulk", "Gave cosmetics to players"),
	("revokeAdminGrant", "Removed a cosmetic from a player"),
	("revokeAdminGrantBulk", "Removed cosmetics from players"),
	("impersonatePlayer", "Signed in as a player"),
	("endImpersonation", "Ended a sign-in as a player"),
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
	#[error("`cursor` isn't one this list returned")]
	InvalidCursor,
	#[error("There's no audit event with that ID")]
	NotFound,
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr)
}

impl IntoResponse for AuditError {
	fn into_response(self) -> Response {
		crate::api::admin_error_response(
			match self {
				Self::InvalidActor | Self::InvalidCursor => StatusCode::BAD_REQUEST,
				Self::NotFound => StatusCode::NOT_FOUND,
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
	to: Option<DateTime<FixedOffset>>,
	impersonation: Option<Uuid>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AuditPageQuery {
	cursor: Option<String>,
	limit: Option<u64>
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
	impersonation_id: Option<Uuid>,
	impersonating: Option<AuditPerson>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuditTarget {
	kind: String,
	id: String,
	label: Option<String>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AuditPerson {
	uuid: Uuid,
	username: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AccessEvent {
	id: i32,
	actor_uuid: Option<Uuid>,
	actor_username: Option<String>,
	api_token_id: Option<i32>,
	api_token_label: Option<String>,
	via: Option<AuditVia>,
	action: &'static str,
	scope: StaffAccessScope,
	targets: Vec<AuditTarget>,
	reason: Option<String>,
	mode: Option<ImpersonationMode>,
	full_reason: Option<String>,
	impersonation_id: Option<Uuid>,
	expires_at: Option<DateTime<FixedOffset>>,
	ended_at: Option<DateTime<FixedOffset>>,
	ended_by: Option<AuditPerson>,
	active: bool,
	outcome: Outcome,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuditRow {
	Audit(AuditEvent),
	Access(AccessEvent)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
	at: i64,
	source: u8,
	id: i64
}

impl Display for Position {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		write!(f, "{}.{}.{}", self.at, self.source, self.id)
	}
}

impl FromStr for Position {
	type Err = ();

	fn from_str(raw: &str) -> Result<Self, Self::Err> {
		let mut parts = raw.splitn(3, '.');
		let mut next = || parts.next().ok_or(());
		let at = next()?.parse().map_err(|_| ())?;
		let source = next()?.parse().map_err(|_| ())?;
		let id = next()?.parse().map_err(|_| ())?;
		if source != AUDIT_SOURCE && source != ACCESS_SOURCE {
			return Err(());
		}
		Ok(Self { at, source, id })
	}
}

fn audit_position(row: &admin_audit_events::Model) -> Position {
	Position {
		at: row.created_at.timestamp_micros(),
		source: AUDIT_SOURCE,
		id: row.id
	}
}

fn access_position(row: &staff_access_log::Model) -> Position {
	Position {
		at: row.created_at.timestamp_micros(),
		source: ACCESS_SOURCE,
		id: row.id.into()
	}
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
			"Lists staff writes to permission-gated routes and the staff access log, \
			 newest first. Rows with `kind: audit` are writes: who made them (a \
			 dashboard player or an API token), whether they came from the panel, MCP \
			 or a direct API call, the route and its IDs, a readable `action`, the \
			 input with secrets, file bytes and message text left out, the response \
			 status, for a confirm tool how the person confirmed it (`confirmed_by`: \
			 `elicitation` or `code`), and for a write made while signed in as a \
			 player the sign-in (`impersonation_id`) and the player (`impersonating`). \
			 Rows with `kind: access` are staff sign-ins as players, message history \
			 views and report views, with the reason, the mode and when a sign-in \
			 ends or ended. Access rows match `actor`, `target`, `via`, \
			 `impersonation` and the dates, and are left out when `route`, \
			 `tool` or a non-`ok` `outcome` is set. Filter by `actor` (a player UUID, or \
			 `token:<id>`), `via` (`panel`, `mcp` or `api`), `route` (the exact route \
			 template, such as `/v1/admin/settings`), `target` (what the call was \
			 about, typed as `<kind>:<id>` such as `player:<uuid>`, `cosmetic:12`, \
			 `bundle:12` or `discount:5`, or a bare ID that matches any kind), \
			 `outcome` (`ok`, `failed` or `denied`), `tool` (the MCP tool name), \
			 `impersonation` (a sign-in ID: the sign-in and the writes made during it) \
			 and `from`/`to` (RFC 3339 times). Pass the returned `cursor` back for the \
			 next page. Requires `ADMINISTRATOR`."
		)
		.tag("audit")
}

fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAuditEvent")
		.summary("Get an audit event")
		.description(
			"One audit row by its ID, in the same shape as a `kind: audit` row from \
			 `listAuditEvents`. Requires `ADMINISTRATOR`."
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
		.api_route("/admin/audit/events/{id}", get_with(self::get, self::get_doc))
}

fn empty<T>() -> Json<CursorPage<T>> {
	Json(CursorPage {
		items: Vec::new(),
		cursor: None
	})
}

async fn user_id(state: &ApiState, uuid: Uuid) -> Result<Option<i32>, AuditError> {
	Ok(User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(&state.database)
		.await?
		.map(|player| player.id))
}

fn time_of(micros: i64) -> Result<DateTime<FixedOffset>, AuditError> {
	DateTime::from_timestamp_micros(micros)
		.map(|at| at.fixed_offset())
		.ok_or(AuditError::InvalidCursor)
}

fn audit_after(position: Position) -> Result<Condition, AuditError> {
	let at = time_of(position.at)?;
	let condition = Condition::any().add(admin_audit_events::Column::CreatedAt.lt(at));
	Ok(if position.source == AUDIT_SOURCE {
		condition.add(
			admin_audit_events::Column::CreatedAt
				.eq(at)
				.and(admin_audit_events::Column::Id.lt(position.id))
		)
	} else {
		condition
	})
}

fn access_after(position: Position) -> Result<Condition, AuditError> {
	let at = time_of(position.at)?;
	let condition = Condition::any().add(staff_access_log::Column::CreatedAt.lt(at));
	Ok(if position.source == AUDIT_SOURCE {
		condition.add(staff_access_log::Column::CreatedAt.eq(at))
	} else {
		let id = i32::try_from(position.id).map_err(|_| AuditError::InvalidCursor)?;
		condition.add(
			staff_access_log::Column::CreatedAt
				.eq(at)
				.and(staff_access_log::Column::Id.lt(id))
		)
	})
}

fn signed_in_as(user_id: i32) -> SelectStatement {
	StaffImpersonations::find()
		.select_only()
		.column(staff_impersonations::Column::Id)
		.filter(staff_impersonations::Column::TargetUserId.eq(user_id))
		.into_query()
}

fn target_player(raw: &str, reference: Option<&str>) -> Option<Uuid> {
	match reference {
		Some(reference) => reference
			.strip_prefix(PLAYER_KIND)
			.and_then(|rest| rest.strip_prefix(':'))
			.and_then(|id| Uuid::parse_str(id).ok()),
		None => Uuid::parse_str(raw).ok()
	}
}

fn matching(column: staff_access_log::Column, id: &str) -> Option<Condition> {
	id.parse::<i64>()
		.ok()
		.map(|id| Condition::all().add(column.eq(id)))
}

async fn access_target(
	state: &ApiState,
	raw: &str
) -> Result<Option<Condition>, AuditError> {
	let Some(reference) = typed_target(raw) else {
		let mut any = Condition::any();
		let mut matched = false;
		if let Ok(uuid) = Uuid::parse_str(raw) {
			any = any.add(staff_access_log::Column::ImpersonationId.eq(uuid));
			if let Some(id) = user_id(state, uuid).await? {
				any = any
					.add(staff_access_log::Column::TargetId.eq(id))
					.add(staff_access_log::Column::ImpersonationId.in_subquery(signed_in_as(id)));
			}
			matched = true;
		}
		if let Ok(id) = raw.parse::<i64>() {
			any = any
				.add(staff_access_log::Column::GroupId.eq(id))
				.add(staff_access_log::Column::MessageId.eq(id))
				.add(staff_access_log::Column::ReportId.eq(id));
			matched = true;
		}
		return Ok(matched.then_some(any));
	};
	let Some((kind, id)) = reference.split_once(':') else {
		return Ok(None);
	};
	Ok(match kind {
		PLAYER_KIND => match Uuid::parse_str(id) {
			Ok(uuid) => user_id(state, uuid).await?.map(|id| {
				Condition::any()
					.add(staff_access_log::Column::TargetId.eq(id))
					.add(staff_access_log::Column::ImpersonationId.in_subquery(signed_in_as(id)))
			}),
			Err(_) => None
		},
		"impersonation" => Uuid::parse_str(id)
			.ok()
			.map(|uuid| Condition::all().add(staff_access_log::Column::ImpersonationId.eq(uuid))),
		"group" => matching(staff_access_log::Column::GroupId, id),
		"message" => matching(staff_access_log::Column::MessageId, id),
		"report" => matching(staff_access_log::Column::ReportId, id),
		_ => None
	})
}

async fn access_select(
	state: &ApiState,
	filter: &AuditFilter,
	actor: Option<Actor>
) -> Result<Option<Select<StaffAccessLog>>, AuditError> {
	if cleaned(filter.route.as_deref()).is_some()
		|| cleaned(filter.tool.as_deref()).is_some()
		|| matches!(filter.outcome, Some(Outcome::Failed | Outcome::Denied))
	{
		return Ok(None);
	}
	let mut select = StaffAccessLog::find();
	match actor {
		Some(Actor::Player(id)) => {
			select = select.filter(staff_access_log::Column::StaffId.eq(id));
		}
		Some(Actor::Token(id)) => {
			select = select.filter(staff_access_log::Column::ApiTokenId.eq(id));
		}
		None => {}
	}
	if let Some(via) = filter.via {
		select = select.filter(staff_access_log::Column::Via.eq(via));
	}
	if let Some(raw) = cleaned(filter.target.as_deref()) {
		let Some(condition) = access_target(state, raw).await? else {
			return Ok(None);
		};
		select = select.filter(condition);
	}
	if let Some(impersonation) = filter.impersonation {
		select = select.filter(staff_access_log::Column::ImpersonationId.eq(impersonation));
	}
	if let Some(from) = filter.from {
		select = select.filter(staff_access_log::Column::CreatedAt.gte(from));
	}
	if let Some(to) = filter.to {
		select = select.filter(staff_access_log::Column::CreatedAt.lt(to));
	}
	Ok(Some(select))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::ADMINISTRATOR }>,
	Query(query): Query<AuditPageQuery>,
	Query(filter): Query<AuditFilter>
) -> Result<Json<CursorPage<AuditRow>>, AuditError> {
	let fetch = Page::new(None, query.limit).fetch_limit();
	let after = query
		.cursor
		.as_deref()
		.map(str::parse::<Position>)
		.transpose()
		.map_err(|_| AuditError::InvalidCursor)?;
	let actor = match cleaned(filter.actor.as_deref()) {
		Some(raw) => Some(match parse_actor(raw)? {
			ActorFilter::Token(id) => Actor::Token(id),
			ActorFilter::Player(uuid) => {
				let Some(id) = user_id(&state, uuid).await? else {
					return Ok(empty());
				};
				Actor::Player(id)
			}
		}),
		None => None
	};

	let mut select = AdminAuditEvents::find();
	match actor {
		Some(Actor::Player(id)) => {
			select = select.filter(admin_audit_events::Column::ActorUserId.eq(id));
		}
		Some(Actor::Token(id)) => {
			select = select.filter(admin_audit_events::Column::ApiTokenId.eq(id));
		}
		None => {}
	}
	if let Some(via) = filter.via {
		select = select.filter(admin_audit_events::Column::Via.eq(via));
	}
	if let Some(route) = cleaned(filter.route.as_deref()) {
		select = select.filter(admin_audit_events::Column::Route.eq(route));
	}
	if let Some(target) = cleaned(filter.target.as_deref()) {
		let reference = typed_target(target);
		let player = target_player(target, reference.as_deref());
		let mut condition = Condition::any().add(match reference {
			Some(reference) => Expr::cust_with_values(
				"admin_audit_target_refs(admin_audit_events.target) @> ARRAY(SELECT $1)",
				[reference]
			),
			None => Expr::cust_with_values(
				"admin_audit_target_ids(admin_audit_events.target) @> ARRAY(SELECT lower($1))",
				[target.to_owned()]
			)
		});
		if let Some(uuid) = player
			&& let Some(id) = user_id(&state, uuid).await?
		{
			condition = condition
				.add(admin_audit_events::Column::ImpersonationId.in_subquery(signed_in_as(id)));
		}
		select = select.filter(condition);
	}
	if let Some(impersonation) = filter.impersonation {
		select = select.filter(admin_audit_events::Column::ImpersonationId.eq(impersonation));
	}
	let mut select = narrow(
		select,
		filter.tool.as_deref(),
		filter.outcome,
		filter.from,
		filter.to
	);
	let mut access = access_select(&state, &filter, actor).await?;
	if let Some(after) = after {
		select = select.filter(audit_after(after)?);
		let condition = access_after(after)?;
		access = access.map(|access| access.filter(condition));
	}

	let audit_rows = select
		.order_by_desc(admin_audit_events::Column::CreatedAt)
		.order_by_desc(admin_audit_events::Column::Id)
		.limit(fetch)
		.all(&state.database)
		.await?;
	let access_rows = match access {
		Some(select) =>
			select
				.order_by_desc(staff_access_log::Column::CreatedAt)
				.order_by_desc(staff_access_log::Column::Id)
				.limit(fetch)
				.all(&state.database)
				.await?,
		None => Vec::new()
	};

	let mut merged: Vec<Position> = audit_rows
		.iter()
		.map(audit_position)
		.chain(access_rows.iter().map(access_position))
		.collect();
	merged.sort_by(|a, b| b.cmp(a));
	let limit = usize::try_from(fetch.saturating_sub(1)).unwrap_or(usize::MAX);
	let cursor = (merged.len() > limit)
		.then(|| {
			merged.truncate(limit);
			merged.last().map(Position::to_string)
		})
		.flatten();
	let kept_audit: Vec<admin_audit_events::Model> = audit_rows
		.into_iter()
		.filter(|row| merged.contains(&audit_position(row)))
		.collect();
	let kept_access: Vec<staff_access_log::Model> = access_rows
		.into_iter()
		.filter(|row| merged.contains(&access_position(row)))
		.collect();

	let mut audits: HashMap<i64, AuditEvent> = events(&state, kept_audit)
		.await?
		.into_iter()
		.map(|event| (event.id, event))
		.collect();
	let mut accesses: HashMap<i32, AccessEvent> = access_events(&state, kept_access)
		.await?
		.into_iter()
		.map(|event| (event.id, event))
		.collect();
	let items = merged
		.into_iter()
		.filter_map(|position| match position.source {
			AUDIT_SOURCE => audits.remove(&position.id).map(AuditRow::Audit),
			_ => i32::try_from(position.id)
				.ok()
				.and_then(|id| accesses.remove(&id))
				.map(AuditRow::Access)
		})
		.collect();

	Ok(Json(CursorPage { items, cursor }))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn get(
	State(state): State<ApiState>,
	_auth: Require<{ perm::ADMINISTRATOR }>,
	Path(id): Path<i64>
) -> Result<Json<AuditRow>, AuditError> {
	let row = AdminAuditEvents::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(AuditError::NotFound)?;
	events(&state, vec![row])
		.await?
		.pop()
		.map(|event| Json(AuditRow::Audit(event)))
		.ok_or(AuditError::NotFound)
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
	Ok(CursorPage {
		items: events(state, rows).await?,
		cursor
	})
}

async fn people(
	state: &ApiState,
	ids: HashSet<i32>
) -> Result<HashMap<i32, user::Model>, AuditError> {
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(User::find()
		.filter(user::Column::Id.is_in(ids))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|player| (player.id, player))
		.collect())
}

async fn token_labels(
	state: &ApiState,
	ids: HashSet<i32>
) -> Result<HashMap<i32, String>, AuditError> {
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(ApiToken::find()
		.filter(api_token::Column::Id.is_in(ids))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|token| (token.id, token.label))
		.collect())
}

async fn impersonations(
	state: &ApiState,
	ids: HashSet<Uuid>
) -> Result<HashMap<Uuid, staff_impersonations::Model>, AuditError> {
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(StaffImpersonations::find()
		.filter(staff_impersonations::Column::Id.is_in(ids))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| (row.id, row))
		.collect())
}

fn person(players: &HashMap<i32, user::Model>, id: Option<i32>) -> Option<AuditPerson> {
	id.and_then(|id| players.get(&id)).map(|player| AuditPerson {
		uuid: player.minecraft_uuid,
		username: player.username.clone()
	})
}

async fn events(
	state: &ApiState,
	rows: Vec<admin_audit_events::Model>
) -> Result<Vec<AuditEvent>, AuditError> {
	let sign_in_ids = rows.iter().filter_map(|row| row.impersonation_id).collect();
	let sign_ins = impersonations(state, sign_in_ids).await?;
	let player_ids = rows
		.iter()
		.filter_map(|row| row.actor_user_id)
		.chain(sign_ins.values().filter_map(|row| row.target_user_id))
		.collect();
	let players = people(state, player_ids).await?;
	let token_ids = rows.iter().filter_map(|row| row.api_token_id).collect();
	let tokens = token_labels(state, token_ids).await?;
	let targets: Vec<(String, String)> =
		rows.iter().flat_map(|row| targets_of(&row.target)).collect();
	let labels = target_labels(state, &targets).await?;

	Ok(rows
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
			let impersonating = row
				.impersonation_id
				.and_then(|id| sign_ins.get(&id))
				.and_then(|sign_in| person(&players, sign_in.target_user_id));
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
				impersonation_id: row.impersonation_id,
				impersonating,
				created_at: row.created_at
			}
		})
		.collect())
}

fn access_action(scope: &StaffAccessScope) -> &'static str {
	match scope {
		StaffAccessScope::Impersonation => "Signed in as a player",
		StaffAccessScope::MessageHistory => "Read a player's messages",
		StaffAccessScope::Report => "Opened a report"
	}
}

async fn access_events(
	state: &ApiState,
	rows: Vec<staff_access_log::Model>
) -> Result<Vec<AccessEvent>, AuditError> {
	let sign_in_ids = rows.iter().filter_map(|row| row.impersonation_id).collect();
	let sign_ins = impersonations(state, sign_in_ids).await?;
	let player_ids = rows
		.iter()
		.flat_map(|row| [row.staff_id, row.target_id])
		.chain(sign_ins.values().map(|row| row.ended_by))
		.flatten()
		.collect();
	let players = people(state, player_ids).await?;
	let token_ids = rows.iter().filter_map(|row| row.api_token_id).collect();
	let tokens = token_labels(state, token_ids).await?;
	let group_ids: HashSet<i32> = rows.iter().filter_map(|row| row.group_id).collect();
	let group_names: HashMap<i32, String> = if group_ids.is_empty() {
		HashMap::new()
	} else {
		Groups::find()
			.filter(groups::Column::Id.is_in(group_ids))
			.all(&state.database)
			.await?
			.into_iter()
			.filter_map(|group| Some((group.id, group.name?)))
			.collect()
	};
	let now = Utc::now();

	Ok(rows
		.into_iter()
		.map(|row| {
			let staff = row.staff_id.and_then(|id| players.get(&id));
			let sign_in = row.impersonation_id.and_then(|id| sign_ins.get(&id));
			let mut targets = Vec::new();
			if let Some(player) = person(&players, row.target_id) {
				targets.push(AuditTarget {
					kind: PLAYER_KIND.to_owned(),
					id: player.uuid.to_string(),
					label: player.username
				});
			}
			if let Some(id) = row.group_id {
				targets.push(AuditTarget {
					kind: "group".to_owned(),
					id: id.to_string(),
					label: group_names.get(&id).cloned()
				});
			}
			if let Some(id) = row.message_id {
				targets.push(AuditTarget {
					kind: "message".to_owned(),
					id: id.to_string(),
					label: None
				});
			}
			if let Some(id) = row.report_id {
				targets.push(AuditTarget {
					kind: "report".to_owned(),
					id: id.to_string(),
					label: None
				});
			}
			let via = row.via.or(match (sign_in.map(|sign_in| sign_in.via), row.api_token_id) {
				(Some(ImpersonationVia::Panel), _) => Some(AuditVia::Panel),
				(Some(ImpersonationVia::Mcp), _) => Some(AuditVia::Mcp),
				(None, Some(_)) => Some(AuditVia::Api),
				(None, None) => Some(AuditVia::Panel)
			});
			AccessEvent {
				id: row.id,
				actor_uuid: staff.map(|staff| staff.minecraft_uuid),
				actor_username: staff.and_then(|staff| staff.username.clone()),
				api_token_id: row.api_token_id,
				api_token_label: row.api_token_id.and_then(|id| tokens.get(&id).cloned()),
				via,
				action: access_action(&row.scope),
				scope: row.scope,
				targets,
				reason: row.reason,
				mode: row.mode,
				full_reason: row.full_reason,
				impersonation_id: row.impersonation_id,
				expires_at: sign_in.map(|sign_in| sign_in.expires_at),
				ended_at: sign_in.and_then(|sign_in| sign_in.ended_at).or(row.ended_at),
				ended_by: sign_in.and_then(|sign_in| person(&players, sign_in.ended_by)),
				active: sign_in.is_some_and(|sign_in| {
					sign_in.ended_at.is_none() && sign_in.expires_at > now
				}),
				outcome: Outcome::Ok,
				created_at: row.created_at
			}
		})
		.collect())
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
