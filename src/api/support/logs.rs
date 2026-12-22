use std::{
	collections::{HashMap, HashSet},
	sync::LazyLock
};

use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportTicketStatus
	},
	support_attachments,
	support_projects,
	support_tickets
};
use regex::Regex;
use sea_orm::{
	ColumnTrait,
	Condition,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	sea_query::Expr
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		crashes,
		discord,
		projects::crash_mod,
		redaction,
		rules::{self, LogRead},
		staff::attachments::{discord_bytes, expired},
		tickets
	}
};

const MAX_MODS: usize = 400;
const MAX_FIELD_CHARS: usize = 200;
const MIN_SUSPECT_CHARS: usize = 3;
const BUILTIN_MODS: [&str; 6] = [
	"java",
	"minecraft",
	"fabricloader",
	"quilt_loader",
	"forge",
	"neoforge"
];
const BUNDLES_SOURCE: &str = "oneclient_bundles";

static LOADING: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(r"Loading Minecraft (\S+) with (Fabric|Quilt) Loader (\S+)").ok()
});
static FML: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(r"--fml\.(mcVersion|forgeVersion|neoForgeVersion),?\s+([^\s,\]]+)").ok()
});
static JRE: LazyLock<Option<Regex>> =
	LazyLock::new(|| Regex::new(r"\((\d+(?:\.\d+)*[^)\s]*)\)").ok());
static EXCEPTION: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(
		r"^(?:Exception in thread .+? )?((?:[A-Za-z_$][\w$]*\.)+[A-Za-z_$][\w$]*(?:Exception|Error|Throwable)[\w$]*)(?::\s*(.*))?$"
	)
	.ok()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum LogKind {
	GameLog,
	CrashReport,
	HsErr,
	LauncherLog
}

impl LogKind {
	fn rank(self) -> Option<u8> {
		match self {
			Self::CrashReport => Some(0),
			Self::GameLog => Some(1),
			Self::HsErr => Some(2),
			Self::LauncherLog => None
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::api) struct ModEntry {
	pub(in crate::api) id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(in crate::api) version: Option<String>
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::api) struct LogException {
	#[serde(rename = "type")]
	pub(in crate::api) kind: String,
	pub(in crate::api) message: Option<String>,
	pub(in crate::api) at: Option<String>
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::api) struct Parsed {
	pub(in crate::api) kind: Option<LogKind>,
	pub(in crate::api) minecraft_version: Option<String>,
	pub(in crate::api) loader: Option<String>,
	pub(in crate::api) loader_version: Option<String>,
	pub(in crate::api) java: Option<String>,
	pub(in crate::api) os: Option<String>,
	pub(in crate::api) renderer: Option<String>,
	pub(in crate::api) gpu: Option<String>,
	pub(in crate::api) launcher: Option<String>,
	pub(in crate::api) mods: Vec<ModEntry>,
	pub(in crate::api) signatures: Vec<&'static str>,
	pub(in crate::api) exception: Option<LogException>
}

impl Parsed {
	pub(in crate::api) fn has_mod_list(&self) -> bool { !self.mods.is_empty() }

	pub(in crate::api) fn other_launcher(&self) -> bool {
		self.launcher
			.as_deref()
			.is_some_and(|launcher| launcher != "oneclient")
	}
}

const RUNTIME_PACKAGES: [&str; 6] =
	["java.", "javax.", "jdk.", "sun.", "kotlin.", "kotlinx."];

fn field(value: &str) -> Option<String> {
	let value = value.trim();
	(!value.is_empty()).then(|| value.chars().take(MAX_FIELD_CHARS).collect())
}

fn after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
	line.find(key).map(|at| &line[at + key.len()..])
}

pub(super) fn kind_of(lower: &str, file_name: &str) -> Option<LogKind> {
	let name = file_name.to_ascii_lowercase();
	if name.starts_with("hs_err")
		|| lower
			.contains("a fatal error has been detected by the java runtime environment")
	{
		return Some(LogKind::HsErr);
	}
	if name.starts_with("crash-") || lower.contains("---- minecraft crash report ----") {
		return Some(LogKind::CrashReport);
	}
	if name.contains("launcher") {
		return Some(LogKind::LauncherLog);
	}
	const GAME: [&str; 5] = [
		"[main/",
		"[render thread/",
		"[client thread/",
		"loading minecraft ",
		"setting user:"
	];
	if GAME.iter().any(|marker| lower.contains(marker)) {
		return Some(LogKind::GameLog);
	}
	const LAUNCHER: [&str; 4] = [
		"oneclient_core",
		"oneclient_app",
		"prismlauncher",
		"multimc"
	];
	LAUNCHER
		.iter()
		.any(|marker| lower.contains(marker))
		.then_some(LogKind::LauncherLog)
}

fn launcher_of(lower: &str) -> Option<&'static str> {
	let paths = lower.replace('\\', "/");
	const KNOWN: [(&str, &str); 12] = [
		("tlauncher", "tlauncher"),
		("pojavlaunch", "pojav"),
		("zalith", "zalith"),
		("/.lunarclient/", "lunar"),
		("prismlauncher", "prism"),
		("multimc", "multimc"),
		("com.modrinth.theseus", "modrinth"),
		("modrinthapp", "modrinth"),
		("curseforge/minecraft", "curseforge"),
		("atlauncher", "atlauncher"),
		("gdlauncher", "gdlauncher"),
		("sklauncher", "sklauncher")
	];
	if paths.contains("oneclient_core") || paths.contains("/polyfrost/oneclient") {
		return Some("oneclient");
	}
	KNOWN
		.iter()
		.find(|(marker, _)| paths.contains(marker))
		.map(|(_, name)| *name)
		.or_else(|| paths.contains("/.minecraft/").then_some("vanilla"))
}

fn os_from_paths(lower: &str) -> Option<&'static str> {
	if lower.contains(":\\users\\") || lower.contains("\\appdata\\") {
		Some("Windows")
	} else if lower.contains("/library/application support/") {
		Some("macOS")
	} else if lower.contains("/home/") {
		Some("Linux")
	} else {
		None
	}
}

fn signatures_of(lower: &str) -> Vec<&'static str> {
	let checks: [(&'static str, bool); 10] = [
		(
			"java_download_checksum",
			lower.contains("expected sha-256") && lower.contains("sha-1")
		),
		(
			"incompatible_mods",
			lower.contains("incompatible mods found")
				|| lower.contains("incompatible mod set")
		),
		("missing_dependency", lower.contains("which is missing")),
		(
			"plusrenderer_unavailable",
			lower.contains("plusrenderer is not available")
		),
		(
			"access_violation",
			lower.contains("exception_access_violation")
		),
		("intel_vulkan_driver", lower.contains("igvk64.dll")),
		(
			"compact_object_headers",
			lower.contains("usecompactobjectheaders")
		),
		(
			"out_of_memory",
			lower.contains("java.lang.outofmemoryerror")
		),
		(
			"mixin_failure",
			lower.contains("mixin apply failed")
				|| lower.contains("mixintransformererror")
		),
		("tlauncher", lower.contains("tlauncher"))
	];
	checks
		.iter()
		.filter(|(_, hit)| *hit)
		.map(|(name, _)| *name)
		.collect()
}

fn push_mod(
	mods: &mut Vec<ModEntry>,
	builtins: &mut Vec<ModEntry>,
	id: &str,
	version: Option<&str>
) {
	let id = id.trim().trim_end_matches(':').to_ascii_lowercase();
	if id.is_empty() || id.len() > 64 {
		return;
	}
	let entry = ModEntry {
		id,
		version: version.and_then(field)
	};
	let list = if BUILTIN_MODS.contains(&entry.id.as_str()) {
		builtins
	} else {
		mods
	};
	if list.len() < MAX_MODS && !list.iter().any(|known| known.id == entry.id) {
		list.push(entry);
	}
}

fn frame_of(line: &str) -> Option<&str> { line.trim_start().strip_prefix("at ") }

fn frame_class(frame: &str) -> Option<String> {
	let call = frame.split('(').next()?.trim();
	let call = call.rsplit('/').next()?;
	let (class, _) = call.rsplit_once('.')?;
	if RUNTIME_PACKAGES
		.iter()
		.any(|package| class.starts_with(package))
	{
		return None;
	}
	field(class.rsplit('.').next()?)
}

fn exception_of(text: &str) -> Option<LogException> {
	let regex = EXCEPTION.as_ref()?;
	let mut lines = text.lines().peekable();
	while let Some(line) = lines.next() {
		if !lines.peek().is_some_and(|next| frame_of(next).is_some()) {
			continue;
		}
		if let Some(captures) = regex.captures(line.trim()) {
			return Some(LogException {
				kind: captures.get(1)?.as_str().to_owned(),
				message: captures.get(2).and_then(|value| field(value.as_str())),
				at: lines.clone().map_while(frame_of).find_map(frame_class)
			});
		}
	}
	None
}

fn unprefixed(line: &str) -> &str {
	let mut rest = line.trim();
	let mut prefixed = false;
	while let Some(inner) = rest.strip_prefix('[')
		&& let Some((_, after)) = inner.split_once(']')
	{
		rest = after.trim_start();
		prefixed = true;
	}
	if prefixed {
		if let Some(inner) = rest.strip_prefix('(')
			&& let Some((_, after)) = inner.split_once(')')
		{
			rest = after.trim_start();
		}
		rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
	}
	rest
}

fn trace_head(line: &str) -> &str {
	let rest = unprefixed(line);
	rest.strip_prefix("Caused by:").map_or(rest, str::trim_start)
}

fn crash_marker(line: &str) -> bool {
	line.contains("---- Minecraft Crash Report ----")
		|| line.contains("/FATAL]")
		|| unprefixed(line).starts_with("Exception in thread ")
}

struct Trace<'a> {
	line: usize,
	exception: String,
	frames: Vec<&'a str>
}

fn omitted(line: &str) -> Option<usize> {
	line.trim()
		.strip_prefix("... ")?
		.strip_suffix(" more")?
		.parse()
		.ok()
}

fn in_chain(line: &str) -> bool {
	let head = unprefixed(line);
	frame_of(line).is_some()
		|| omitted(line).is_some()
		|| head.starts_with("Caused by:")
		|| head.starts_with("Suppressed:")
}

fn traces<'a>(lines: &[&'a str]) -> Vec<Trace<'a>> {
	let Some(regex) = EXCEPTION.as_ref() else {
		return Vec::new();
	};
	let kind = |line: &str| {
		regex
			.captures(trace_head(line))
			.and_then(|captures| captures.get(1))
			.map(|matched| matched.as_str().to_owned())
	};
	let mut found = Vec::new();
	let mut index = 0;
	while index < lines.len() {
		let starts = lines
			.get(index + 1)
			.is_some_and(|next| frame_of(next).is_some());
		let head = unprefixed(lines[index]);
		let nested = head.starts_with("Caused by:") || head.starts_with("Suppressed:");
		let exception = (starts && !nested).then(|| kind(lines[index])).flatten();
		let Some(mut exception) = exception else {
			index += 1;
			continue;
		};
		let mut frames: Vec<&str> = lines[index + 1..]
			.iter()
			.map_while(|line| frame_of(*line))
			.collect();
		let mut next = index + 1 + frames.len();
		let indent = indent_of(lines[index]);
		while let Some(line) = lines.get(next).copied().filter(|line| in_chain(line)) {
			next += 1;
			if indent_of(line) != indent || !unprefixed(line).starts_with("Caused by:") {
				continue;
			}
			let Some(cause) = kind(line) else {
				continue;
			};
			let mut own: Vec<&str> = lines[next..]
				.iter()
				.map_while(|line| frame_of(*line))
				.collect();
			next += own.len();
			let shared = lines.get(next).and_then(|line| omitted(line)).unwrap_or(0);
			if own.is_empty() && shared == 0 {
				continue;
			}
			own.extend_from_slice(&frames[frames.len().saturating_sub(shared)..]);
			frames = own;
			exception = cause;
		}
		found.push(Trace {
			line: index,
			exception,
			frames
		});
		index = next;
	}
	found
}

pub(super) fn trace_of(text: &str) -> Option<(String, Vec<&str>)> {
	let lines: Vec<&str> = text.lines().collect();
	let mut found = traces(&lines);
	let crash = lines
		.iter()
		.position(|line| crash_marker(line))
		.and_then(|marker| found.iter().position(|trace| trace.line >= marker));
	let picked = match crash {
		Some(at) => found.swap_remove(at),
		None => found.pop()?
	};
	Some((picked.exception, picked.frames))
}

fn indent_of(line: &str) -> usize {
	line.chars()
		.take_while(|character| *character == ' ' || *character == '\t')
		.map(|character| if character == '\t' { 4 } else { 1 })
		.sum()
}

fn mods_of(text: &str) -> (Vec<ModEntry>, Vec<ModEntry>) {
	let mut mods = Vec::new();
	let mut builtins = Vec::new();
	let mut lines = text.lines().peekable();
	while let Some(line) = lines.next() {
		let lower = line.to_ascii_lowercase();
		let fabric_list =
			lower.contains("loading ") && lower.trim_end().ends_with(" mods:");
		if fabric_list {
			while let Some(next) = lines.peek() {
				let trimmed = next.trim();
				if let Some(rest) = trimmed.strip_prefix("- ") {
					let mut parts = rest.split_whitespace();
					if let Some(id) = parts.next() {
						push_mod(&mut mods, &mut builtins, id, parts.next());
					}
				} else {
					// Nested entries sit under `|--`/`\--`, deeper ones behind more `|` bars.
					let nested = trimmed.trim_start_matches(|c: char| c == '|' || c.is_whitespace());
					if !(nested.starts_with("--") || nested.starts_with("\\--")) {
						break;
					}
				}
				lines.next();
			}
			continue;
		}
		if lower.trim() == "fabric mods:" || lower.trim() == "quilt mods:" {
			let mut depth = None;
			while let Some(next) = lines.peek() {
				if next.trim().is_empty() {
					break;
				}
				let indent = indent_of(next);
				let top = *depth.get_or_insert(indent);
				if indent < top {
					break;
				}
				if indent == top
					&& let Some((id, rest)) = next.trim().split_once(':')
				{
					push_mod(
						&mut mods,
						&mut builtins,
						id,
						rest.split_whitespace().last()
					);
				}
				lines.next();
			}
		}
	}
	(mods, builtins)
}

pub(in crate::api) fn parse(text: &str, file_name: &str) -> Parsed {
	let lower = text.to_lowercase();
	let mut parsed = Parsed {
		kind: kind_of(&lower, file_name),
		launcher: launcher_of(&lower).map(str::to_owned),
		signatures: signatures_of(&lower),
		exception: exception_of(text),
		..Parsed::default()
	};
	let (mods, builtins) = mods_of(text);
	parsed.mods = mods;
	let builtin = |id: &str| {
		builtins
			.iter()
			.find(|entry| entry.id == id)
			.and_then(|entry| entry.version.clone())
	};
	if let Some(captures) = LOADING.as_ref().and_then(|regex| regex.captures(text)) {
		parsed.minecraft_version =
			captures.get(1).and_then(|value| field(value.as_str()));
		parsed.loader = captures
			.get(2)
			.map(|value| value.as_str().to_ascii_lowercase());
		parsed.loader_version = captures.get(3).and_then(|value| field(value.as_str()));
	}
	if let Some(regex) = FML.as_ref() {
		for captures in regex.captures_iter(text) {
			let (Some(key), Some(value)) = (captures.get(1), captures.get(2)) else {
				continue;
			};
			match key.as_str() {
				"mcVersion" => {
					parsed.minecraft_version = parsed
						.minecraft_version
						.take()
						.or_else(|| field(value.as_str()));
				}
				"neoForgeVersion" => {
					parsed.loader = Some("neoforge".to_owned());
					parsed.loader_version = field(value.as_str());
				}
				_ if parsed.loader.is_none() => {
					parsed.loader = Some("forge".to_owned());
					parsed.loader_version = field(value.as_str());
				}
				_ => {}
			}
		}
	}
	let mut lines = text.lines();
	while let Some(line) = lines.next() {
		let trimmed = line.trim();
		if parsed.minecraft_version.is_none()
			&& let Some(value) = trimmed.strip_prefix("Minecraft Version: ")
		{
			parsed.minecraft_version = field(value);
		}
		if parsed.loader.is_none()
			&& let Some(value) = trimmed.strip_prefix("Launched Version: ")
		{
			let value = value.to_ascii_lowercase();
			parsed.loader = ["neoforge", "fabric", "quilt", "forge"]
				.iter()
				.find(|name| value.contains(*name))
				.map(|name| (*name).to_owned());
		}
		if parsed.java.is_none() {
			if let Some(value) = trimmed.strip_prefix("Java Version: ") {
				parsed.java = value.split(',').next().and_then(field);
			} else if trimmed.contains("JRE version:") {
				parsed.java = JRE
					.as_ref()
					.and_then(|regex| regex.captures(trimmed))
					.and_then(|captures| captures.get(1))
					.and_then(|value| field(value.as_str()));
			}
		}
		if parsed.os.is_none() {
			if let Some(value) = after(trimmed, "Operating System: ") {
				parsed.os = field(value);
			} else if trimmed == "OS:" {
				parsed.os = lines.next().and_then(field);
			} else if let Some(value) = trimmed.strip_prefix("OS: ") {
				parsed.os = field(value);
			}
		}
		if let Some(value) = trimmed.strip_prefix("Graphics Backend: ") {
			parsed.renderer = field(value).map(|name| name.to_ascii_lowercase());
		}
		if parsed.gpu.is_none() {
			const VULKAN: [&str; 3] = [
				"Vulkan device: ",
				"Selected physical device: ",
				"Using Vulkan device: "
			];
			const OPENGL: [&str; 3] = [
				"Graphics card #0 name: ",
				"OpenGL Renderer: ",
				"GL_RENDERER: "
			];
			if let Some(value) = VULKAN.iter().find_map(|key| after(trimmed, key)) {
				parsed.gpu = field(value);
				parsed.renderer = Some("vulkan".to_owned());
			} else if let Some(value) = OPENGL.iter().find_map(|key| after(trimmed, key))
			{
				parsed.gpu = field(value.split('/').next().unwrap_or(value));
				parsed.renderer.get_or_insert_with(|| "opengl".to_owned());
			} else if let Some(value) = after(trimmed, "Backend API: ")
				&& value.contains("GL version")
			{
				let gpu = value.split(" GL version").next().unwrap_or(value);
				parsed.gpu = field(gpu.split('/').next().unwrap_or(gpu));
				parsed.renderer.get_or_insert_with(|| "opengl".to_owned());
			}
		}
	}
	if parsed.minecraft_version.is_none() {
		parsed.minecraft_version = builtin("minecraft");
	}
	if parsed.loader_version.is_none() && parsed.loader.as_deref() == Some("fabric") {
		parsed.loader_version = builtin("fabricloader");
	}
	if parsed.loader.is_none() && builtins.iter().any(|entry| entry.id == "fabricloader")
	{
		parsed.loader = Some("fabric".to_owned());
		parsed.loader_version = builtin("fabricloader");
	}
	// Ornithe runs on Fabric Loader and logs it as such; its OSL mod gives it away.
	if parsed.loader.as_deref() == Some("fabric")
		&& parsed.mods.iter().any(|entry| entry.id == "osl")
	{
		parsed.loader = Some("ornithe".to_owned());
	}
	if parsed.java.is_none() {
		parsed.java = builtin("java");
	}
	if parsed.os.is_none() {
		parsed.os = os_from_paths(&lower).map(str::to_owned);
	}
	parsed
}

fn suspect(text: &str, ids: &[String]) -> Option<String> {
	crash_mod(&text.to_lowercase(), ids.iter().map(String::as_str)).map(str::to_owned)
}

#[derive(Debug, Default, Serialize)]
struct SplitMods {
	polyfrost: Vec<ModEntry>,
	bundled: Vec<ModEntry>,
	player_added: Vec<ModEntry>
}

fn split(
	mods: &[ModEntry],
	polyfrost: &HashSet<String>,
	bundled: &HashSet<String>
) -> SplitMods {
	let mut out = SplitMods::default();
	for entry in mods {
		if polyfrost.contains(&entry.id) {
			out.polyfrost.push(entry.clone());
		} else if bundled.contains(&entry.id) {
			out.bundled.push(entry.clone());
		} else {
			out.player_added.push(entry.clone());
		}
	}
	out
}

pub(in crate::api) struct LogFile {
	pub(in crate::api) attachment: support_attachments::Model,
	pub(in crate::api) text: String,
	pub(in crate::api) parsed: Parsed
}

pub(in crate::api) struct MessageLogs {
	pub(in crate::api) files: Vec<LogFile>,
	pub(in crate::api) complete: bool
}

impl MessageLogs {
	pub(in crate::api) fn texts(&self) -> Vec<String> {
		self.files.iter().map(|file| file.text.clone()).collect()
	}

	pub(in crate::api) fn of(&self, attachment_id: Uuid) -> Option<&LogFile> {
		self.files
			.iter()
			.find(|file| file.attachment.id == attachment_id)
	}
}

async fn mark_parsed(state: &ApiState, attachment_id: Uuid) {
	if let Err(error) = SupportAttachments::update_many()
		.col_expr(
			support_attachments::Column::ParsedAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(support_attachments::Column::Id.eq(attachment_id))
		.filter(support_attachments::Column::ParsedAt.is_null())
		.exec(&state.database)
		.await
	{
		tracing::warn!(error = %error, "couldn't mark a Discord file as parsed");
	}
}

pub(in crate::api) async fn read(
	state: &ApiState,
	message_id: i64
) -> SupportResult<MessageLogs> {
	let rows = SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.eq(message_id))
		.filter(rules::scannable())
		.filter(support_attachments::Column::GoneAt.is_null())
		.filter(
			Condition::any()
				.add(
					Condition::all()
						.add(
							support_attachments::Column::Storage
								.eq(SupportAttachmentStorage::Stored)
						)
						.add(support_attachments::Column::S3Key.is_not_null())
				)
				.add(
					support_attachments::Column::Storage
						.eq(SupportAttachmentStorage::DiscordRef)
				)
		)
		.order_by_asc(support_attachments::Column::CreatedAt)
		.all(&state.database)
		.await?;
	let mut texts = Vec::with_capacity(rows.len());
	let mut complete = true;
	let mut ticket: Option<support_tickets::Model> = None;
	for row in rows {
		match row.storage {
			SupportAttachmentStorage::Stored => {
				let Some(key) = row.s3_key.as_deref() else {
					continue;
				};
				match rules::read_log(state, key).await {
					LogRead::Read(text) => texts.push((row, text)),
					LogRead::Missing => {}
					LogRead::Failed => complete = false
				}
			}
			SupportAttachmentStorage::DiscordRef => {
				if ticket.is_none() {
					let Some(message) = SupportMessages::find_by_id(message_id)
						.one(&state.database)
						.await?
					else {
						continue;
					};
					ticket = tickets::by_id(&state.database, message.ticket_id).await?;
				}
				let Some(owner) = ticket.as_ref() else {
					continue;
				};
				match discord_bytes(state, owner, row.clone()).await {
					Ok(bytes) => {
						let text =
							redaction::redact_file(rules::log_text(&bytes)).await?;
						mark_parsed(state, row.id).await;
						texts.push((row, text));
					}
					Err(SupportError::Gone { .. } | SupportError::NotFound) => {}
					Err(error) => {
						tracing::debug!(error = %error, "couldn't read a Discord log");
						complete = false;
					}
				}
			}
		}
	}
	let files = spawn_blocking(move || {
		texts
			.into_iter()
			.map(|(attachment, text)| {
				let parsed = parse(&text, &attachment.file_name);
				LogFile {
					attachment,
					text,
					parsed
				}
			})
			.collect()
	})
	.await
	.map_err(|error| SupportError::internal(error.to_string()))?;
	Ok(MessageLogs { files, complete })
}

pub(in crate::api) struct PeekedLogs {
	pub(in crate::api) texts: Vec<String>,
	pub(in crate::api) unread: usize
}

pub(in crate::api) async fn peek(
	state: &ApiState,
	message_id: i64
) -> SupportResult<PeekedLogs> {
	let rows = SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.eq(message_id))
		.filter(rules::scannable())
		.filter(support_attachments::Column::GoneAt.is_null())
		.filter(
			Condition::any()
				.add(
					Condition::all()
						.add(
							support_attachments::Column::Storage
								.eq(SupportAttachmentStorage::Stored)
						)
						.add(support_attachments::Column::S3Key.is_not_null())
				)
				.add(
					support_attachments::Column::Storage
						.eq(SupportAttachmentStorage::DiscordRef)
				)
		)
		.order_by_asc(support_attachments::Column::CreatedAt)
		.all(&state.database)
		.await?;
	let mut peeked = PeekedLogs {
		texts: Vec::with_capacity(rows.len()),
		unread: 0
	};
	for row in rows {
		match row.storage {
			SupportAttachmentStorage::Stored => {
				let Some(key) = row.s3_key.as_deref() else {
					continue;
				};
				match rules::read_log(state, key).await {
					LogRead::Read(text) => peeked.texts.push(text),
					LogRead::Missing => {}
					LogRead::Failed => peeked.unread += 1
				}
			}
			SupportAttachmentStorage::DiscordRef => {
				let url = state
					.support_runtime
					.cipher()?
					.decrypt_opt(row.discord_url.as_deref())?;
				let Some(url) = url.filter(|_| !expired(&row)) else {
					peeked.unread += 1;
					continue;
				};
				let cap = state.settings.get().support.limits.max_reference_bytes;
				match discord::download(state.support_runtime.discord_fetch(), &url, cap)
					.await
				{
					Ok(bytes) => peeked
						.texts
						.push(redaction::redact_file(rules::log_text(&bytes)).await?),
					Err(error) => {
						tracing::debug!(error = %error, "couldn't read a Discord log for a rule test");
						peeked.unread += 1;
					}
				}
			}
		}
	}
	Ok(peeked)
}

#[derive(Default)]
struct ModSets {
	polyfrost: HashSet<String>,
	bundled: HashSet<String>,
	names: HashMap<String, String>
}

#[derive(Debug, Serialize)]
struct Suspected<'a> {
	id: &'a str,
	name: &'a str,
	version: Option<&'a str>
}

async fn mod_sets(state: &ApiState) -> SupportResult<ModSets> {
	let mut sets = ModSets::default();
	for project in SupportProjects::find()
		.filter(support_projects::Column::Archived.eq(false))
		.all(&state.database)
		.await?
	{
		let bundle = project.release_source == BUNDLES_SOURCE;
		let ids = project
			.mod_ids
			.iter()
			.map(|id| id.trim().to_ascii_lowercase())
			.filter(|id| !id.is_empty());
		if bundle {
			sets.bundled.extend(ids);
		} else {
			for id in ids {
				sets.names
					.entry(id.clone())
					.or_insert_with(|| project.name.clone());
				sets.polyfrost.insert(id);
			}
		}
	}
	Ok(sets)
}

fn summary_of(
	file: &LogFile,
	message_id: i64,
	sets: &ModSets,
	packages: &[String]
) -> (Value, Option<crashes::CrashFingerprint>) {
	let parsed = &file.parsed;
	let crash = matches!(parsed.kind, Some(LogKind::CrashReport | LogKind::GameLog))
		.then(|| crashes::crash_fingerprint(&file.text, packages))
		.flatten();
	let (polyfrost, bundled) = (&sets.polyfrost, &sets.bundled);
	let suspected = if matches!(parsed.kind, Some(LogKind::CrashReport | LogKind::HsErr))
	{
		let mut ids: Vec<String> = parsed
			.mods
			.iter()
			.map(|entry| entry.id.clone())
			.chain(polyfrost.iter().cloned())
			.chain(bundled.iter().cloned())
			.filter(|id| id.len() >= MIN_SUSPECT_CHARS)
			.collect();
		ids.sort();
		ids.dedup();
		suspect(&file.text, &ids)
	} else {
		None
	};
	let suspected_view = suspected.as_deref().map(|id| Suspected {
		id,
		name: sets
			.names
			.get(&id.to_ascii_lowercase())
			.map_or(id, String::as_str),
		version: parsed
			.mods
			.iter()
			.find(|entry| entry.id.eq_ignore_ascii_case(id))
			.and_then(|entry| entry.version.as_deref())
	});
	let summary = json!({
		"kind": parsed.kind,
		"message_id": message_id,
		"attachment_id": file.attachment.id,
		"file_name": file.attachment.file_name,
		"minecraft_version": parsed.minecraft_version,
		"loader": parsed.loader,
		"loader_version": parsed.loader_version,
		"java": parsed.java,
		"os": parsed.os,
		"renderer": parsed.renderer,
		"gpu": parsed.gpu,
		"launcher": parsed.launcher,
		"mods": split(&parsed.mods, polyfrost, bundled),
		"suspected": suspected_view,
		"suspected_mod": suspected,
		"signatures": parsed.signatures,
		"exception": parsed.exception,
		"fingerprint": crash.as_ref().map(|crash| crash.fingerprint.as_str()),
		"parsed_at": Utc::now().fixed_offset(),
	});
	(summary, crash)
}

pub(in crate::api) struct Crash {
	parsed: Parsed,
	fingerprint: crashes::CrashFingerprint
}

pub(in crate::api) async fn record_crash(
	state: &ApiState,
	ticket_id: Uuid,
	crash: &Crash
) {
	let recorded = match tickets::by_id(&state.database, ticket_id).await {
		Ok(Some(ticket)) =>
			crashes::record(state, &ticket, &crash.parsed, &crash.fingerprint).await,
		Ok(None) => Ok(()),
		Err(error) => Err(error)
	};
	if let Err(error) = recorded {
		tracing::warn!(%error, "couldn't record a crash fingerprint");
	}
}

pub(in crate::api) async fn summarize(
	state: &ApiState,
	ticket_id: Uuid,
	message_id: i64,
	logs: &MessageLogs
) -> SupportResult<(bool, Option<Crash>)> {
	let Some(best) = logs
		.files
		.iter()
		.filter_map(|file| {
			file.parsed
				.kind
				.and_then(LogKind::rank)
				.map(|rank| (rank, file))
		})
		.min_by_key(|(rank, _)| *rank)
		.map(|(_, file)| file)
	else {
		return Ok((false, None));
	};
	let sets = mod_sets(state).await?;
	let packages = state.settings.get().support.crash_packages.clone();
	let (summary, crash) = summary_of(best, message_id, &sets, &packages);
	let updated = SupportTickets::update_many()
		.col_expr(support_tickets::Column::LogSummary, Expr::value(summary))
		.filter(support_tickets::Column::Id.eq(ticket_id))
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(Expr::cust_with_values(
			"COALESCE((support_tickets.log_summary ->> 'message_id')::bigint, 0) <= $1",
			[message_id]
		))
		.exec(&state.database)
		.await?;
	if updated.rows_affected == 0 {
		return Ok((false, None));
	}
	if let Some(ticket) = tickets::by_id(&state.database, ticket_id).await? {
		state.support_runtime.staff_events().ticket_updated(&ticket);
	}
	Ok((
		true,
		crash.map(|fingerprint| Crash {
			parsed: best.parsed.clone(),
			fingerprint
		})
	))
}

pub(in crate::api) struct Intake {
	pub(in crate::api) logs: MessageLogs,
	pub(in crate::api) summarized: bool,
	pub(in crate::api) crash: Option<Crash>
}

pub(in crate::api) async fn on_message(
	state: &ApiState,
	ticket_id: Uuid,
	message_id: i64
) -> SupportResult<Option<Intake>> {
	let Some(message) = SupportMessages::find_by_id(message_id)
		.one(&state.database)
		.await?
	else {
		return Ok(None);
	};
	if message.ticket_id != ticket_id
		|| message.author_kind != SupportAuthorKind::Contact
		|| message.internal
		|| message.deleted_at.is_some()
	{
		return Ok(None);
	}
	let logs = read(state, message_id).await?;
	let (summarized, crash) = if message.awaiting_choice {
		(false, None)
	} else {
		summarize(state, ticket_id, message_id, &logs).await?
	};
	Ok(Some(Intake {
		logs,
		summarized,
		crash
	}))
}

#[cfg(test)]
mod tests {
	use std::collections::HashSet;

	use super::{LogKind, exception_of, parse, split, suspect};

	const FABRIC_LOG: &str =
		"[12:00:00] [main/INFO]: Loading Minecraft 1.21.4 with Fabric Loader \
		 0.16.9\n[12:00:00] [main/INFO]: Loading 5 mods:\n\t- fabric-api \
		 0.110.0+1.21.4\n\t   |-- fabric-api-base 0.4.52\n\t- fabricloader 0.16.9\n\t- \
		 java 21\n\t- minecraft 1.21.4\n\t- sodium 0.6.5+mc1.21.4\n\t- voxy \
		 0.1.9\n[12:00:01] [Render thread/INFO]: OpenGL Renderer: NVIDIA GeForce RTX \
		 3060/PCIe/SSE2\nC:\\Users\\<user>\\AppData\\Roaming\\Polyfrost\\OneClient\\\
		 clusters\\a\n";

	const CRASH: &str =
		"---- Minecraft Crash Report ----\njava.lang.NullPointerException\n\tat \
		 net.caffeinemc.mods.sodium.client.Foo.bar(Foo.java:1)\n\n-- System Details \
		 --\n\tMinecraft Version: 1.21.4\n\tOperating System: Windows 11 (amd64) \
		 version 10.0\n\tJava Version: 21.0.5, Eclipse Adoptium\n\tFabric Mods: \
		 \n\t\tfabric-api: Fabric API 0.110.0+1.21.4\n\t\t\tfabric-api-base: Fabric API \
		 Base 0.4.52\n\t\tpolyplus: PolyPlus 1.2.0\n\t\tsodium: Sodium \
		 0.6.5\n\tLaunched Version: fabric-loader-0.16.9-1.21.4\n\tGraphics card #0 \
		 name: AMD Radeon RX 6600\n";

	#[test]
	fn fabric_logs_give_versions_mods_and_setup() {
		let parsed = parse(FABRIC_LOG, "latest.log");
		assert_eq!(parsed.kind, Some(LogKind::GameLog));
		assert_eq!(parsed.minecraft_version.as_deref(), Some("1.21.4"));
		assert_eq!(parsed.loader.as_deref(), Some("fabric"));
		assert_eq!(parsed.loader_version.as_deref(), Some("0.16.9"));
		assert_eq!(parsed.java.as_deref(), Some("21"));
		assert_eq!(parsed.os.as_deref(), Some("Windows"));
		assert_eq!(parsed.gpu.as_deref(), Some("NVIDIA GeForce RTX 3060"));
		assert_eq!(parsed.renderer.as_deref(), Some("opengl"));
		assert_eq!(parsed.launcher.as_deref(), Some("oneclient"));
		let ids: Vec<&str> = parsed.mods.iter().map(|entry| entry.id.as_str()).collect();
		assert_eq!(ids, ["fabric-api", "sodium", "voxy"]);
	}

	#[test]
	fn ornithe_logs_report_the_ornithe_loader() {
		let log = "[12:00:00] [main/INFO]: Loading Minecraft 1.8.9 with Fabric Loader \
		           0.16.14\n[12:00:00] [main/INFO]: Loading 4 mods:\n\t- betterhurtcam \
		           1.15.2\n\t- fabricloader 0.16.14\n\t- minecraft 1.8.9\n\t- oneconfig \
		           1.0.0\n\t   |-- hypixel-mod-api 1.0.2\n\t   |    \\-- \
		           net_hypixel_mod-api 1.0.2\n\t   \\-- polyui 1.0.0\n\t- osl \
		           0.16.3\n\t   |-- osl-core 0.6.0\n";
		let parsed = parse(log, "latest.log");
		assert_eq!(parsed.minecraft_version.as_deref(), Some("1.8.9"));
		assert_eq!(parsed.loader.as_deref(), Some("ornithe"));
		assert_eq!(parsed.loader_version.as_deref(), Some("0.16.14"));
		assert_eq!(parse(FABRIC_LOG, "latest.log").loader.as_deref(), Some("fabric"));
	}

	#[test]
	fn crash_reports_read_the_system_details() {
		let parsed = parse(CRASH, "crash-2026-12-09_10.00.00-client.txt");
		assert_eq!(parsed.kind, Some(LogKind::CrashReport));
		assert_eq!(parsed.minecraft_version.as_deref(), Some("1.21.4"));
		assert_eq!(parsed.loader.as_deref(), Some("fabric"));
		assert_eq!(parsed.java.as_deref(), Some("21.0.5"));
		assert_eq!(
			parsed.os.as_deref(),
			Some("Windows 11 (amd64) version 10.0")
		);
		assert_eq!(parsed.gpu.as_deref(), Some("AMD Radeon RX 6600"));
		let ids: Vec<&str> = parsed.mods.iter().map(|entry| entry.id.as_str()).collect();
		assert_eq!(ids, ["fabric-api", "polyplus", "sodium"]);
		let ids = ["polyplus".to_owned(), "sodium".to_owned()];
		assert_eq!(suspect(CRASH, &ids).as_deref(), Some("sodium"));
	}

	#[test]
	fn the_crash_reports_backend_wins_over_the_graphics_card_line() {
		let report = format!("{CRASH}\tGraphics Backend: Vulkan\n");
		let parsed = parse(&report, "crash-2026-12-13_10.50.55-client.txt");
		assert_eq!(parsed.renderer.as_deref(), Some("vulkan"));
		assert_eq!(parsed.gpu.as_deref(), Some("AMD Radeon RX 6600"));
	}

	#[test]
	fn other_files_are_told_apart() {
		assert_eq!(
			parse(
				"# A fatal error has been detected by the Java Runtime Environment",
				"x.log"
			)
			.kind,
			Some(LogKind::HsErr)
		);
		assert_eq!(
			parse(
				"2026-12-09T10:00:00Z  INFO oneclient_core::game: launching",
				"a.log"
			)
			.kind,
			Some(LogKind::LauncherLog)
		);
		assert_eq!(parse("hello", "notes.txt").kind, None);
		let tl = parse(
			"[main/INFO]: path C:\\Users\\<user>\\AppData\\Roaming\\.tlauncher\\x",
			"latest.log"
		);
		assert_eq!(tl.launcher.as_deref(), Some("tlauncher"));
		assert!(tl.signatures.contains(&"tlauncher"));
	}

	#[test]
	fn mods_split_into_polyfrost_bundled_and_player_added() {
		let parsed = parse(CRASH, "crash.txt");
		let polyfrost: HashSet<String> = ["polyplus".to_owned()].into();
		let bundled: HashSet<String> = ["sodium".to_owned()].into();
		let split = split(&parsed.mods, &polyfrost, &bundled);
		assert_eq!(split.polyfrost.len(), 1);
		assert_eq!(split.bundled.len(), 1);
		assert_eq!(split.player_added[0].id, "fabric-api");
	}

	#[test]
	fn stack_trace_exception_is_kept_apart() {
		let report = "---- Minecraft Crash Report ----\nDescription: Ticking \
		              entity\n\njava.lang.NullPointerException: Cannot invoke \
		              \"Object.toString()\"\n\tat \
		              net.minecraft.class_1.method_2(class_1.java:10)\nCaused by: \
		              java.lang.IllegalStateException: nope\n\tat a.b.C.d(C.java:1)\n";
		let found = exception_of(report);
		assert_eq!(
			found.as_ref().map(|found| found.kind.as_str()),
			Some("java.lang.NullPointerException")
		);
		assert_eq!(
			found.as_ref().and_then(|found| found.at.as_deref()),
			Some("class_1")
		);
		assert_eq!(
			found.and_then(|found| found.message).as_deref(),
			Some("Cannot invoke \"Object.toString()\"")
		);
		let thread = "Exception in thread \"main\" java.lang.StackOverflowError\n\tat \
		              a.B.c(B.java:2)\n";
		assert_eq!(
			exception_of(thread).map(|found| found.kind),
			Some("java.lang.StackOverflowError".to_owned())
		);
		assert_eq!(
			exception_of("java.lang.Error: no frame follows\nplain line\n"),
			None
		);
		let mixin = "java.lang.RuntimeException: boom\n\tat \
		             java.base/java.lang.reflect.Method.invoke(Method.java:1)\n\tat \
		             kotlinx.coroutines.A.b(A.kt:2)\n\tat \
		             com.example.FooMixin.handler$abc(FooMixin.java:5) ~[foo.jar:?]\n";
		assert_eq!(
			exception_of(mixin).and_then(|found| found.at),
			Some("FooMixin".to_owned())
		);
		let runtime = "java.lang.AssertionError: deep\n\tat \
		               jdk.internal.Foo.bar(Foo.java:2)\n\tat \
		               sun.misc.Unsafe.park(Unsafe.java:3)\nnext line\n\tat \
		               com.example.Late.x(Late.java:1)\n";
		let found = exception_of(runtime);
		assert_eq!(
			found.as_ref().map(|found| found.kind.as_str()),
			Some("java.lang.AssertionError")
		);
		assert_eq!(found.and_then(|found| found.at), None);
		assert!(parse(report, "crash-2026.txt").signatures.is_empty());
	}
}
