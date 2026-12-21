use std::{
	borrow::Cow,
	collections::{HashMap, HashSet},
	io::{Cursor, Read},
	time::Duration
};

use chrono::{DateTime, Utc};
use reqwest::{Client, header::ACCEPT};
use serde::Deserialize;
use serde_json::{Value, to_string};
use thiserror::Error;
use zip::ZipArchive;

use crate::api::support::{github::GitHubApp, versions::at_least};

const MODRINTH_API: &str = "https://api.modrinth.com/v2";
const BUNDLES_HOST: &str = "https://data-v2.polyfrost.org";
const BUNDLES_METADATA: &str = "/oneclient/bundles/metadata.json";
const BUNDLES_MODS: &str = "/oneclient/mods.json";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PACK_BYTES: usize = 20 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 4 * 1024 * 1024;
const VERSION_CHUNK: usize = 100;
const BUNDLE_INSTANCE_TYPES: [&str; 2] = ["bundle", "oneclient_bundle"];

#[derive(Debug, Error)]
pub(super) enum SourceError {
	#[error("request failed: {0}")]
	Request(#[from] reqwest::Error),
	#[error("answered {0}")]
	Status(u16),
	#[error("the bundle pack couldn't be read: {0}")]
	Pack(String),
	#[error("the project has no release_ref")]
	NoReference,
	#[error("GitHub: {0}")]
	GitHub(String)
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct ModrinthVersion {
	#[serde(default)]
	pub(super) id: Option<String>,
	pub(super) version_number: String,
	#[serde(default)]
	pub(super) changelog: Option<String>,
	#[serde(default)]
	pub(super) date_published: Option<DateTime<Utc>>,
	#[serde(default)]
	pub(super) game_versions: Vec<String>,
	#[serde(default)]
	pub(super) loaders: Vec<String>
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Facts {
	pub(super) minecraft: Option<String>,
	pub(super) loader: Option<String>,
	pub(super) bundle: bool
}

fn text_field(value: Option<&Value>, keys: &[&str]) -> Option<String> {
	let object = value?.as_object()?;
	keys.iter()
		.find_map(|key| object.get(*key).and_then(Value::as_str))
		.map(|text| text.trim().to_lowercase())
		.filter(|text| !text.is_empty())
}

impl Facts {
	pub(super) fn of(client_info: Option<&Value>, log_summary: Option<&Value>) -> Self {
		let minecraft_keys = ["minecraft_version", "minecraft", "mc_version"];
		let loader_keys = ["loader", "mod_loader"];
		Self {
			minecraft: text_field(client_info, &minecraft_keys)
				.or_else(|| text_field(log_summary, &minecraft_keys)),
			loader: text_field(client_info, &loader_keys)
				.or_else(|| text_field(log_summary, &loader_keys)),
			bundle: text_field(client_info, &["instance_type"])
				.is_some_and(|kind| BUNDLE_INSTANCE_TYPES.contains(&kind.as_str()))
		}
	}

	pub(super) fn fits(&self, minecraft: &str, loader: &str) -> bool {
		self.minecraft
			.as_deref()
			.is_none_or(|known| known.eq_ignore_ascii_case(minecraft))
			&& self
				.loader
				.as_deref()
				.is_none_or(|known| known.eq_ignore_ascii_case(loader))
	}
}

pub(super) fn modrinth_out(
	versions: &[ModrinthVersion],
	facts: &Facts,
	target: &str
) -> bool {
	versions.iter().any(|version| {
		at_least(&version.version_number, target)
			&& facts.minecraft.as_deref().is_none_or(|minecraft| {
				version
					.game_versions
					.iter()
					.any(|known| known.eq_ignore_ascii_case(minecraft))
			}) && facts.loader.as_deref().is_none_or(|loader| {
			version
				.loaders
				.iter()
				.any(|known| known.eq_ignore_ascii_case(loader))
		})
	})
}

#[derive(Debug, Clone, Default)]
pub(super) struct BundledMod {
	pub(super) project: String,
	pub(super) version: String
}

#[derive(Debug, Default)]
pub(super) struct BundleIndex {
	pub(super) packs: HashMap<(String, String), Vec<BundledMod>>,
	slugs: HashMap<String, String>
}

impl BundleIndex {
	fn project_id(&self, project: &str) -> String {
		let lowered = project.to_lowercase();
		match self.slugs.get(&lowered) {
			Some(id) => id.clone(),
			None if project.contains('/') => lowered,
			None => project.to_owned()
		}
	}

	/// Any pack the facts fit ships the project, whatever its version.
	pub(super) fn ships(&self, facts: &Facts, project: &str) -> bool {
		let project = self.project_id(project);
		self.packs
			.iter()
			.filter(|((minecraft, loader), _)| facts.fits(minecraft, loader))
			.any(|(_, mods)| mods.iter().any(|bundled| bundled.project == project))
	}

	pub(super) fn has(&self, facts: &Facts, project: &str, target: &str) -> bool {
		let project = self.project_id(project);
		self.packs
			.iter()
			.filter(|((minecraft, loader), _)| facts.fits(minecraft, loader))
			.any(|(_, mods)| {
				let mut found = mods
					.iter()
					.filter(|bundled| bundled.project == project)
					.peekable();
				found.peek().is_some()
					&& found.all(|bundled| at_least(&bundled.version, target))
			})
	}
}

#[derive(Debug, Deserialize)]
struct Metadata {
	versions: HashMap<String, HashMap<String, Vec<Pack>>>
}

#[derive(Debug, Deserialize)]
struct Pack {
	path: String,
	sha1: String
}

#[derive(Debug, Deserialize)]
struct PackIndex {
	#[serde(default = "enabled_by_default")]
	enabled: bool,
	#[serde(default)]
	files: Vec<PackFile>
}

#[derive(Debug, Deserialize)]
struct PackFile {
	#[serde(default)]
	id: Option<String>,
	#[serde(default)]
	downloads: Vec<String>,
	#[serde(default = "enabled_by_default")]
	enabled: bool
}

fn enabled_by_default() -> bool { true }

#[derive(Debug, Deserialize)]
struct ModsFeed {
	#[serde(default, rename = "modIdsComplete")]
	complete: bool,
	#[serde(default)]
	mods: Vec<FeedMod>,
	#[serde(default)]
	unlisted: Vec<FeedMod>
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct FeedMod {
	#[serde(default, rename = "modIds")]
	pub(super) mod_ids: Vec<String>,
	#[serde(default)]
	pub(super) builds: Vec<FeedBuild>
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct FeedBuild {
	#[serde(rename = "minecraftVersion")]
	pub(super) minecraft: String,
	#[serde(default)]
	pub(super) loader: Option<String>,
	#[serde(default)]
	pub(super) url: Option<String>,
	/// The packwiz id the bundle index lists this file under; see `read_index`.
	#[serde(default)]
	pub(super) id: Option<String>,
	#[serde(default, rename = "modIds")]
	pub(super) mod_ids: Vec<String>
}

#[derive(Debug, Default)]
pub(super) struct BundledMods {
	pub(super) complete: bool,
	pub(super) mods: Vec<FeedMod>
}

#[derive(Debug, Deserialize)]
struct VersionName {
	id: String,
	version_number: String
}

#[derive(Debug, Deserialize)]
struct ProjectName {
	id: String,
	slug: String
}

#[derive(Debug, Deserialize)]
pub(super) struct GitHubRelease {
	pub(super) tag_name: String,
	#[serde(default)]
	draft: bool,
	#[serde(default)]
	pub(super) published_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub(super) body: Option<String>,
	#[serde(default)]
	pub(super) html_url: Option<String>
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PackVersion {
	Modrinth(String),
	Tag(String)
}

#[derive(Debug, Clone)]
struct PackMod {
	project: String,
	version: PackVersion
}

#[derive(Default)]
pub(super) struct Sources {
	packs: HashMap<String, (String, Vec<PackMod>)>,
	version_numbers: HashMap<String, String>,
	project_slugs: HashMap<String, String>
}

pub(super) fn version_ref(url: &str) -> Option<(String, String)> {
	let rest = url.split("/data/").nth(1)?;
	let mut parts = rest.split('/');
	let project = parts.next()?.to_owned();
	if parts.next()? != "versions" {
		return None;
	}
	let version = parts.next()?.to_owned();
	(!project.is_empty() && !version.is_empty()).then_some((project, version))
}

/// Older Modrinth file URLs carry the version number where newer ones carry the ID.
/// One such value in a lookup by ID makes Modrinth refuse the whole batch.
fn pack_version(segment: String) -> PackVersion {
	let id = segment.len() == 8 && segment.bytes().all(|byte| byte.is_ascii_alphanumeric());
	if id {
		return PackVersion::Modrinth(segment);
	}
	PackVersion::Tag(
		urlencoding::decode(&segment).map_or_else(|_| segment.clone(), Cow::into_owned)
	)
}

pub(super) fn github_ref(url: &str) -> Option<(String, String)> {
	let rest = url
		.strip_prefix("https://github.com/")
		.or_else(|| url.strip_prefix("http://github.com/"))?;
	let mut parts = rest.split('/');
	let owner = parts.next()?;
	let repo = parts.next()?;
	if parts.next()? != "releases" || parts.next()? != "download" {
		return None;
	}
	let tag = urlencoding::decode(parts.next()?).ok()?.into_owned();
	parts.next()?;
	(!owner.is_empty() && !repo.is_empty() && !tag.is_empty())
		.then(|| (format!("{owner}/{repo}").to_lowercase(), tag))
}

/// The project a bundle index file is keyed by: its packwiz id for a Modrinth
/// download, as `read_index` does, so feed builds and the index agree.
pub(super) fn index_project(url: &str, id: Option<&str>) -> Option<String> {
	match (version_ref(url), id) {
		(Some(_), Some(id)) => Some(id.to_owned()),
		_ => bundle_project(url)
	}
}

pub(super) fn bundle_project(url: &str) -> Option<String> {
	version_ref(url)
		.map(|(project, _)| project)
		.or_else(|| github_ref(url).map(|(project, _)| project))
}

fn read_index(bytes: Vec<u8>) -> Result<Vec<PackMod>, SourceError> {
	let mut archive = ZipArchive::new(Cursor::new(bytes))
		.map_err(|error| SourceError::Pack(error.to_string()))?;
	let file = archive
		.by_name("modrinth.index.json")
		.map_err(|error| SourceError::Pack(error.to_string()))?;
	let mut text = String::new();
	file.take(MAX_INDEX_BYTES)
		.read_to_string(&mut text)
		.map_err(|error| SourceError::Pack(error.to_string()))?;
	let index: PackIndex = serde_json::from_str(&text)
		.map_err(|error| SourceError::Pack(error.to_string()))?;
	if !index.enabled {
		return Ok(Vec::new());
	}
	Ok(index
		.files
		.into_iter()
		.filter(|file| file.enabled)
		.filter_map(|file| {
			file.downloads.iter().find_map(|url| {
				version_ref(url)
					.map(|(project, version)| PackMod {
						project: file.id.clone().unwrap_or(project),
						version: pack_version(version)
					})
					.or_else(|| {
						github_ref(url).map(|(project, tag)| PackMod {
							project,
							version: PackVersion::Tag(tag)
						})
					})
			})
		})
		.collect())
}

async fn get_json<T: for<'de> Deserialize<'de>>(
	client: &Client,
	url: &str,
	query: &[(&str, String)]
) -> Result<T, SourceError> {
	let response = client
		.get(url)
		.query(query)
		.header(ACCEPT, "application/json")
		.timeout(REQUEST_TIMEOUT)
		.send()
		.await?;
	if !response.status().is_success() {
		return Err(SourceError::Status(response.status().as_u16()));
	}
	Ok(response.json().await?)
}

impl Sources {
	pub(super) async fn modrinth(
		&self,
		client: &Client,
		reference: Option<&str>
	) -> Result<Vec<ModrinthVersion>, SourceError> {
		let reference = reference
			.map(str::trim)
			.filter(|reference| !reference.is_empty())
			.ok_or(SourceError::NoReference)?;
		get_json(
			client,
			&format!("{MODRINTH_API}/project/{reference}/version"),
			&[]
		)
		.await
	}

	pub(super) async fn github(
		&self,
		client: &Client,
		github: &GitHubApp,
		reference: Option<&str>
	) -> Result<Vec<GitHubRelease>, SourceError> {
		let repo = reference
			.map(str::trim)
			.filter(|reference| reference.contains('/'))
			.ok_or(SourceError::NoReference)?;
		let releases: Vec<GitHubRelease> = github
			.read_public(client, repo, "releases?per_page=50")
			.await
			.map_err(|error| SourceError::GitHub(error.to_string()))?;
		Ok(releases
			.into_iter()
			.filter(|release| !release.draft)
			.collect())
	}

	pub(super) async fn github_dated(
		&self,
		client: &Client,
		github: &GitHubApp,
		reference: Option<&str>
	) -> Result<Vec<(String, Option<DateTime<Utc>>)>, SourceError> {
		Ok(self
			.github(client, github, reference)
			.await?
			.into_iter()
			.map(|release| (release.tag_name, release.published_at))
			.collect())
	}

	async fn name_versions(
		&mut self,
		client: &Client,
		ids: Vec<String>
	) -> Result<(), SourceError> {
		let missing: Vec<String> = ids
			.into_iter()
			.collect::<HashSet<_>>()
			.into_iter()
			.filter(|id| !self.version_numbers.contains_key(id))
			.collect();
		for chunk in missing.chunks(VERSION_CHUNK) {
			let ids =
				to_string(chunk).map_err(|error| SourceError::Pack(error.to_string()))?;
			let named: Vec<VersionName> =
				get_json(client, &format!("{MODRINTH_API}/versions"), &[("ids", ids)])
					.await?;
			for version in named {
				self.version_numbers
					.insert(version.id, version.version_number);
			}
		}
		Ok(())
	}

	async fn name_projects(
		&mut self,
		client: &Client,
		ids: Vec<String>
	) -> Result<(), SourceError> {
		let missing: Vec<String> = ids
			.into_iter()
			.collect::<HashSet<_>>()
			.into_iter()
			.filter(|id| !self.project_slugs.contains_key(id))
			.collect();
		for chunk in missing.chunks(VERSION_CHUNK) {
			let ids =
				to_string(chunk).map_err(|error| SourceError::Pack(error.to_string()))?;
			let named: Vec<ProjectName> =
				get_json(client, &format!("{MODRINTH_API}/projects"), &[("ids", ids)])
					.await?;
			for project in named {
				self.project_slugs.insert(project.id, project.slug);
			}
		}
		Ok(())
	}

	pub(super) async fn bundles(
		&mut self,
		client: &Client
	) -> Result<BundleIndex, SourceError> {
		let metadata: Metadata =
			get_json(client, &format!("{BUNDLES_HOST}{BUNDLES_METADATA}"), &[]).await?;
		let mut index = BundleIndex::default();
		let mut seen = HashSet::new();
		for (minecraft, loaders) in metadata.versions {
			for (loader, packs) in loaders {
				let mut mods = Vec::new();
				for pack in packs {
					seen.insert(pack.path.clone());
					let fresh = self
						.packs
						.get(&pack.path)
						.is_some_and(|(sha1, _)| sha1.eq_ignore_ascii_case(&pack.sha1));
					if !fresh {
						let entries = self.download_pack(client, &pack.path).await?;
						self.packs
							.insert(pack.path.clone(), (pack.sha1.clone(), entries));
					}
					if let Some((_, entries)) = self.packs.get(&pack.path) {
						mods.extend(entries.iter().cloned());
					}
				}
				self.name_versions(
					client,
					mods.iter()
						.filter_map(|entry| match &entry.version {
							PackVersion::Modrinth(id) => Some(id.clone()),
							PackVersion::Tag(_) => None
						})
						.collect()
				)
				.await?;
				// A version Modrinth didn't name stays in with no number, so the pack
				// still ships the mod but never counts as having a fix.
				let named = mods
					.into_iter()
					.map(|entry| {
						let version = match entry.version {
							PackVersion::Modrinth(id) =>
								self.version_numbers.get(&id).cloned().unwrap_or_default(),
							PackVersion::Tag(tag) => tag
						};
						BundledMod {
							version,
							project: entry.project
						}
					})
					.collect();
				index
					.packs
					.insert((minecraft.to_lowercase(), loader.to_lowercase()), named);
			}
		}
		self.packs.retain(|path, _| seen.contains(path));
		let projects: HashSet<String> = index
			.packs
			.values()
			.flatten()
			.filter(|bundled| !bundled.project.contains('/'))
			.map(|bundled| bundled.project.clone())
			.collect();
		self.name_projects(client, projects.iter().cloned().collect())
			.await?;
		for project in projects {
			if let Some(slug) = self.project_slugs.get(&project) {
				index.slugs.insert(slug.to_lowercase(), project);
			}
		}
		Ok(index)
	}

	pub(super) async fn bundled_mods(
		&self,
		client: &Client
	) -> Result<BundledMods, SourceError> {
		let feed: ModsFeed =
			get_json(client, &format!("{BUNDLES_HOST}{BUNDLES_MODS}"), &[]).await?;
		Ok(BundledMods {
			complete: feed.complete,
			mods: feed.mods.into_iter().chain(feed.unlisted).collect()
		})
	}

	async fn download_pack(
		&self,
		client: &Client,
		path: &str
	) -> Result<Vec<PackMod>, SourceError> {
		if !path.starts_with('/') || path.contains("..") {
			return Err(SourceError::Pack(format!("unexpected pack path {path}")));
		}
		let response = client
			.get(format!("{BUNDLES_HOST}{path}"))
			.timeout(REQUEST_TIMEOUT)
			.send()
			.await?;
		if !response.status().is_success() {
			return Err(SourceError::Status(response.status().as_u16()));
		}
		if response
			.content_length()
			.is_some_and(|length| length > MAX_PACK_BYTES as u64)
		{
			return Err(SourceError::Pack("the pack is too big".to_owned()));
		}
		let bytes = response.bytes().await?;
		if bytes.len() > MAX_PACK_BYTES {
			return Err(SourceError::Pack("the pack is too big".to_owned()));
		}
		read_index(bytes.to_vec())
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{
		super::super::logs::parse,
		BundleIndex,
		BundledMod,
		Facts,
		ModrinthVersion,
		PackVersion,
		index_project,
		modrinth_out,
		pack_version,
		version_ref
	};

	fn version(number: &str, games: &[&str], loaders: &[&str]) -> ModrinthVersion {
		ModrinthVersion {
			id: None,
			version_number: number.to_owned(),
			changelog: None,
			date_published: None,
			game_versions: games.iter().map(|&game| game.to_owned()).collect(),
			loaders: loaders.iter().map(|&loader| loader.to_owned()).collect()
		}
	}

	#[test]
	fn modrinth_fixes_count_only_for_the_players_version_and_loader() {
		let versions = vec![
			version("1.4.32", &["1.21.1"], &["fabric"]),
			version("1.4.31", &["1.21.4"], &["fabric"]),
		];
		let on = |minecraft: Option<&str>, loader: Option<&str>| Facts {
			minecraft: minecraft.map(str::to_owned),
			loader: loader.map(str::to_owned),
			bundle: false
		};
		assert!(modrinth_out(
			&versions,
			&on(Some("1.21.1"), Some("fabric")),
			"1.4.32"
		));
		assert!(!modrinth_out(
			&versions,
			&on(Some("1.21.4"), Some("fabric")),
			"1.4.32"
		));
		assert!(!modrinth_out(
			&versions,
			&on(Some("1.21.1"), Some("forge")),
			"1.4.32"
		));
		assert!(modrinth_out(&versions, &on(None, None), "1.4.32"));
	}

	#[test]
	fn facts_come_from_client_info_then_the_log_summary() {
		let info = json!({ "minecraft_version": "1.21.1", "instance_type": "bundle" });
		let summary = json!({ "loader": "Fabric" });
		let facts = Facts::of(Some(&info), Some(&summary));
		assert_eq!(facts.minecraft.as_deref(), Some("1.21.1"));
		assert_eq!(facts.loader.as_deref(), Some("fabric"));
		assert!(facts.bundle);
		assert_eq!(Facts::of(None, None), Facts::default());
	}

	#[test]
	fn bundle_downloads_name_the_project_and_version() {
		assert_eq!(
			version_ref("https://cdn.modrinth.com/data/5lvjfaRs/versions/sONVk6J8/CleanF3-0.4.10.jar"),
			Some(("5lvjfaRs".to_owned(), "sONVk6J8".to_owned()))
		);
		assert_eq!(version_ref("https://example.com/file.jar"), None);
	}

	#[test]
	fn version_numbers_in_old_urls_are_not_looked_up_as_ids() {
		assert_eq!(
			pack_version("sONVk6J8".to_owned()),
			PackVersion::Modrinth("sONVk6J8".to_owned())
		);
		for segment in ["1.1.1+1.17", "1.1.1%2B1.17"] {
			assert_eq!(
				pack_version(segment.to_owned()),
				PackVersion::Tag("1.1.1+1.17".to_owned())
			);
		}
	}

	#[test]
	fn bundles_match_the_players_pack() {
		let mut index = BundleIndex::default();
		index
			.packs
			.insert(("1.21.1".to_owned(), "fabric".to_owned()), vec![
				BundledMod {
					project: "abc".to_owned(),
					version: "2.0.0".to_owned()
				},
			]);
		let facts = Facts {
			minecraft: Some("1.21.1".to_owned()),
			loader: Some("fabric".to_owned()),
			bundle: true
		};
		assert!(index.has(&facts, "abc", "2.0.0"));
		assert!(!index.has(&facts, "abc", "2.0.1"));
		let other = Facts {
			minecraft: Some("1.21.4".to_owned()),
			..facts
		};
		assert!(!index.has(&other, "abc", "1.0.0"));
	}

	#[test]
	fn log_only_ornithe_tickets_match_the_ornithe_bundle() {
		let mut index = BundleIndex::default();
		index
			.packs
			.insert(("1.8.9".to_owned(), "ornithe".to_owned()), vec![BundledMod {
				project: "betterhurtcam".to_owned(),
				version: "1.15.3".to_owned()
			}]);
		let log = "[main/INFO]: Loading Minecraft 1.8.9 with Fabric Loader \
		           0.16.14\n[main/INFO]: Loading 2 mods:\n\t- betterhurtcam 1.15.2\n\t- \
		           osl 0.16.3\n";
		let parsed = parse(log, "latest.log");
		let summary = json!({
			"minecraft_version": parsed.minecraft_version,
			"loader": parsed.loader
		});
		let facts = Facts::of(None, Some(&summary));
		assert!(index.has(&facts, "betterhurtcam", "1.15.3"));
		assert!(!index.has(&facts, "betterhurtcam", "1.15.4"));
	}

	#[test]
	fn feed_builds_key_by_the_packwiz_id() {
		let modrinth = "https://cdn.modrinth.com/data/DQKdq5re/versions/LkOyvGps/a.jar";
		let github = "https://github.com/Polyfrost/AutoText/releases/download/0.1.2/a.jar";
		assert_eq!(
			index_project(modrinth, Some("betterhurtcam")).as_deref(),
			Some("betterhurtcam")
		);
		assert_eq!(index_project(modrinth, None).as_deref(), Some("DQKdq5re"));
		assert_eq!(
			index_project(github, Some("polyfrost-autotext")).as_deref(),
			Some("polyfrost/autotext")
		);
	}
}
