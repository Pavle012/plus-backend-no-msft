use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportIssueState,
	support_crash_fingerprints,
	support_issues,
	support_projects,
	support_ticket_issues,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::OnConflict
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::logs::{ModEntry, Parsed, trace_of}
};

const MINECRAFT: &str = "minecraft";
const PROJECT: &str = "project";
const MAX_VERSIONS: usize = 50;
const TOP_FRAMES: usize = 5;
const MIXIN_PREFIXES: [&str; 15] = [
	"handler",
	"redirect",
	"modify",
	"localvar",
	"inject",
	"wrapOperation",
	"wrapWithCondition",
	"wrapMethod",
	"modifyExpressionValue",
	"modifyReturnValue",
	"modifyReceiver",
	"modifyVariable",
	"modifyArg",
	"modifyArgs",
	"modifyConstant"
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::api) struct CrashFingerprint {
	pub(in crate::api) fingerprint: String,
	pub(in crate::api) exception: String,
	pub(in crate::api) frames: Vec<String>
}

fn mixin_prefix(segment: &str) -> bool {
	MIXIN_PREFIXES.contains(&segment)
		|| segment.strip_prefix("md").is_some_and(|rest| {
			!rest.is_empty()
				&& rest.chars().all(|character| character.is_ascii_hexdigit())
		})
}

fn numbered(segment: &str) -> bool {
	!segment.is_empty() && segment.chars().all(|character| character.is_ascii_digit())
}

fn method_name(raw: &str) -> String {
	let mut parts: Vec<&str> = raw.split('$').collect();
	while parts.len() > 1 && parts.last().is_some_and(|part| numbered(part)) {
		parts.pop();
	}
	if parts.len() > 1 && parts[0] == "lambda" {
		return format!("lambda${}", method_name(&parts[1..].join("$")));
	}
	if parts.len() > 1 && mixin_prefix(parts[0]) {
		return parts
			.last()
			.map_or_else(String::new, |part| (*part).to_owned());
	}
	parts.join("$")
}

fn class_name(raw: &str) -> String {
	let raw = raw.split("$$Lambda").next().unwrap_or(raw);
	raw.split('$')
		.enumerate()
		.filter(|(index, part)| *index == 0 || !numbered(part))
		.map(|(_, part)| part)
		.collect::<Vec<_>>()
		.join("$")
}

fn normalized_frame(frame: &str) -> Option<String> {
	let call = frame.split('(').next()?.trim();
	let (class, method) = match call.find("$$Lambda") {
		Some(at) => (&call[..at], call.rsplit('.').next()?),
		None => call.rsplit('/').next()?.rsplit_once('.')?
	};
	let class = class.rsplit('/').next()?;
	let class = class_name(class);
	let method = method_name(method);
	(!class.is_empty() && !method.is_empty()).then(|| format!("{class}.{method}"))
}

pub(in crate::api) fn crash_fingerprint(
	text: &str,
	packages: &[String]
) -> Option<CrashFingerprint> {
	let (exception, raw) = trace_of(text)?;
	let frames: Vec<String> = raw.into_iter().filter_map(normalized_frame).collect();
	let ours: Vec<String> = frames
		.iter()
		.filter(|frame| {
			packages
				.iter()
				.any(|package| !package.is_empty() && frame.starts_with(package.as_str()))
		})
		.take(TOP_FRAMES)
		.cloned()
		.collect();
	let picked: Vec<String> = if ours.is_empty() {
		frames.into_iter().take(TOP_FRAMES).collect()
	} else {
		ours
	};
	if picked.is_empty() {
		return None;
	}
	let mut hashed = exception.clone();
	for frame in &picked {
		hashed.push('\n');
		hashed.push_str(frame);
	}
	Some(CrashFingerprint {
		fingerprint: format!("{:x}", Sha256::digest(hashed.as_bytes())),
		exception,
		frames: picked
	})
}

fn project_version(
	project: Option<&support_projects::Model>,
	mods: &[ModEntry]
) -> Option<String> {
	let project = project?;
	mods.iter()
		.find(|entry| {
			project
				.mod_ids
				.iter()
				.any(|id| id.trim().eq_ignore_ascii_case(&entry.id))
		})
		.and_then(|entry| entry.version.clone())
}

fn bump(versions: &mut Value, group: &str, version: Option<&str>) {
	let Some(version) = version.filter(|version| !version.is_empty()) else {
		return;
	};
	if !versions.is_object() {
		*versions = json!({});
	}
	let Some(root) = versions.as_object_mut() else {
		return;
	};
	let counts = root
		.entry(group.to_owned())
		.or_insert_with(|| Value::Object(Map::new()));
	let Some(counts) = counts.as_object_mut() else {
		return;
	};
	if !counts.contains_key(version) && counts.len() >= MAX_VERSIONS {
		return;
	}
	let seen = counts.get(version).and_then(Value::as_u64).unwrap_or(0);
	counts.insert(version.to_owned(), json!(seen + 1));
}

fn squashed(text: &str) -> String {
	text.chars()
		.filter(char::is_ascii_alphanumeric)
		.map(|character| character.to_ascii_lowercase())
		.collect()
}

fn in_frame(project: &support_projects::Model, frame: &str) -> bool {
	let segments: Vec<String> = frame.split('.').map(squashed).collect();
	project.mod_ids.iter().any(|id| {
		let id = squashed(id);
		!id.is_empty() && segments.contains(&id)
	})
}

async fn project_of(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	frames: &[String]
) -> Result<Option<support_projects::Model>, DbErr> {
	if let Some(primary) = ticket.project_ids.first()
		&& let Some(project) = SupportProjects::find_by_id(*primary).one(db).await?
	{
		return Ok(Some(project));
	}
	let (bundles, own): (Vec<_>, Vec<_>) = SupportProjects::find()
		.filter(support_projects::Column::Archived.eq(false))
		.all(db)
		.await?
		.into_iter()
		.partition(|project| project.release_source == "oneclient_bundles");
	for frame in frames {
		for group in [&own, &bundles] {
			let mut named = group.iter().filter(|project| in_frame(project, frame));
			if let Some(project) = named.next() {
				return Ok(named.next().is_none().then(|| project.clone()));
			}
		}
	}
	Ok(None)
}

async fn linked_issue(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<Uuid>, DbErr> {
	SupportTicketIssues::find()
		.select_only()
		.column(support_ticket_issues::Column::IssueId)
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket_id))
		.filter(support_issues::Column::GoneAt.is_null())
		.order_by_desc(support_ticket_issues::Column::CreatedAt)
		.into_tuple()
		.one(db)
		.await
}

pub(in crate::api) async fn record(
	state: &ApiState,
	ticket: &support_tickets::Model,
	parsed: &Parsed,
	crash: &CrashFingerprint
) -> Result<(), DbErr> {
	let txn = state.database.begin().await?;
	let now = Utc::now().fixed_offset();
	let project = project_of(&txn, ticket, &crash.frames).await?;
	let issue_id = linked_issue(&txn, ticket.id).await?;
	SupportCrashFingerprints::insert(support_crash_fingerprints::ActiveModel {
		fingerprint: Set(crash.fingerprint.clone()),
		project_id: Set(project.as_ref().map(|project| project.id)),
		exception: Set(crash.exception.clone()),
		frames: Set(crash.frames.clone()),
		first_seen_at: Set(now),
		last_seen_at: Set(now),
		versions: Set(json!({})),
		issue_id: Set(issue_id),
		ignored_at: Set(None),
		ignored_by: Set(None)
	})
	.on_conflict(
		OnConflict::column(support_crash_fingerprints::Column::Fingerprint)
			.do_nothing()
			.to_owned()
	)
	.exec_without_returning(&txn)
	.await?;
	let Some(row) = SupportCrashFingerprints::find_by_id(crash.fingerprint.clone())
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(());
	};
	let mut versions = row.versions.clone();
	bump(
		&mut versions,
		MINECRAFT,
		parsed.minecraft_version.as_deref()
	);
	bump(
		&mut versions,
		PROJECT,
		project_version(project.as_ref(), &parsed.mods).as_deref()
	);
	let project_id = row
		.project_id
		.or_else(|| project.as_ref().map(|project| project.id));
	let issue_id = row.issue_id.or(issue_id);
	let mut active: support_crash_fingerprints::ActiveModel = row.into();
	active.versions = Set(versions);
	active.last_seen_at = Set(now);
	active.project_id = Set(project_id);
	active.issue_id = Set(issue_id);
	active.update(&txn).await?;
	txn.commit().await
}

pub(in crate::api) fn of_summary(summary: Option<&Value>) -> Option<&str> {
	summary?
		.get("fingerprint")
		.and_then(Value::as_str)
		.filter(|fingerprint| !fingerprint.is_empty())
}

pub(in crate::api) async fn open_issue(
	db: &impl ConnectionTrait,
	fingerprint: &str
) -> Result<Option<support_issues::Model>, DbErr> {
	let Some(row) = SupportCrashFingerprints::find_by_id(fingerprint.to_owned())
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let Some(issue_id) = row.issue_id else {
		return Ok(None);
	};
	SupportIssues::find_by_id(issue_id)
		.filter(support_issues::Column::State.eq(SupportIssueState::Open))
		.filter(support_issues::Column::GoneAt.is_null())
		.one(db)
		.await
}
