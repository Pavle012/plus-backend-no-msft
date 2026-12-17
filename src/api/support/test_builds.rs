use std::{collections::HashMap, slice::from_ref, time::Duration};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with}
	},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
	response::Html
};
use base64::{
	Engine as _,
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportInstallAction, SupportWatchSource},
	support_projects,
	support_release_watches,
	support_test_build_installs,
	support_test_builds,
	support_tickets
};
use hmac::{Hmac, Mac};
use s3::{Bucket, error::S3Error};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		SupportRuntime,
		attachments,
		contacts,
		copy,
		events,
		outcomes,
		player::{self, SupportPlayer},
		push::{Audience, PushKind},
		realtime::{self, SupportPacketTestBuild},
		releases::{self, NewWatch, SOURCE_SELF, Target, after_deliver, deliver_any_age},
		staff::{access::owner_of, views::user_names},
		tickets,
		tracker::{batch_delivered, batch_failed, batch_skipped, delivery_skip}
	},
	v0::websocket::structs::ClientBoundPacket
};

pub(super) const MAX_BUILD_BYTES: i64 = 150 * 1024 * 1024;
pub(super) const UPLOAD_TTL: Duration = Duration::from_secs(60 * 60);
pub(super) const EVENT: &str = "test_build";
const LINK_DAYS: i64 = 30;
const DOWNLOAD_TTL_SECS: u32 = 5 * 60;
const SEND_EVERY: Duration = Duration::from_secs(10);
const SEND_BATCH: u64 = 100;
const MAX_INSTANCE_ID: usize = 128;
const PAGE: &str = include_str!("pages/build.html");

#[derive(Debug, Deserialize, JsonSchema)]
struct TicketPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BuildPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PageQuery {
	#[serde(default)]
	t: String
}

#[derive(Debug, Serialize, JsonSchema)]
struct TestBuildList {
	items: Vec<SupportPacketTestBuild>
}

#[derive(Debug, Serialize, JsonSchema)]
struct DownloadLink {
	url: String
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ReportedAction {
	Installed,
	Removed
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ReportedReason {
	Player,
	Released,
	Bad
}

impl ReportedReason {
	fn as_str(self) -> &'static str {
		match self {
			Self::Player => "player",
			Self::Released => "released",
			Self::Bad => "bad"
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct InstallReport {
	instance_id: String,
	#[serde(default)]
	instance_name: Option<String>,
	action: ReportedAction,
	reason: Option<ReportedReason>
}

#[derive(Debug, Serialize, JsonSchema)]
struct BuildPage {
	file_name: String,
	label: String,
	project: String,
	sha256: String,
	size_bytes: i64,
	uploaded_by_name: Option<String>,
	ticket_number: i64,
	expires_at: DateTime<FixedOffset>,
	bad: bool
}

fn page_message(build: &support_test_builds::Model) -> String {
	format!(
		"test_build:{}:{}",
		build.id.simple(),
		build.expires_at.timestamp_micros()
	)
}

fn page_token(key: &[u8], build: &support_test_builds::Model) -> Option<String> {
	let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
	mac.update(page_message(build).as_bytes());
	Some(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn token_matches(key: &[u8], build: &support_test_builds::Model, token: &str) -> bool {
	let Ok(given) = URL_SAFE_NO_PAD.decode(token.trim()) else {
		return false;
	};
	let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else {
		return false;
	};
	mac.update(page_message(build).as_bytes());
	mac.verify_slice(&given).is_ok()
}

fn page_url(
	runtime: &SupportRuntime,
	build: &support_test_builds::Model
) -> Option<String> {
	let base = runtime.public_url();
	if base.is_empty() {
		return None;
	}
	let token = page_token(runtime.token_key(), build)?;
	Some(format!(
		"{base}/support/builds/{}?t={token}",
		build.id.simple()
	))
}

pub(super) fn content_type_for(file_name: &str) -> Option<&'static str> {
	match attachments::extension(file_name).as_deref() {
		Some("jar") => Some("application/java-archive"),
		Some("zip") => Some("application/zip"),
		_ => None
	}
}

pub(super) fn clean_sha256(value: &str) -> Option<String> {
	let value = value.trim().to_ascii_lowercase();
	(value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
		.then_some(value)
}

pub(super) fn checksum_header(sha256: &str) -> Option<String> {
	let bytes = (0..sha256.len())
		.step_by(2)
		.map(|at| {
			sha256
				.get(at..at + 2)
				.and_then(|pair| u8::from_str_radix(pair, 16).ok())
		})
		.collect::<Option<Vec<u8>>>()?;
	(bytes.len() == 32).then(|| STANDARD.encode(bytes))
}

fn header_safe(file_name: &str) -> String {
	file_name
		.chars()
		.map(|character| {
			if character.is_ascii_graphic() && character != '"' && character != '\\' {
				character
			} else {
				'_'
			}
		})
		.collect()
}

pub(super) enum Delivery {
	Sent,
	Skipped(&'static str),
	NotSent
}

pub(super) fn link_expiry(now: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
	now + TimeDelta::days(LINK_DAYS)
}

fn usable(build: &support_test_builds::Model, now: DateTime<Utc>) -> SupportResult<()> {
	if build.bad {
		return Err(SupportError::gone(
			"bad",
			"This test build has a problem, so it can't be downloaded anymore."
		));
	}
	if build.expires_at.with_timezone(&Utc) <= now {
		return Err(expired());
	}
	Ok(())
}

fn expired() -> SupportError {
	SupportError::gone("expired", "This test build link has expired.")
}

fn mod_version(entries: Option<&Value>, ids: &[String]) -> Option<String> {
	entries?.as_array()?.iter().find_map(|entry| {
		let id = entry.get("id")?.as_str()?.trim();
		if !ids.iter().any(|wanted| wanted.eq_ignore_ascii_case(id)) {
			return None;
		}
		entry
			.get("version")?
			.as_str()
			.map(str::trim)
			.filter(|version| !version.is_empty())
			.map(str::to_owned)
	})
}

pub(super) fn recorded_version(
	client_info: Option<&Value>,
	log_summary: Option<&Value>,
	ids: &[String]
) -> Option<String> {
	if ids.is_empty() {
		return None;
	}
	mod_version(client_info.and_then(|info| info.get("polyfrost_mods")), ids).or_else(
		|| {
			let mods = log_summary?.get("mods")?;
			["polyfrost", "bundled", "player_added"]
				.iter()
				.find_map(|group| mod_version(mods.get(*group), ids))
		}
	)
}

async fn views(
	db: &impl ConnectionTrait,
	runtime: &SupportRuntime,
	builds: Vec<support_test_builds::Model>
) -> Result<Vec<SupportPacketTestBuild>, DbErr> {
	if builds.is_empty() {
		return Ok(Vec::new());
	}
	let project_ids: Vec<Uuid> = builds.iter().map(|build| build.project_id).collect();
	let projects: HashMap<Uuid, String> = SupportProjects::find()
		.filter(support_projects::Column::Id.is_in(project_ids))
		.all(db)
		.await?
		.into_iter()
		.map(|project| (project.id, project.name))
		.collect();
	let uploaders =
		user_names(db, builds.iter().filter_map(|build| build.uploaded_by)).await?;
	let build_ids: Vec<Uuid> = builds.iter().map(|build| build.id).collect();
	let answers = outcomes::of_builds(db, &build_ids).await?;
	let reached = outcomes::reached(db, &build_ids).await?;
	Ok(builds
		.into_iter()
		.map(|build| SupportPacketTestBuild {
			outcome: answers.get(&build.id).copied(),
			asks_outcome: !build.bad
				&& build.released_at.is_none()
				&& reached.contains(&build.id),
			page_url: page_url(runtime, &build),
			project: projects.get(&build.project_id).cloned().unwrap_or_default(),
			uploaded_by_name: build
				.uploaded_by
				.and_then(|id| uploaders.get(&id).cloned()),
			id: build.id,
			label: build.label,
			project_id: build.project_id,
			file_name: build.file_name,
			sha256: build.sha256,
			size_bytes: build.size_bytes,
			bad: build.bad,
			bad_reason: build.bad_reason,
			released_at: build.released_at,
			expires_at: build.expires_at,
			target_version: build.target_version,
			sent_at: build.sent_at,
			created_at: build.created_at
		})
		.collect())
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportTicketTestBuilds")
		.summary("Test builds on one of the player's tickets")
		.description(
			"Newest first, bad and expired ones included. `project` is the project's \
			 name. `page_url` opens the build's download page; it stops working at \
			 `expires_at`. `target_version` stays null until the maintainer sets the \
			 release with the fix. `outcome` is the player's answer to \"Did the test \
			 build fix it?\" (`fixed`, `still_broken`, `new_problem`) or null. \
			 `asks_outcome` is true once the build was installed or downloaded, while \
			 it isn't bad or released: show the question then. \
			 `SupportTestBuildUpdated` carries the same shape."
		)
		.tag("support")
}

fn download_doc(op: TransformOperation) -> TransformOperation {
	op.id("downloadSupportTestBuild")
		.summary("A short-lived download link for a test build")
		.description(
			"For the launcher's install. The link works for 5 minutes. Only for builds \
			 on the player's own tickets. `410 expired` after `expires_at` or once the \
			 fix has shipped, `410 bad` once the build is marked bad."
		)
		.tag("support")
}

fn installs_doc(op: TransformOperation) -> TransformOperation {
	op.id("reportSupportTestBuildInstall")
		.summary("Report a test build install or removal")
		.description(
			"The launcher calls this after each install, removal or revert. \
			 `instance_id` is the launcher's own instance ID, never a path, and \
			 `instance_name` its optional display name (at most 128 characters). The \
			 latest report per player and instance is what the Test builds page shows. \
			 Only for builds on the player's own tickets; still allowed after \
			 `expires_at`."
		)
		.tag("support")
}

fn page_doc(op: TransformOperation) -> TransformOperation {
	op.summary("Support test build page").tag("support-pages")
}

fn page_info_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportBuildPage")
		.summary("What the test build page shows")
		.description("`410 expired` once the link has expired or the token is bad.")
		.tag("support-pages")
}

fn page_download_doc(op: TransformOperation) -> TransformOperation {
	op.id("downloadSupportBuildPage")
		.summary("The Download button on the test build page")
		.description(
			"Records a `downloaded` row for the ticket's player and answers a \
			 short-lived download link. `410 expired` once the link has expired or the \
			 token is bad, `410 bad` once the build is marked bad."
		)
		.tag("support-pages")
}

async fn list(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<TestBuildList>> {
	let ready = player::ready(&state, &player).await?;
	let db = &state.database;
	let ticket = player::own_ticket(db, &ready.contact, path.id).await?;
	let builds = SupportTestBuilds::find()
		.filter(support_test_builds::Column::TicketId.eq(ticket.id))
		.filter(support_test_builds::Column::SentAt.is_not_null())
		.order_by_desc(support_test_builds::Column::CreatedAt)
		.all(db)
		.await?;
	Ok(Json(TestBuildList {
		items: views(db, &state.support_runtime, builds).await?
	}))
}

pub(super) async fn view(
	state: &ApiState,
	build: support_test_builds::Model
) -> Result<Option<SupportPacketTestBuild>, DbErr> {
	Ok(views(&state.database, &state.support_runtime, vec![build])
		.await?
		.pop())
}

async fn own_build(
	state: &ApiState,
	player: &SupportPlayer,
	id: Uuid
) -> SupportResult<support_test_builds::Model> {
	let ready = player::ready(state, player).await?;
	let db = &state.database;
	let build = SupportTestBuilds::find_by_id(id)
		.filter(support_test_builds::Column::SentAt.is_not_null())
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	player::own_ticket(db, &ready.contact, build.ticket_id).await?;
	Ok(build)
}

async fn presigned(
	bucket: &Bucket,
	build: &support_test_builds::Model
) -> SupportResult<String> {
	let mut queries = HashMap::new();
	queries.insert(
		"response-content-disposition".to_owned(),
		format!("attachment; filename=\"{}\"", header_safe(&build.file_name))
	);
	queries.insert(
		"response-content-type".to_owned(),
		content_type_for(&build.file_name)
			.unwrap_or("application/octet-stream")
			.to_owned()
	);
	Ok(bucket
		.presign_get(&build.s3_key, DOWNLOAD_TTL_SECS, Some(queries))
		.await?)
}

async fn download(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<BuildPath>
) -> SupportResult<Json<DownloadLink>> {
	let build = own_build(&state, &player, path.id).await?;
	usable(&build, Utc::now())?;
	let url = presigned(&state.s3_bucket, &build).await?;
	outcomes::record_download(&state.database, build.id).await?;
	Ok(Json(DownloadLink { url }))
}

async fn record(
	db: &impl TransactionTrait,
	build_id: Uuid,
	contact_id: Uuid,
	user_id: Option<i32>,
	instance: Option<(String, Option<String>)>,
	action: SupportInstallAction,
	reason: Option<&str>
) -> Result<(), DbErr> {
	let (instance_id, instance_name) = instance.unzip();
	let instance_name = instance_name.flatten();
	let txn = db.begin().await?;
	let mut stale = SupportTestBuildInstalls::delete_many()
		.filter(support_test_build_installs::Column::TestBuildId.eq(build_id))
		.filter(support_test_build_installs::Column::ContactId.eq(contact_id));
	stale = match &instance_id {
		Some(instance) => stale.filter(
			support_test_build_installs::Column::InstanceId.eq(instance.as_str())
		),
		None => stale.filter(support_test_build_installs::Column::InstanceId.is_null())
	};
	stale.exec(&txn).await?;
	SupportTestBuildInstalls::insert(support_test_build_installs::ActiveModel {
		test_build_id: Set(build_id),
		contact_id: Set(contact_id),
		user_id: Set(user_id),
		instance_id: Set(instance_id),
		instance_name: Set(instance_name),
		action: Set(action),
		reason: Set(reason.map(str::to_owned)),
		updated_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	})
	.exec_without_returning(&txn)
	.await?;
	txn.commit().await
}

async fn report_install(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Path(path): Path<BuildPath>,
	Json(body): Json<InstallReport>
) -> SupportResult<StatusCode> {
	let instance_id = body.instance_id.trim();
	if instance_id.is_empty()
		|| instance_id.chars().count() > MAX_INSTANCE_ID
		|| instance_id.contains(['/', '\\'])
		|| instance_id.chars().any(char::is_control)
	{
		return Err(SupportError::invalid(
			"instance_id must be the launcher's instance ID, at most 128 characters"
		));
	}
	let instance_name = body
		.instance_name
		.as_deref()
		.map(str::trim)
		.filter(|name| !name.is_empty())
		.map(str::to_owned);
	if instance_name.as_deref().is_some_and(|name| {
		name.chars().count() > MAX_INSTANCE_ID || name.chars().any(char::is_control)
	}) {
		return Err(SupportError::invalid(
			"instance_name can be at most 128 characters on one line"
		));
	}
	let build = own_build(&state, &player, path.id).await?;
	let ready = player::ready(&state, &player).await?;
	let action = match body.action {
		ReportedAction::Installed => SupportInstallAction::Installed,
		ReportedAction::Removed => SupportInstallAction::Removed
	};
	record(
		&state.database,
		build.id,
		ready.contact.id,
		Some(player.user.id),
		Some((instance_id.to_owned(), instance_name)),
		action,
		body.reason.map(ReportedReason::as_str)
	)
	.await?;
	announce_updated(&state, build.id).await;
	Ok(StatusCode::NO_CONTENT)
}

async fn page() -> Html<&'static str> { Html(PAGE) }

async fn page_build(
	state: &ApiState,
	id: Uuid,
	token: &str
) -> SupportResult<(support_test_builds::Model, support_tickets::Model)> {
	let db = &state.database;
	let build = SupportTestBuilds::find_by_id(id)
		.filter(support_test_builds::Column::SentAt.is_not_null())
		.one(db)
		.await?
		.filter(|build| token_matches(state.support_runtime.token_key(), build, token))
		.ok_or_else(expired)?;
	let ticket = tickets::by_id(db, build.ticket_id)
		.await?
		.ok_or_else(expired)?;
	Ok((build, ticket))
}

async fn page_info(
	State(state): State<ApiState>,
	Path(path): Path<BuildPath>,
	Query(query): Query<PageQuery>
) -> SupportResult<Json<BuildPage>> {
	let (build, ticket) = page_build(&state, path.id, &query.t).await?;
	if build.expires_at.with_timezone(&Utc) <= Utc::now() {
		return Err(expired());
	}
	let db = &state.database;
	let project = SupportProjects::find_by_id(build.project_id)
		.one(db)
		.await?
		.map(|project| project.name)
		.unwrap_or_default();
	let uploaded_by_name = match build.uploaded_by {
		Some(id) => user_names(db, [id]).await?.remove(&id),
		None => None
	};
	Ok(Json(BuildPage {
		file_name: build.file_name,
		label: build.label,
		project,
		sha256: build.sha256,
		size_bytes: build.size_bytes,
		uploaded_by_name,
		ticket_number: ticket.number,
		expires_at: build.expires_at,
		bad: build.bad
	}))
}

async fn page_download(
	State(state): State<ApiState>,
	Path(path): Path<BuildPath>,
	Query(query): Query<PageQuery>
) -> SupportResult<Json<DownloadLink>> {
	let (build, ticket) = page_build(&state, path.id, &query.t).await?;
	usable(&build, Utc::now())?;
	let user_id = contacts::by_id(&state.database, ticket.contact_id)
		.await?
		.and_then(|contact| contact.user_id);
	let url = presigned(&state.s3_bucket, &build).await?;
	record(
		&state.database,
		build.id,
		ticket.contact_id,
		user_id,
		None,
		SupportInstallAction::Downloaded,
		None
	)
	.await?;
	outcomes::record_download(&state.database, build.id).await?;
	announce_updated(&state, build.id).await;
	Ok(Json(DownloadLink { url }))
}

async fn announce(state: &ApiState, build_id: Uuid) -> Result<(), DbErr> {
	let db = &state.database;
	let Some(build) = SupportTestBuilds::find_by_id(build_id)
		.filter(support_test_builds::Column::SentAt.is_not_null())
		.one(db)
		.await?
	else {
		return Ok(());
	};
	let Some(ticket) = tickets::by_id(db, build.ticket_id).await? else {
		return Ok(());
	};
	state
		.support_runtime
		.staff_events()
		.test_build_updated(&ticket, &build);
	let Some(user_id) = contacts::by_id(db, ticket.contact_id)
		.await?
		.and_then(|contact| contact.user_id)
	else {
		return Ok(());
	};
	let Some(user) = User::find_by_id(user_id).one(db).await? else {
		return Ok(());
	};
	let Some(view) = views(db, &state.support_runtime, vec![build]).await?.pop() else {
		return Ok(());
	};
	realtime::to_player(state, user.minecraft_uuid, || {
		ClientBoundPacket::SupportTestBuildUpdated {
			ticket_id: ticket.id,
			test_build: view.clone()
		}
	})
	.await;
	Ok(())
}

pub(super) async fn announce_updated(state: &ApiState, build_id: Uuid) {
	if let Err(error) = announce(state, build_id).await {
		tracing::warn!(%error, %build_id, "couldn't send a test build update");
	}
}

pub(super) fn notify_owner(
	state: &ApiState,
	ticket: &support_tickets::Model,
	actor: i32,
	label: &str
) {
	if let Some(owner) = owner_of(ticket).filter(|owner| *owner != actor) {
		state.support_runtime.push().ticket(
			Audience::User(owner),
			PushKind::OwnerReply,
			ticket,
			Some(format!("Test build {label} was marked bad."))
		);
	}
}

pub(super) async fn add_build_watch(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	build: &support_test_builds::Model,
	project: support_projects::Model,
	actor: Option<i32>
) -> Result<Option<support_release_watches::Model>, DbErr> {
	let Some(version) = build.target_version.clone() else {
		return Ok(None);
	};
	releases::add_watch(db, ticket, NewWatch {
		target: Target {
			project,
			mod_id: build.mod_id.clone(),
			version
		},
		message: None,
		source: SupportWatchSource::TestBuild,
		actor,
		agent_run_id: None,
		test_build_id: Some(build.id)
	})
	.await
	.map(Some)
}

pub(super) async fn unshared_keys(
	db: &impl ConnectionTrait,
	ticket_ids: Vec<Uuid>
) -> Result<Vec<String>, DbErr> {
	if ticket_ids.is_empty() {
		return Ok(Vec::new());
	}
	SupportTestBuilds::find()
		.select_only()
		.column(support_test_builds::Column::S3Key)
		.distinct()
		.filter(support_test_builds::Column::TicketId.is_in(ticket_ids.clone()))
		.filter(Expr::cust_with_values(
			"NOT EXISTS (SELECT 1 FROM support_test_builds o WHERE o.s3_key = \
			 support_test_builds.s3_key AND NOT (o.ticket_id = ANY($1)))",
			[ticket_ids]
		))
		.into_tuple()
		.all(db)
		.await
}

pub(in crate::api) fn spawn_test_build_sender(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(SEND_EVERY);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			if let Err(error) = send_uploaded(&state).await {
				tracing::warn!(error = %error, "couldn't check test build uploads");
			}
		}
	});
}

async fn uploaded(bucket: &Bucket, build: &support_test_builds::Model) -> Option<bool> {
	match bucket.head_object(&build.s3_key).await {
		Ok((head, 200)) => Some(head.content_length == Some(build.size_bytes)),
		Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => None,
		Err(error) => {
			tracing::warn!(error = %error, "couldn't check a test build upload");
			None
		}
	}
}

async fn drop_unsent(
	state: &ApiState,
	build: &support_test_builds::Model
) -> Result<(), DbErr> {
	let shared = SupportTestBuilds::find()
		.filter(support_test_builds::Column::S3Key.eq(build.s3_key.clone()))
		.filter(support_test_builds::Column::Id.ne(build.id))
		.filter(support_test_builds::Column::SentAt.is_not_null())
		.count(&state.database)
		.await?;
	if shared == 0 {
		attachments::remove_objects(&state.s3_bucket, from_ref(&build.s3_key)).await;
	}
	SupportTestBuilds::delete_many()
		.filter(support_test_builds::Column::Id.eq(build.id))
		.filter(support_test_builds::Column::SentAt.is_null())
		.exec(&state.database)
		.await?;
	if let Some(batch_id) = build.batch_id {
		batch_failed(&state.database, batch_id, build.ticket_id, shared > 0).await?;
	}
	Ok(())
}

async fn drop_unused_object(state: &ApiState, key: &str) -> Result<(), DbErr> {
	let users = SupportTestBuilds::find()
		.filter(support_test_builds::Column::S3Key.eq(key))
		.count(&state.database)
		.await?;
	if users == 0 {
		attachments::remove_objects(&state.s3_bucket, &[key.to_owned()]).await;
	}
	Ok(())
}

async fn send_uploaded(state: &ApiState) -> SupportResult<()> {
	let cutoff = Utc::now() - TimeDelta::from_std(UPLOAD_TTL).unwrap_or_default();
	let keys: Vec<String> = SupportTestBuilds::find()
		.select_only()
		.column(support_test_builds::Column::S3Key)
		.filter(support_test_builds::Column::SentAt.is_null())
		.group_by(support_test_builds::Column::S3Key)
		.order_by_asc(Expr::col(support_test_builds::Column::CreatedAt).min())
		.limit(SEND_BATCH)
		.into_tuple()
		.all(&state.database)
		.await?;
	if keys.is_empty() {
		return Ok(());
	}
	let pending = SupportTestBuilds::find()
		.filter(support_test_builds::Column::SentAt.is_null())
		.filter(support_test_builds::Column::S3Key.is_in(keys))
		.order_by_asc(support_test_builds::Column::CreatedAt)
		.all(&state.database)
		.await?;
	let mut checked: HashMap<String, Option<bool>> = HashMap::new();
	for build in pending {
		if build.created_at.with_timezone(&Utc) <= cutoff {
			drop_unsent(state, &build).await?;
			continue;
		}
		if build.bad {
			continue;
		}
		let found = match checked.get(&build.s3_key) {
			Some(found) => *found,
			None => {
				let found = uploaded(&state.s3_bucket, &build).await;
				checked.insert(build.s3_key.clone(), found);
				found
			}
		};
		match found {
			Some(true) =>
				if let Err(error) = send(state, build.id).await {
					tracing::warn!(error = %error, build_id = %build.id, "couldn't send a test build");
				},
			Some(false) => {
				tracing::warn!(build_id = %build.id, "a test build upload has the wrong size");
				drop_unsent(state, &build).await?;
			}
			None => {}
		}
	}
	Ok(())
}

pub(super) async fn send(state: &ApiState, build_id: Uuid) -> SupportResult<Delivery> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let Some(peek) = SupportTestBuilds::find_by_id(build_id).one(db).await? else {
		return Ok(Delivery::NotSent);
	};
	let txn = db.begin().await?;
	let Some(ticket) = releases::lock_ticket(&txn, peek.ticket_id).await? else {
		return Ok(Delivery::NotSent);
	};
	let Some(build) = SupportTestBuilds::find_by_id(build_id)
		.filter(support_test_builds::Column::TicketId.eq(ticket.id))
		.filter(support_test_builds::Column::SentAt.is_null())
		.filter(support_test_builds::Column::Bad.eq(false))
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(Delivery::NotSent);
	};
	if let Some(batch_id) = build.batch_id
		&& let Some(reason) = delivery_skip(&txn, &ticket).await?
	{
		SupportTestBuilds::delete_many()
			.filter(support_test_builds::Column::Id.eq(build.id))
			.filter(support_test_builds::Column::SentAt.is_null())
			.exec(&txn)
			.await?;
		txn.commit().await?;
		drop_unused_object(state, &build.s3_key).await?;
		batch_skipped(db, batch_id, ticket.id, reason).await?;
		return Ok(Delivery::Skipped(reason));
	}
	let now = Utc::now().fixed_offset();
	let mut active: support_test_builds::ActiveModel = build.into();
	active.sent_at = Set(Some(now));
	active.expires_at = Set(link_expiry(now));
	let build = active.update(&txn).await?;
	let project = SupportProjects::find_by_id(build.project_id)
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	let self_hosted = project.release_source == SOURCE_SELF;
	let watch =
		add_build_watch(&txn, &ticket, &build, project, build.uploaded_by).await?;
	let name = match build.uploaded_by {
		Some(id) => user_names(&txn, [id]).await?.remove(&id),
		None => None
	}
	.unwrap_or_else(|| copy::TEST_BUILD_TEAM.to_owned());
	let text = copy::test_build_sent(
		&name,
		&build.file_name,
		page_url(&state.support_runtime, &build).as_deref()
	);
	let delivered = deliver_any_age(&txn, cipher, ticket.clone(), &text).await?;
	events::write(
		&txn,
		ticket.id,
		build.uploaded_by,
		EVENT,
		json!({
			"action": "sent",
			"test_build_id": build.id,
			"label": build.label,
			"file_name": build.file_name,
			"project_id": build.project_id,
			"target_version": build.target_version,
			"mod_id": build.mod_id,
			"watch_id": watch.as_ref().map(|watch| watch.id),
		})
	)
	.await?;
	txn.commit().await?;
	if let Some(batch_id) = build.batch_id
		&& let Err(error) = batch_delivered(db, batch_id, ticket.id).await
	{
		tracing::warn!(%error, build_id = %build.id, "couldn't record a test build delivery on its send");
	}
	after_deliver(state, &delivered).await;
	announce_updated(state, build.id).await;
	if self_hosted && watch.is_some() {
		releases::kick(state, build.project_id);
	}
	Ok(Delivery::Sent)
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/support/tickets/{id}/test-builds",
			get_with(list, list_doc)
		)
		.api_route(
			"/support/test-builds/{id}/download",
			get_with(download, download_doc)
		)
		.api_route(
			"/support/test-builds/{id}/installs",
			post_with(report_install, installs_doc)
		)
}

pub(super) fn public_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/support/builds/{id}", get_with(page, page_doc))
		.api_route(
			"/support/builds/{id}/info",
			get_with(page_info, page_info_doc)
		)
		.api_route(
			"/support/builds/{id}/download",
			post_with(page_download, page_download_doc)
		)
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, Utc};
	use entities::support_test_builds;
	use serde_json::json;
	use uuid::Uuid;

	use super::{
		checksum_header,
		clean_sha256,
		header_safe,
		page_token,
		recorded_version,
		token_matches
	};

	fn build(expires_micros: i64) -> support_test_builds::Model {
		support_test_builds::Model {
			id: Uuid::from_u128(1),
			ticket_id: Uuid::from_u128(2),
			project_id: Uuid::from_u128(3),
			label: "polydium-test1".to_owned(),
			s3_key: "support/builds/1".to_owned(),
			file_name: "polydium.jar".to_owned(),
			sha256: "00".to_owned(),
			size_bytes: 1,
			uploaded_by: None,
			target_version: None,
			mod_id: None,
			bad: false,
			bad_reason: None,
			released_at: None,
			created_at: DateTime::<Utc>::default().fixed_offset(),
			expires_at: DateTime::from_timestamp_micros(expires_micros)
				.unwrap_or_default()
				.fixed_offset(),
			sent_at: None,
			target_set_at: None,
			batch_id: None
		}
	}

	#[test]
	fn page_tokens_are_bound_to_the_build_and_its_expiry() {
		let key = b"key";
		let first = page_token(key, &build(1_000));
		assert_eq!(first, page_token(key, &build(1_000)));
		assert_ne!(first, page_token(key, &build(2_000)));
		assert_ne!(first, page_token(b"other", &build(1_000)));
		let mut moved = build(1_000);
		moved.ticket_id = Uuid::from_u128(9);
		assert_eq!(first, page_token(key, &moved));
	}

	#[test]
	fn page_tokens_verify_only_for_their_build() {
		let key = b"key";
		let token = page_token(key, &build(1_000)).unwrap_or_default();
		assert!(token_matches(key, &build(1_000), &token));
		assert!(!token_matches(key, &build(2_000), &token));
		assert!(!token_matches(b"other", &build(1_000), &token));
		let mut moved = build(1_000);
		moved.ticket_id = Uuid::from_u128(9);
		assert!(token_matches(key, &moved, &token));
		assert!(!token_matches(key, &build(1_000), ""));
		assert!(!token_matches(key, &build(1_000), "not a token!"));
		assert!(!token_matches(
			key,
			&build(1_000),
			&token[..token.len() - 2]
		));
	}

	#[test]
	fn hashes_are_hex_and_turn_into_s3_checksums() {
		let hex = "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855";
		let clean = clean_sha256(hex);
		assert_eq!(
			clean.as_deref(),
			Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
		);
		assert_eq!(
			clean.as_deref().and_then(checksum_header).as_deref(),
			Some("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=")
		);
		assert_eq!(clean_sha256("abc"), None);
		assert_eq!(clean_sha256(&"g".repeat(64)), None);
	}

	#[test]
	fn download_names_stay_inside_the_header() {
		assert_eq!(header_safe("poly\"dium\\1.jar"), "poly_dium_1.jar");
		assert_eq!(header_safe("pölydium test.jar"), "p_lydium_test.jar");
	}

	#[test]
	fn the_recorded_version_comes_from_client_info_then_the_log() {
		let ids = vec!["polydium".to_owned()];
		let info = json!({ "polyfrost_mods": [
			{ "id": "oneconfig", "version": "1.0.0" },
			{ "id": "Polydium", "version": "1.4.30" }
		]});
		let summary = json!({ "mods": {
			"polyfrost": [{ "id": "polydium", "version": "1.4.29" }]
		}});
		assert_eq!(
			recorded_version(Some(&info), Some(&summary), &ids).as_deref(),
			Some("1.4.30")
		);
		assert_eq!(
			recorded_version(None, Some(&summary), &ids).as_deref(),
			Some("1.4.29")
		);
		let bundled = json!({ "mods": {
			"bundled": [{ "id": "polydium", "version": "1.4.28" }]
		}});
		assert_eq!(
			recorded_version(Some(&json!({})), Some(&bundled), &ids).as_deref(),
			Some("1.4.28")
		);
		assert_eq!(recorded_version(Some(&info), None, &[]), None);
		let blank = json!({ "polyfrost_mods": [{ "id": "polydium", "version": " " }] });
		assert_eq!(recorded_version(Some(&blank), None, &ids), None);
	}
}
