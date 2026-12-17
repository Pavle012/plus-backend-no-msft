use std::collections::{HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportChannel,
		SupportInstallAction,
		SupportResolution,
		SupportTestBuildOutcome,
		SupportTicketStatus
	},
	support_contacts,
	support_issues,
	support_projects,
	support_release_watches,
	support_test_build_installs,
	support_test_builds,
	support_ticket_issues,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DatabaseTransaction,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	Set,
	Statement,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		support::{
			SupportError,
			SupportResult,
			attachments,
			copy,
			events,
			outcomes,
			read_log::{self, Reach},
			releases::{self, Delivered, SOURCE_SELF, after_deliver, deliver_any_age},
			staff::{
				access::{APPEAL, Need, StaffGate, SupportStaff, maintained_projects},
				macros::IdPath,
				views::{open_json, user_names}
			},
			tracker::{BatchIssue, batch_issues},
			test_builds::{
				EVENT,
				MAX_BUILD_BYTES,
				UPLOAD_TTL,
				add_build_watch,
				announce_updated,
				checksum_header,
				clean_sha256,
				content_type_for,
				link_expiry,
				notify_owner,
				recorded_version
			},
			tickets
		}
	},
	utils::encryption::MessageCipher
};

pub(super) type BuildsGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;
pub(super) type UploadGate = StaffGate<{ perm::SUPPORT_DEV }>;
pub(super) type UpdateGate = StaffGate<{ perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;

const LIST_LIMIT: u64 = 500;
const MAX_LABEL: usize = 128;
const MAX_BAD_REASON: usize = 1000;
const CHECKSUM_HEADER: &str = "x-amz-checksum-sha256";
const LAST_WORD_CHARS: usize = 200;
const LAST_WORD_SQL: &str = "SELECT DISTINCT ON (ticket_id) ticket_id, content, \
                             created_at FROM support_messages WHERE ticket_id = ANY($1) \
                             AND author_kind = 'contact' AND NOT internal AND \
                             deleted_at IS NULL ORDER BY ticket_id, created_at DESC";
const REOPENED_SQL: &str = "SELECT ticket_id, max(created_at) AS at FROM support_events \
                            WHERE ticket_id = ANY($1) AND kind = 'status' AND \
                            data->>'from' = 'resolved' AND data->>'reason' IN \
                            ('same_problem', 'contact_reply') GROUP BY ticket_id";

#[derive(Debug, FromQueryResult)]
struct LastMessage {
	ticket_id: Uuid,
	content: String,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, FromQueryResult)]
struct Reopened {
	ticket_id: Uuid,
	at: DateTime<FixedOffset>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct BuildQuery {
	project: Option<Uuid>,
	#[serde(default)]
	outstanding: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct InstallView {
	contact_id: Uuid,
	contact_name: Option<String>,
	instance_id: Option<String>,
	instance_name: Option<String>,
	action: SupportInstallAction,
	reason: Option<String>,
	updated_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum BuildReport {
	Fixed,
	StillBroken
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AnswerView {
	contact_id: Uuid,
	contact_name: Option<String>,
	outcome: SupportTestBuildOutcome,
	previous_outcome: Option<SupportTestBuildOutcome>,
	channel: SupportChannel,
	updated_at: DateTime<FixedOffset>
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum AskChannel {
	Discord,
	Launcher,
	Game
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(super) struct BuildResults {
	fixed: u32,
	still_broken: u32,
	new_problem: u32,
	no_answer: u32
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LastWord {
	name: Option<String>,
	at: DateTime<FixedOffset>,
	text: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api::support) struct TestBuildView {
	id: Uuid,
	ticket_id: Uuid,
	ticket_number: Option<i64>,
	ticket_numbers: Vec<i64>,
	batch_id: Option<Uuid>,
	batch_tickets: Option<i64>,
	batch_issue: Option<BatchIssue>,
	contact_name: Option<String>,
	contact_uuid: Option<Uuid>,
	report: Option<BuildReport>,
	last_word: Option<LastWord>,
	project_id: Uuid,
	project_name: Option<String>,
	label: String,
	file_name: String,
	sha256: String,
	size_bytes: i64,
	uploaded_by: Option<i32>,
	uploaded_by_name: Option<String>,
	target_version: Option<String>,
	target_set_at: Option<DateTime<FixedOffset>>,
	mod_id: Option<String>,
	bad: bool,
	bad_reason: Option<String>,
	released_at: Option<DateTime<FixedOffset>>,
	created_at: DateTime<FixedOffset>,
	expires_at: DateTime<FixedOffset>,
	sent_at: Option<DateTime<FixedOffset>>,
	ask_channel: Option<AskChannel>,
	asks_at: Option<DateTime<FixedOffset>>,
	asked_at: Option<DateTime<FixedOffset>>,
	installs: Vec<InstallView>,
	answers: Vec<AnswerView>,
	results: BuildResults
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct NewBuild {
	ticket_id: Uuid,
	project_id: Uuid,
	label: String,
	file_name: String,
	size_bytes: i64,
	sha256: String,
	target_version: Option<String>,
	mod_id: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api::support) struct BuildUpload {
	id: Uuid,
	upload_url: String,
	headers: HashMap<String, String>
}

pub(in crate::api::support) struct CheckedUpload {
	pub(in crate::api::support) label: String,
	pub(in crate::api::support) file_name: String,
	pub(in crate::api::support) size_bytes: i64,
	pub(in crate::api::support) sha256: String,
	content_type: &'static str,
	checksum: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct BuildUpdate {
	bad: Option<bool>,
	bad_reason: Option<String>,
	target_version: Option<String>,
	mod_id: Option<String>
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportTestBuilds")
		.summary("Test builds and who has them")
		.description(
			"Newest first, at most 500. `project` keeps one project. `outstanding=true` \
			 keeps builds that aren't bad, released or expired. `installs` holds the \
			 latest report per player and instance. A `SUPPORT_DEV` maintainer without \
			 `VIEW_SUPPORT` or `MANAGE_SUPPORT` sees only their projects' builds. \
			 `sent_at` stays null until the upload has landed and the player got the \
			 link. `ticket_numbers` lists the tickets the build went to. `contact_name` \
			 and `contact_uuid` are the ticket's player. `report` is `fixed` when the \
			 player said it's solved, or the ticket resolved as fixed, after the build \
			 was sent, and `still_broken` when the player reopened the ticket after \
			 that, whichever came last. `last_word` is the player's latest public \
			 message since the build was sent, cut to 200 characters. `target_set_at` \
			 is when the fix version was last set. `answers` holds each player's \
			 answer to \"Did the test build fix it?\", newest first, and `results` \
			 counts them, with `no_answer` for players who downloaded or installed \
			 the build, haven't removed it and haven't answered. `previous_outcome` is the answer a player changed \
			 from, null if they never changed it. `ask_channel` is where the ticket's \
			 player is asked: `discord` (the bot asks 24 hours after the first \
			 download), `launcher` or `game` (the build's card). `asks_at` is when \
			 Discord will ask, null once asked or when it won't. `asked_at` is when \
			 Discord asked or the answer came in. For `launcher` and `game` it's when \
			 the card started asking, at the first install report or page download, \
			 and null before that. `batch_id` is set when one upload went to every \
			 linked ticket of an issue; `batch_tickets` counts the tickets in that \
			 batch and `batch_issue` is the issue it was sent from, when the caller \
			 can see it."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): BuildsGate,
	Query(query): Query<BuildQuery>
) -> SupportResult<Json<Vec<TestBuildView>>> {
	let db = &state.database;
	let mut select = SupportTestBuilds::find()
		.order_by_desc(support_test_builds::Column::CreatedAt)
		.limit(LIST_LIMIT);
	if !staff.full_view() {
		let projects = maintained_projects(db, staff.user.id).await?;
		if projects.is_empty() {
			return Ok(Json(Vec::new()));
		}
		select = select.filter(support_test_builds::Column::ProjectId.is_in(projects));
	}
	if !staff.sees_appeals() {
		select = select.filter(
			support_test_builds::Column::TicketId.in_subquery(
				SupportTickets::find()
					.select_only()
					.column(support_tickets::Column::Id)
					.filter(
						Condition::any()
							.add(support_tickets::Column::Category.is_null())
							.add(support_tickets::Column::Category.ne(APPEAL))
					)
					.into_query()
			)
		);
	}
	if let Some(project) = query.project {
		select = select.filter(support_test_builds::Column::ProjectId.eq(project));
	}
	if query.outstanding {
		select = select
			.filter(support_test_builds::Column::Bad.eq(false))
			.filter(support_test_builds::Column::ReleasedAt.is_null())
			.filter(support_test_builds::Column::ExpiresAt.gt(Utc::now().fixed_offset()));
	}
	let builds = select.all(db).await?;
	let ticket_ids: Vec<Uuid> = builds.iter().map(|build| build.ticket_id).collect();
	let items = list_views(&state, &staff, builds).await?;
	read_log::panel_read(
		db,
		&staff,
		"GET /admin/support/test-builds",
		Reach::Many,
		ticket_ids
	)
	.await;
	Ok(Json(items))
}

pub(in crate::api::support) async fn list_views(
	state: &ApiState,
	staff: &SupportStaff,
	builds: Vec<support_test_builds::Model>
) -> SupportResult<Vec<TestBuildView>> {
	let mut items = views(
		&state.database,
		state.support_runtime.cipher()?,
		builds,
		!staff.full_view()
	)
	.await?;
	let batch_ids: Vec<Uuid> = items.iter().filter_map(|item| item.batch_id).collect();
	let issues = batch_issues(state, staff, batch_ids).await?;
	for item in &mut items {
		item.batch_issue = item.batch_id.and_then(|id| issues.get(&id).cloned());
	}
	Ok(items)
}

pub(super) async fn of_ticket(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	redacted: bool
) -> Result<Vec<TestBuildView>, DbErr> {
	let builds = SupportTestBuilds::find()
		.filter(support_test_builds::Column::TicketId.eq(ticket_id))
		.order_by_desc(support_test_builds::Column::CreatedAt)
		.all(db)
		.await?;
	views(db, cipher, builds, redacted).await
}

async fn views(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	builds: Vec<support_test_builds::Model>,
	redacted: bool
) -> Result<Vec<TestBuildView>, DbErr> {
	if builds.is_empty() {
		return Ok(Vec::new());
	}
	let build_ids: Vec<Uuid> = builds.iter().map(|build| build.id).collect();
	let ticket_ids: Vec<Uuid> = builds.iter().map(|build| build.ticket_id).collect();
	let project_ids: Vec<Uuid> = builds.iter().map(|build| build.project_id).collect();
	let tickets: HashMap<Uuid, support_tickets::Model> = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(ticket_ids.clone()))
		.all(db)
		.await?
		.into_iter()
		.map(|ticket| (ticket.id, ticket))
		.collect();
	let ticket_contacts: Vec<Uuid> =
		tickets.values().map(|ticket| ticket.contact_id).collect();
	let players: HashMap<Uuid, support_contacts::Model> = SupportContacts::find()
		.filter(support_contacts::Column::Id.is_in(ticket_contacts))
		.all(db)
		.await?
		.into_iter()
		.map(|contact| (contact.id, contact))
		.collect();
	let linked: Vec<i32> = players
		.values()
		.filter_map(|contact| contact.user_id)
		.collect();
	let uuids: HashMap<i32, Uuid> = if linked.is_empty() {
		HashMap::new()
	} else {
		User::find()
			.select_only()
			.columns([user::Column::Id, user::Column::MinecraftUuid])
			.filter(user::Column::Id.is_in(linked))
			.into_tuple::<(i32, Uuid)>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	let last_messages: HashMap<Uuid, LastMessage> = LastMessage::find_by_statement(
		Statement::from_sql_and_values(DbBackend::Postgres, LAST_WORD_SQL, [ticket_ids
			.clone()
			.into()])
	)
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.ticket_id, row))
	.collect();
	let reopened: HashMap<Uuid, DateTime<FixedOffset>> = Reopened::find_by_statement(
		Statement::from_sql_and_values(DbBackend::Postgres, REOPENED_SQL, [
			ticket_ids.into()
		])
	)
	.all(db)
	.await?
	.into_iter()
	.map(|row| (row.ticket_id, row.at))
	.collect();
	let project_names: HashMap<Uuid, String> = SupportProjects::find()
		.select_only()
		.columns([support_projects::Column::Id, support_projects::Column::Name])
		.filter(support_projects::Column::Id.is_in(project_ids))
		.into_tuple::<(Uuid, String)>()
		.all(db)
		.await?
		.into_iter()
		.collect();
	let uploaders =
		user_names(db, builds.iter().filter_map(|build| build.uploaded_by)).await?;
	let batch_ids: Vec<Uuid> = builds.iter().filter_map(|build| build.batch_id).collect();
	let batch_sizes: HashMap<Uuid, i64> = if batch_ids.is_empty() {
		HashMap::new()
	} else {
		SupportTestBuilds::find()
			.select_only()
			.column(support_test_builds::Column::BatchId)
			.column_as(Expr::cust("count(*)"), "tickets")
			.filter(support_test_builds::Column::BatchId.is_in(batch_ids))
			.group_by(support_test_builds::Column::BatchId)
			.into_tuple::<(Uuid, i64)>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	let answer_rows = outcomes::rows_of(db, &build_ids).await?;
	let asks = outcomes::asks_of(db, &build_ids).await?;
	let rows = SupportTestBuildInstalls::find()
		.filter(support_test_build_installs::Column::TestBuildId.is_in(build_ids))
		.order_by_desc(support_test_build_installs::Column::UpdatedAt)
		.order_by_desc(support_test_build_installs::Column::Id)
		.all(db)
		.await?;
	let contact_ids: Vec<Uuid> = rows
		.iter()
		.map(|row| row.contact_id)
		.chain(answer_rows.iter().map(|row| row.contact_id))
		.collect();
	let contact_names: HashMap<Uuid, String> = if contact_ids.is_empty() {
		HashMap::new()
	} else {
		SupportContacts::find()
			.select_only()
			.columns([
				support_contacts::Column::Id,
				support_contacts::Column::DisplayName
			])
			.filter(support_contacts::Column::Id.is_in(contact_ids))
			.into_tuple::<(Uuid, String)>()
			.all(db)
			.await?
			.into_iter()
			.collect()
	};
	let mut installs: HashMap<Uuid, Vec<InstallView>> = HashMap::new();
	let mut holders: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
	let mut seen: HashSet<(Uuid, Uuid, Option<String>)> = HashSet::new();
	let mut reached_at: HashMap<Uuid, DateTime<FixedOffset>> = HashMap::new();
	for row in &rows {
		reached_at
			.entry(row.test_build_id)
			.and_modify(|at| *at = (*at).min(row.updated_at))
			.or_insert(row.updated_at);
	}
	for row in rows {
		if !seen.insert((row.test_build_id, row.contact_id, row.instance_id.clone())) {
			continue;
		}
		if row.action != SupportInstallAction::Removed {
			holders
				.entry(row.test_build_id)
				.or_default()
				.insert(row.contact_id);
		}
		installs
			.entry(row.test_build_id)
			.or_default()
			.push(InstallView {
				contact_name: contact_names.get(&row.contact_id).cloned(),
				contact_id: row.contact_id,
				instance_id: row.instance_id,
				instance_name: row.instance_name,
				action: row.action,
				reason: row.reason,
				updated_at: row.updated_at
			});
	}
	let mut answers: HashMap<Uuid, Vec<AnswerView>> = HashMap::new();
	for row in answer_rows {
		answers
			.entry(row.test_build_id)
			.or_default()
			.push(AnswerView {
				contact_name: contact_names.get(&row.contact_id).cloned(),
				contact_id: row.contact_id,
				outcome: row.outcome,
				previous_outcome: row.previous_outcome,
				channel: row.channel,
				updated_at: row.updated_at
			});
	}
	Ok(builds
		.into_iter()
		.map(|build| {
			let ticket = tickets.get(&build.ticket_id);
			let player = ticket.and_then(|ticket| players.get(&ticket.contact_id));
			let ask_channel = ticket.filter(|_| build.sent_at.is_some()).map(|ticket| {
				if player.is_some_and(|contact| contact.discord_user_id.is_some())
				{
					AskChannel::Discord
				} else if ticket.source == SupportChannel::Ingame {
					AskChannel::Game
				} else {
					AskChannel::Launcher
				}
			});
			let ask = asks.get(&build.id);
			let player_answered = player.is_some_and(|contact| {
				answers.get(&build.id).is_some_and(|rows| {
					rows.iter().any(|answer| answer.contact_id == contact.id)
				})
			});
			let (asks_at, asked_at) = match ask_channel {
				Some(AskChannel::Discord) => (
					ask.filter(|ask| {
						ask.asked_at.is_none()
							&& !build.bad
							&& build.released_at.is_none()
							&& !player_answered
					})
					.map(|ask| ask.first_downloaded_at + outcomes::ASK_AFTER),
					ask.and_then(|ask| ask.asked_at)
				),
				Some(_) => (None, reached_at.get(&build.id).copied()),
				None => (None, None)
			};
			let last_word = match (build.sent_at, last_messages.get(&build.ticket_id)) {
				(Some(sent), Some(row)) if row.created_at >= sent =>
					cipher.decrypt(&row.content).ok().map(|text| LastWord {
						name: player.map(|contact| contact.display_name.clone()),
						at: row.created_at,
						text: text.chars().take(LAST_WORD_CHARS).collect()
					}),
				_ => None
			};
			TestBuildView {
				ticket_number: ticket.map(|ticket| ticket.number),
				ticket_numbers: ticket.map(|ticket| ticket.number).into_iter().collect(),
				batch_id: build.batch_id,
				batch_tickets: build.batch_id.and_then(|id| batch_sizes.get(&id).copied()),
				batch_issue: None,
				contact_name: player.map(|contact| contact.display_name.clone()),
				contact_uuid: player
					.and_then(|contact| contact.user_id)
					.and_then(|id| uuids.get(&id))
					.copied()
					.filter(|_| !redacted),
				report: ticket.and_then(|ticket| {
					report(ticket, build.sent_at?, reopened.get(&ticket.id).copied())
				}),
				last_word,
				project_name: project_names.get(&build.project_id).cloned(),
				uploaded_by_name: build
					.uploaded_by
					.and_then(|id| uploaders.get(&id).cloned()),
				installs: installs.remove(&build.id).unwrap_or_default(),
				results: results(
					answers.get(&build.id).map(Vec::as_slice).unwrap_or_default(),
					holders.remove(&build.id).unwrap_or_default().into_iter()
				),
				answers: answers.remove(&build.id).unwrap_or_default(),
				id: build.id,
				ticket_id: build.ticket_id,
				project_id: build.project_id,
				label: build.label,
				file_name: build.file_name,
				sha256: build.sha256,
				size_bytes: build.size_bytes,
				uploaded_by: build.uploaded_by,
				target_version: build.target_version,
				target_set_at: build.target_set_at,
				mod_id: build.mod_id,
				bad: build.bad,
				bad_reason: build.bad_reason,
				released_at: build.released_at,
				created_at: build.created_at,
				expires_at: build.expires_at,
				sent_at: build.sent_at,
				ask_channel,
				asks_at,
				asked_at
			}
		})
		.collect())
}

fn results(answers: &[AnswerView], holders: impl Iterator<Item = Uuid>) -> BuildResults {
	let mut results = BuildResults::default();
	for answer in answers {
		match answer.outcome {
			SupportTestBuildOutcome::Fixed => results.fixed += 1,
			SupportTestBuildOutcome::StillBroken => results.still_broken += 1,
			SupportTestBuildOutcome::NewProblem => results.new_problem += 1
		}
	}
	let answered: HashSet<Uuid> = answers.iter().map(|answer| answer.contact_id).collect();
	let waiting: HashSet<Uuid> = holders.filter(|id| !answered.contains(id)).collect();
	results.no_answer = u32::try_from(waiting.len()).unwrap_or(u32::MAX);
	results
}

fn report(
	ticket: &support_tickets::Model,
	sent: DateTime<FixedOffset>,
	reopened: Option<DateTime<FixedOffset>>
) -> Option<BuildReport> {
	let resolved_fixed = ticket.resolved_at.filter(|_| {
		matches!(
			ticket.resolution,
			Some(SupportResolution::Fixed | SupportResolution::SelfResolved)
		)
	});
	let fixed = [ticket.says_solved_at, resolved_fixed]
		.into_iter()
		.flatten()
		.filter(|at| *at >= sent)
		.max();
	let broken = reopened.filter(|at| *at >= sent);
	match (fixed, broken) {
		(Some(fixed), Some(broken)) if broken > fixed => Some(BuildReport::StillBroken),
		(Some(_), _) => Some(BuildReport::Fixed),
		(None, Some(_)) => Some(BuildReport::StillBroken),
		(None, None) => None
	}
}

pub(super) async fn one(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	id: Uuid,
	redacted: bool
) -> Result<Option<TestBuildView>, DbErr> {
	let Some(build) = SupportTestBuilds::find_by_id(id).one(db).await? else {
		return Ok(None);
	};
	Ok(views(db, cipher, vec![build], redacted).await?.pop())
}

pub(super) fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createSupportTestBuild")
		.summary("Upload a test build to a ticket")
		.description(
			"Answers a pre-signed upload: PUT the file to `upload_url` with `headers` \
			 within an hour. Storage checks the SHA-256. Once the upload lands, the \
			 player gets a line with the build's download page, and `sent_at` is set. \
			 Uploads that never land are dropped after an hour. Only `.jar` and `.zip` \
			 files, at most 150 MB (`422 wrong_type`, `422 too_big`). `target_version` \
			 (plus `mod_id` for the OneClient bundles project) adds a release watch \
			 when the build is sent. Requires `SUPPORT_DEV` as a maintainer of \
			 `project_id`, read access to the ticket, and the project on the ticket \
			 (`422 wrong_project`). `409 closed` on a closed ticket."
		)
		.tag("support")
}

pub(super) fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportTestBuild")
		.summary("Mark a test build bad or set its fix version")
		.description(
			"`bad: true` marks the build bad and tells the player to remove it; it \
			 can't be undone. `target_version` (empty clears it) and `mod_id` set the \
			 release with the fix and replace the build's unfired release watch. `409 \
			 released` once that watch has fired. A build with a `batch_id` takes the \
			 change on every ticket of its batch: each sent copy tells its player and \
			 owner, and copies whose fix already shipped keep their fix version. Fix \
			 version: `SUPPORT_DEV` as a maintainer of the build's project. Marking \
			 bad: that or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

fn clean_text(value: Option<String>) -> Option<String> {
	value
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty())
}

pub(in crate::api::support) async fn project_on_ticket(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	project_id: Uuid
) -> Result<bool, DbErr> {
	if ticket.project_ids.contains(&project_id) {
		return Ok(true);
	}
	let linked = SupportTicketIssues::find()
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket.id))
		.filter(support_issues::Column::ProjectId.eq(project_id))
		.count(db)
		.await?;
	Ok(linked > 0)
}

pub(in crate::api::support) fn check_upload(
	label: &str,
	file_name: &str,
	size_bytes: i64,
	sha256: &str
) -> SupportResult<CheckedUpload> {
	let label = label.trim().to_owned();
	if label.is_empty() || label.chars().count() > MAX_LABEL {
		return Err(SupportError::invalid(
			"label is required and can be at most 128 characters"
		));
	}
	let file_name = attachments::clean_name(file_name);
	let Some(content_type) = content_type_for(&file_name) else {
		return Err(SupportError::unprocessable(
			"wrong_type",
			"Test builds must be .jar or .zip files"
		));
	};
	if size_bytes <= 0 {
		return Err(SupportError::invalid("size_bytes must be positive"));
	}
	if size_bytes > MAX_BUILD_BYTES {
		return Err(SupportError::unprocessable(
			"too_big",
			"Test builds can be at most 150 MB"
		));
	}
	let (Some(sha256), Some(checksum)) = (
		clean_sha256(sha256),
		clean_sha256(sha256).as_deref().and_then(checksum_header)
	) else {
		return Err(SupportError::invalid("sha256 must be 64 hex characters"));
	};
	Ok(CheckedUpload {
		label,
		file_name,
		size_bytes,
		sha256,
		content_type,
		checksum
	})
}

pub(in crate::api::support) async fn presign_upload(
	state: &ApiState,
	id: Uuid,
	key: &str,
	upload: &CheckedUpload
) -> SupportResult<BuildUpload> {
	let mut headers = HeaderMap::new();
	headers.insert(header::CONTENT_LENGTH, HeaderValue::from(upload.size_bytes));
	headers.insert(
		header::CONTENT_TYPE,
		HeaderValue::from_static(upload.content_type)
	);
	let checksum = HeaderValue::from_str(&upload.checksum)
		.map_err(|_| SupportError::invalid("sha256 must be 64 hex characters"))?;
	headers.insert(HeaderName::from_static(CHECKSUM_HEADER), checksum);
	let upload_url = state
		.s3_bucket
		.presign_put(
			key,
			UPLOAD_TTL.as_secs() as u32,
			Some(headers.clone()),
			None
		)
		.await?;
	Ok(BuildUpload {
		id,
		upload_url,
		headers: headers
			.iter()
			.filter_map(|(name, value)| {
				Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
			})
			.collect()
	})
}

pub(super) async fn create(
	State(state): State<ApiState>,
	StaffGate(staff): UploadGate,
	Json(body): Json<NewBuild>
) -> SupportResult<(StatusCode, Json<BuildUpload>)> {
	state.support_runtime.cipher()?;
	let db = &state.database;
	let upload =
		check_upload(&body.label, &body.file_name, body.size_bytes, &body.sha256)?;
	let project = SupportProjects::find_by_id(body.project_id)
		.one(db)
		.await?
		.filter(|project| !project.archived)
		.ok_or_else(|| SupportError::invalid("That project doesn't exist"))?;
	if !project.maintainer_ids.contains(&staff.user.id) {
		return Err(SupportError::Forbidden(
			"Only the project's maintainers can upload test builds"
		));
	}
	let ticket = tickets::by_id(db, body.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Read).await?;
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	if !project_on_ticket(db, &ticket, project.id).await? {
		return Err(SupportError::unprocessable(
			"wrong_project",
			"That project isn't on this ticket"
		));
	}
	let (target_version, mod_id) = match clean_text(body.target_version) {
		Some(version) => {
			let target = releases::target(db, project.id, body.mod_id, &version).await?;
			(Some(target.version), target.mod_id)
		}
		None => (None, None)
	};
	let id = Uuid::now_v7();
	let key = format!("support/builds/{}/{}", ticket.id.simple(), id.simple());
	let presigned = presign_upload(&state, id, &key, &upload).await?;
	let now = Utc::now().fixed_offset();
	SupportTestBuilds::insert(support_test_builds::ActiveModel {
		id: Set(id),
		ticket_id: Set(ticket.id),
		project_id: Set(project.id),
		label: Set(upload.label),
		s3_key: Set(key),
		file_name: Set(upload.file_name),
		sha256: Set(upload.sha256),
		size_bytes: Set(upload.size_bytes),
		uploaded_by: Set(Some(staff.user.id)),
		target_set_at: Set(target_version.is_some().then_some(now)),
		target_version: Set(target_version),
		mod_id: Set(mod_id),
		bad: Set(false),
		bad_reason: Set(None),
		released_at: Set(None),
		created_at: Set(now),
		expires_at: Set(link_expiry(now)),
		sent_at: Set(None),
		batch_id: Set(None)
	})
	.exec_without_returning(db)
	.await?;
	Ok((StatusCode::CREATED, Json(presigned)))
}

fn maintains_build(staff: &SupportStaff, project: &support_projects::Model) -> bool {
	staff.holds(perm::SUPPORT_DEV) && project.maintainer_ids.contains(&staff.user.id)
}

pub(super) async fn update(
	State(state): State<ApiState>,
	StaffGate(staff): UpdateGate,
	Path(path): Path<IdPath>,
	Json(body): Json<BuildUpdate>
) -> SupportResult<Json<TestBuildView>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let peek = SupportTestBuilds::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let project = SupportProjects::find_by_id(peek.project_id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let maintainer = maintains_build(&staff, &project);
	if !maintainer && !staff.full_view() {
		return Err(SupportError::NotFound);
	}
	let wants_bad = body.bad == Some(true);
	if body.bad == Some(false) && peek.bad {
		return Err(SupportError::invalid(
			"A bad test build can't be marked good again"
		));
	}
	if wants_bad && !maintainer && !staff.holds(perm::MANAGE_SUPPORT) {
		return Err(SupportError::Forbidden(
			"Only the project's maintainers or MANAGE_SUPPORT can mark a test build bad"
		));
	}
	let bad_reason = clean_text(body.bad_reason);
	if bad_reason
		.as_ref()
		.is_some_and(|reason| reason.chars().count() > MAX_BAD_REASON)
	{
		return Err(SupportError::unprocessable(
			"too_long",
			"bad_reason can be at most 1,000 characters"
		));
	}
	let wants_target = body.target_version.is_some() || body.mod_id.is_some();
	if wants_target && !maintainer {
		return Err(SupportError::Forbidden(
			"Only the project's maintainers can set a test build's fix version"
		));
	}
	let target = if wants_target {
		let version = match body.target_version {
			Some(version) => clean_text(Some(version)),
			None => peek.target_version.clone()
		};
		match version {
			Some(version) => {
				let mod_id = clean_text(body.mod_id).or_else(|| peek.mod_id.clone());
				let target = releases::target(db, project.id, mod_id, &version).await?;
				Some((Some(target.version), target.mod_id))
			}
			None => Some((None, None))
		}
	} else {
		None
	};
	let change = BuildChange {
		wants_bad,
		bad_reason,
		target
	};
	let mut ids = vec![path.id];
	if let Some(batch_id) = peek.batch_id {
		let siblings: Vec<Uuid> = SupportTestBuilds::find()
			.select_only()
			.column(support_test_builds::Column::Id)
			.filter(support_test_builds::Column::BatchId.eq(batch_id))
			.filter(support_test_builds::Column::Id.ne(path.id))
			.into_tuple()
			.all(db)
			.await?;
		ids.extend(siblings);
	}
	ids.sort();
	let txn = db.begin().await?;
	let mut applied = Vec::with_capacity(ids.len());
	for id in ids {
		let primary = id == path.id;
		if let Some(done) =
			apply_change(&txn, cipher, &staff, &project, id, &change, primary).await?
		{
			applied.push(done);
		}
	}
	txn.commit().await?;
	for done in &applied {
		after_change(&state, &staff, &project, done).await;
	}
	one(db, cipher, path.id, !staff.full_view())
		.await?
		.map(Json)
		.ok_or(SupportError::NotFound)
}

struct BuildChange {
	wants_bad: bool,
	bad_reason: Option<String>,
	target: Option<(Option<String>, Option<String>)>
}

struct AppliedChange {
	ticket: support_tickets::Model,
	build: support_test_builds::Model,
	delivered: Option<Delivered>,
	marked_bad: bool,
	target_changed: bool,
	watched: bool
}

async fn apply_change(
	txn: &DatabaseTransaction,
	cipher: &MessageCipher,
	staff: &SupportStaff,
	project: &support_projects::Model,
	build_id: Uuid,
	change: &BuildChange,
	primary: bool
) -> SupportResult<Option<AppliedChange>> {
	let Some(peek) = SupportTestBuilds::find_by_id(build_id).one(txn).await? else {
		return if primary {
			Err(SupportError::NotFound)
		} else {
			Ok(None)
		};
	};
	let ticket = releases::lock_ticket(txn, peek.ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	if primary && ticket.category.as_deref() == Some(APPEAL) && !staff.sees_appeals() {
		return Err(SupportError::NotFound);
	}
	let build = SupportTestBuilds::find_by_id(build_id)
		.filter(support_test_builds::Column::TicketId.eq(ticket.id))
		.lock_exclusive()
		.one(txn)
		.await?
		.ok_or_else(|| {
			SupportError::conflict(
				"moved",
				"This test build moved to another ticket. Try again."
			)
		})?;
	let mut active: support_test_builds::ActiveModel = build.clone().into();
	let mut target_changed = false;
	if let Some((version, mod_id)) = change.target.clone()
		&& (version != build.target_version || mod_id != build.mod_id)
	{
		let fired = SupportReleaseWatches::find()
			.filter(support_release_watches::Column::TestBuildId.eq(build.id))
			.filter(support_release_watches::Column::FiredAt.is_not_null())
			.count(txn)
			.await?;
		let shipped = build.released_at.is_some() || fired > 0;
		if shipped && primary {
			return Err(SupportError::conflict(
				"released",
				"This test build's fix has already shipped, so its fix version can't \
				 change"
			));
		}
		if !shipped {
			SupportReleaseWatches::delete_many()
				.filter(support_release_watches::Column::TestBuildId.eq(build.id))
				.filter(support_release_watches::Column::FiredAt.is_null())
				.exec(txn)
				.await?;
			active.target_set_at = Set(version.is_some().then(|| Utc::now().fixed_offset()));
			active.target_version = Set(version);
			active.mod_id = Set(mod_id);
			target_changed = true;
		}
	}
	let marked_bad = change.wants_bad && !build.bad;
	if marked_bad || (build.bad && change.bad_reason.is_some()) {
		active.bad = Set(true);
		active.bad_reason = Set(change.bad_reason.clone().or(build.bad_reason.clone()));
	}
	let updated = active.update(txn).await?;
	let watch = if target_changed && updated.sent_at.is_some() {
		add_build_watch(
			txn,
			&ticket,
			&updated,
			project.clone(),
			Some(staff.user.id)
		)
		.await?
	} else {
		None
	};
	let delivered = if marked_bad && updated.sent_at.is_some() {
		let ids = match &updated.mod_id {
			Some(id) => vec![id.clone()],
			None => project.mod_ids.clone()
		};
		let info = open_json(cipher, ticket.client_info.clone()).ok().flatten();
		let summary = open_json(cipher, ticket.log_summary.clone()).ok().flatten();
		let version = recorded_version(info.as_ref(), summary.as_ref(), &ids);
		let text =
			copy::test_build_bad(&updated.file_name, &project.name, version.as_deref());
		Some(deliver_any_age(txn, cipher, ticket.clone(), &text).await?)
	} else {
		None
	};
	if target_changed || marked_bad {
		events::write(
			txn,
			ticket.id,
			Some(staff.user.id),
			EVENT,
			json!({
				"action": "updated",
				"test_build_id": updated.id,
				"label": updated.label,
				"bad": marked_bad,
				"target_version": target_changed.then_some(&updated.target_version),
				"mod_id": target_changed.then_some(&updated.mod_id),
				"watch_id": watch.as_ref().map(|watch| watch.id),
			})
		)
		.await?;
	}
	Ok(Some(AppliedChange {
		ticket,
		build: updated,
		delivered,
		marked_bad,
		target_changed,
		watched: watch.is_some()
	}))
}

async fn after_change(
	state: &ApiState,
	staff: &SupportStaff,
	project: &support_projects::Model,
	done: &AppliedChange
) {
	match &done.delivered {
		Some(delivered) => after_deliver(state, delivered).await,
		None => state.support_runtime.staff_events().ticket_updated(&done.ticket)
	}
	if done.marked_bad {
		notify_owner(state, &done.ticket, staff.user.id, &done.build.label);
	}
	if (done.marked_bad || done.target_changed) && done.build.sent_at.is_some() {
		announce_updated(state, done.build.id).await;
	}
	if done.watched && project.release_source == SOURCE_SELF {
		releases::kick(state, project.id);
	}
}
