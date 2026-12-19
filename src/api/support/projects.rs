use std::cmp::Reverse;

use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportTicketStatus},
	support_messages,
	support_projects,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QuerySelect,
	Set,
	TransactionTrait
};
use serde_json::json;
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{SupportError, SupportResult, agent::fanout, events, rules}
};

const CRASH_MARKERS: [&str; 4] = [
	"---- minecraft crash report ----",
	"suspected mods:",
	"suspected mod:",
	"a fatal error has been detected by the java runtime environment"
];
const SUSPECTED: &str = "suspected mod";
const PLATFORM_IDS: [&str; 3] = ["minecraft", "java", "fabricloader"];
const FRAME_PREFIXES: [&str; 3] = ["at ", "caused by:", "j "];
const BY_CRASH_LOG: &str = "crash_log";
const BY_KEYWORDS: &str = "keywords";

#[derive(Debug, Clone)]
pub(super) struct ProjectKeys {
	pub(super) id: Uuid,
	pub(super) mod_ids: Vec<String>,
	pub(super) keywords: Vec<String>
}

impl ProjectKeys {
	fn of(project: support_projects::Model) -> Self {
		let lower = |items: Vec<String>| -> Vec<String> {
			items
				.into_iter()
				.map(|item| item.trim().to_lowercase())
				.filter(|item| !item.is_empty())
				.collect()
		};
		Self {
			id: project.id,
			mod_ids: lower(project.mod_ids),
			keywords: lower(project.keywords)
		}
	}
}

fn word_byte(byte: u8) -> bool { byte.is_ascii_alphanumeric() || byte == b'_' }

pub(super) fn find_word(haystack: &str, needle: &str) -> Option<usize> {
	if needle.is_empty() {
		return None;
	}
	let bytes = haystack.as_bytes();
	haystack
		.match_indices(needle)
		.map(|(at, _)| at)
		.find(|&at| {
			let end = at + needle.len();
			let before = at.checked_sub(1).and_then(|index| bytes.get(index));
			let after = bytes.get(end);
			!before.is_some_and(|&byte| word_byte(byte))
				&& !after.is_some_and(|&byte| word_byte(byte))
		})
}

fn looks_like_crash(lower: &str) -> bool {
	CRASH_MARKERS.iter().any(|marker| lower.contains(marker))
}

fn crash_lines(lower: &str) -> (Vec<&str>, Vec<&str>) {
	let mut suspected = Vec::new();
	let mut frames = Vec::new();
	let indent = |line: &str| line.len() - line.trim_start().len();
	let mut section = None;
	// A game log can hold older, unrelated traces above the crash report.
	let report = lower
		.rfind(CRASH_MARKERS[0])
		.map_or(lower, |at| &lower[at..]);
	for line in report.lines() {
		let trimmed = line.trim();
		if let Some(at) = line.find(SUSPECTED) {
			section = Some(indent(line));
			suspected.push(&line[at + SUSPECTED.len()..]);
			continue;
		}
		if let Some(header) = section {
			if trimmed.is_empty() {
				continue;
			}
			if indent(line) > header {
				suspected.push(trimmed);
				continue;
			}
			section = None;
		}
		if FRAME_PREFIXES
			.iter()
			.any(|prefix| trimmed.starts_with(prefix))
		{
			// Forge ends a frame with `{...}`, a list of every mod that patched the class.
			frames.push(trimmed.split('{').next().unwrap_or(trimmed));
		}
	}
	(suspected, frames)
}

/// A mixin method reads `handler$abc000$polydium$name` and sits in the class it patches,
/// so the mod between the `$`s owns the code, not the mod in the package name.
fn first_named<'a>(line: &str, ids: &[&'a str]) -> Option<&'a str> {
	ids.iter()
		.filter_map(|id| find_word(line, id).map(|at| (at, *id)))
		.min_by_key(|(at, id)| {
			(!line.contains(&format!("${id}$")), *at, Reverse(id.len()))
		})
		.map(|(_, id)| id)
}

/// The mod a crash most likely comes from. The suspected list is in no useful order,
/// so among the mods it names, the one nearest the top of the stack trace wins.
/// `ids` are lowercase.
pub(super) fn crash_mod<'a>(
	lower: &str,
	ids: impl Iterator<Item = &'a str>
) -> Option<&'a str> {
	let (suspected, frames) = crash_lines(lower);
	let ids: Vec<&str> = ids.filter(|id| !PLATFORM_IDS.contains(id)).collect();
	// The list reads `Sodium Extra (sodium-extra)`, so the brackets hold the exact ID.
	let listed: Vec<&str> = suspected
		.iter()
		.flat_map(|line| line.split('(').skip(1))
		.filter_map(|rest| rest.split_once(')').map(|(id, _)| id))
		.collect();
	let named: Vec<&str> =
		ids.iter().copied().filter(|id| listed.contains(id)).collect();
	let pool = if named.is_empty() { &ids } else { &named };
	frames.iter().find_map(|line| first_named(line, pool)).or_else(|| {
		listed
			.iter()
			.find_map(|id| named.iter().copied().find(|name| name == id))
	})
}

pub(super) fn crash_hit(text: &str, projects: &[ProjectKeys]) -> Option<Uuid> {
	let lower = text.to_lowercase();
	if !looks_like_crash(&lower) {
		return None;
	}
	let ids = projects.iter().flat_map(|project| &project.mod_ids);
	let found = crash_mod(&lower, ids.map(String::as_str))?;
	projects
		.iter()
		.find(|project| project.mod_ids.iter().any(|id| id == found))
		.map(|project| project.id)
}

pub(super) fn keyword_hit(text: &str, projects: &[ProjectKeys]) -> Option<Uuid> {
	let lower = text.to_lowercase();
	let hits: Vec<Uuid> = projects
		.iter()
		.filter(|project| {
			project
				.keywords
				.iter()
				.any(|keyword| find_word(&lower, keyword).is_some())
		})
		.map(|project| project.id)
		.collect();
	match hits.as_slice() {
		[only] => Some(*only),
		_ => None
	}
}

async fn first_contact_message(
	state: &ApiState,
	message: &support_messages::Model
) -> SupportResult<bool> {
	let earlier = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(message.ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::Id.lt(message.id))
		.count(&state.database)
		.await?;
	Ok(earlier == 0)
}

async fn pick(
	state: &ApiState,
	message: &support_messages::Model,
	projects: Vec<ProjectKeys>,
	preloaded: Option<&[String]>
) -> SupportResult<Option<(Uuid, &'static str)>> {
	if projects.iter().any(|project| !project.mod_ids.is_empty()) {
		let logs = match preloaded {
			Some(logs) => logs.to_vec(),
			None => rules::read_logs(state, message.id).await?
		};
		if !logs.is_empty() {
			let keys = projects.clone();
			let hit =
				spawn_blocking(move || logs.iter().find_map(|log| crash_hit(log, &keys)))
					.await
					.map_err(|error| SupportError::internal(error.to_string()))?;
			if let Some(id) = hit {
				return Ok(Some((id, BY_CRASH_LOG)));
			}
		}
	}
	if projects.iter().all(|project| project.keywords.is_empty())
		|| !first_contact_message(state, message).await?
	{
		return Ok(None);
	}
	let text = state.support_runtime.cipher()?.decrypt(&message.content)?;
	Ok(keyword_hit(&text, &projects).map(|id| (id, BY_KEYWORDS)))
}

async fn run(
	state: &ApiState,
	ticket_id: Uuid,
	message_id: i64,
	preloaded: Option<&[String]>
) -> SupportResult<()> {
	let db = &state.database;
	let Some(ticket) = SupportTickets::find_by_id(ticket_id).one(db).await? else {
		return Ok(());
	};
	if !ticket.project_ids.is_empty() || ticket.status == SupportTicketStatus::Closed {
		return Ok(());
	}
	let Some(message) = SupportMessages::find_by_id(message_id).one(db).await? else {
		return Ok(());
	};
	if message.ticket_id != ticket.id
		|| message.author_kind != SupportAuthorKind::Contact
		|| message.internal
		|| message.awaiting_choice
		|| message.deleted_at.is_some()
	{
		return Ok(());
	}
	let projects: Vec<ProjectKeys> = SupportProjects::find()
		.filter(support_projects::Column::Archived.eq(false))
		.all(db)
		.await?
		.into_iter()
		.map(ProjectKeys::of)
		.collect();
	let Some((project_id, by)) = pick(state, &message, projects, preloaded).await? else {
		return Ok(());
	};
	let txn = db.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(ticket.id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(());
	};
	if !ticket.project_ids.is_empty() || ticket.status == SupportTicketStatus::Closed {
		return Ok(());
	}
	events::write(
		&txn,
		ticket.id,
		None,
		"project",
		json!({ "from": ticket.project_ids, "to": [project_id], "reason": by })
	)
	.await?;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.project_ids = Set(vec![project_id]);
	active.updated_at = Set(Utc::now().fixed_offset());
	let ticket = active.update(&txn).await?;
	txn.commit().await?;
	state.support_runtime.staff_events().ticket_updated(&ticket);
	fanout::release_if_off(state, ticket.id).await;
	Ok(())
}

pub(super) async fn keyword_project(
	db: &impl ConnectionTrait,
	text: &str
) -> Result<Option<Uuid>, DbErr> {
	let projects: Vec<ProjectKeys> = SupportProjects::find()
		.filter(support_projects::Column::Archived.eq(false))
		.all(db)
		.await?
		.into_iter()
		.map(ProjectKeys::of)
		.collect();
	Ok(keyword_hit(text, &projects))
}

pub(super) async fn write_keyword_event(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	project_id: Uuid
) -> Result<(), DbErr> {
	events::write(
		db,
		ticket_id,
		None,
		"project",
		json!({ "from": [], "to": [project_id], "reason": BY_KEYWORDS })
	)
	.await?;
	Ok(())
}

pub(super) async fn prefill(
	state: &ApiState,
	ticket_id: Uuid,
	message_id: i64,
	preloaded: Option<&[String]>
) {
	if let Err(error) = run(state, ticket_id, message_id, preloaded).await {
		tracing::warn!(%error, "couldn't prefill a ticket's project");
	}
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{ProjectKeys, crash_hit, find_word, keyword_hit};

	fn project(mod_ids: &[&str], keywords: &[&str]) -> ProjectKeys {
		ProjectKeys {
			id: Uuid::now_v7(),
			mod_ids: mod_ids.iter().map(|id| (*id).to_owned()).collect(),
			keywords: keywords.iter().map(|word| (*word).to_owned()).collect()
		}
	}

	#[test]
	fn words_need_boundaries() {
		assert_eq!(find_word("at net.sodium.client", "sodium"), Some(7));
		assert_eq!(find_word("[sodium-fabric-0.6.jar:?]", "sodium"), Some(1));
		assert_eq!(find_word("net.irisshaders.iris", "iris"), Some(16));
		assert_eq!(find_word("polysodium", "sodium"), None);
		assert_eq!(find_word("hytils-reborn-1.0.jar", "hytils-reborn"), Some(0));
	}

	#[test]
	fn suspected_mods_win_over_the_stack_trace() {
		let polydium = project(&["polydium"], &[]);
		let sodium = project(&["sodium"], &[]);
		let report = "---- Minecraft Crash Report \
		              ----\njava.lang.NullPointerException\n\tat \
		              net.caffeinemc.mods.sodium.client.Foo.bar(Foo.java:1)\n\n-- Head \
		              --\nThread: Render thread\nSuspected Mods: \n\tPolydium \
		              (polydium), Version: 1.4.31\nStacktrace:\n\tat \
		              net.caffeinemc.mods.sodium.client.Foo.bar(Foo.java:1)\n";
		let projects = [sodium.clone(), polydium.clone()];
		assert_eq!(crash_hit(report, &projects), Some(polydium.id));
		let without = report.replace("Polydium (polydium), Version: 1.4.31", "NONE");
		assert_eq!(crash_hit(&without, &projects), Some(sodium.id));
	}

	#[test]
	fn the_stack_trace_orders_the_suspected_mods() {
		let polydium = project(&["polydium"], &[]);
		let bundles = project(&["iris", "minecraft"], &[]);
		let report = "---- Minecraft Crash Report ----\njava.lang.IllegalStateException\n\tat \
		              net.minecraft.client.Minecraft.run(Minecraft.java:1)\n\tat \
		              org.polyfrost.polydium.client.Foo.bar(Foo.java:1)\n\tat \
		              a.B.wrapMethod$eof000$iris$bar(MixinB.java:2)\n\tSuspected Mods: Iris \
		              (iris), Minecraft (minecraft), Polydium (polydium)\n";
		let projects = [bundles, polydium.clone()];
		assert_eq!(crash_hit(report, &projects), Some(polydium.id));
	}

	#[test]
	fn a_longer_mod_id_does_not_make_its_prefix_suspected() {
		let polydium = project(&["polydium"], &[]);
		let sodium = project(&["sodium"], &[]);
		let report = "---- Minecraft Crash Report ----\njava.lang.IllegalStateException\n\tat \
		              net.caffeinemc.mods.sodium.client.Foo.bar(Foo.java:1)\n\tat \
		              org.polyfrost.polydium.client.Foo.bar(Foo.java:1)\n\tSuspected Mods: \
		              Sodium Extra (sodium-extra), Polydium (polydium)\n";
		assert_eq!(crash_hit(report, &[sodium, polydium.clone()]), Some(polydium.id));
	}

	#[test]
	fn a_mixin_belongs_to_the_mod_that_added_it() {
		let polydium = project(&["polydium"], &[]);
		let sodium = project(&["sodium"], &[]);
		let report = "---- Minecraft Crash Report ----\njava.lang.IllegalStateException\n\tat \
		              net.caffeinemc.mods.sodium.client.Foo.handler$abc000$polydium$bar(Foo.\
		              java:1)\n\tSuspected Mods: Sodium (sodium), Polydium (polydium)\n";
		assert_eq!(crash_hit(report, &[sodium, polydium.clone()]), Some(polydium.id));
	}

	#[test]
	fn a_suspected_mod_outside_the_trace_is_found_by_its_id() {
		let sodium = project(&["sodium"], &[]);
		let extra = project(&["sodium-extra"], &[]);
		let report = "---- Minecraft Crash Report ----\njava.lang.IllegalStateException\n\tat \
		              net.minecraft.client.Minecraft.run(Minecraft.java:1)\n\tSuspected Mod: \
		              \n\t\tSodium Extra (sodium-extra), Version: 1\n\t\tSodium (sodium), \
		              Version: 1\n";
		assert_eq!(crash_hit(report, &[sodium, extra.clone()]), Some(extra.id));
	}

	#[test]
	fn the_mod_list_after_the_suspected_mods_is_not_suspected() {
		let sodium = project(&["sodium"], &[]);
		let polydium = project(&["polydium"], &[]);
		let report = "\tSuspected Mod: Polydium (polydium)\n\tFabric Mods: \n\t\tfoo: Foo \
		              (sodium)\nStacktrace:\n\tat net.sodium.Foo.bar(Foo.java:1)\n";
		assert_eq!(crash_hit(report, &[sodium, polydium.clone()]), Some(polydium.id));
	}

	#[test]
	fn only_the_crashing_frames_order_the_suspected_mods() {
		let polydium = project(&["polydium"], &[]);
		let iris = project(&["iris"], &[]);
		let report = "java.lang.Exception: warning\n\tat \
		              net.irisshaders.iris.Foo.bar(Foo.java:1)\n---- Minecraft Crash Report \
		              ----\njava.lang.IllegalStateException\n\tat \
		              net.minecraft.client.Minecraft.run(Minecraft.java:1) \
		              {re:mixin,pl:mixin:APP:iris.mixins.json:MixinA}\n\tat \
		              org.polyfrost.polydium.client.Foo.bar(Foo.java:1)\nSuspected Mods: \
		              \n\tIris (iris), Version: 1\n\n\tPolydium (polydium), Version: \
		              1\nStacktrace:\n";
		assert_eq!(crash_hit(report, &[iris, polydium.clone()]), Some(polydium.id));
	}

	#[test]
	fn plain_logs_are_not_crash_reports() {
		let sodium = project(&["sodium"], &[]);
		let log = "[12:00:00] [main/INFO]: Loading sodium\n\tat net.sodium.Foo.bar()\n";
		assert_eq!(crash_hit(log, &[sodium]), None);
	}

	#[test]
	fn keywords_count_only_when_one_project_matches() {
		let polydium = project(&[], &["polydium", "vulkan"]);
		let launcher = project(&[], &["launcher"]);
		let projects = [polydium.clone(), launcher];
		assert_eq!(
			keyword_hit("Vulkan crashes on start", &projects),
			Some(polydium.id)
		);
		assert_eq!(
			keyword_hit("the launcher and polydium both fail", &projects),
			None
		);
		assert_eq!(keyword_hit("nothing here", &projects), None);
	}
}
