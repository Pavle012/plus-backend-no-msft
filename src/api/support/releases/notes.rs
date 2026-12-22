use std::{
	cmp::Ordering,
	collections::{HashMap, HashSet}
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use entities::{prelude::*, support_projects, support_release_notes};
use reqwest::StatusCode;
use sea_orm::{
	ColumnTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	Set,
	sea_query::OnConflict
};
use serde_json::Value;
use uuid::Uuid;

use super::{
	SOURCE_GITHUB,
	sources::{GitHubRelease, ModrinthVersion}
};
use crate::api::{
	ApiState,
	support::{github::GitHubError, versions::compare}
};

const NOTES_PER_CHECK: usize = 3;
const MAX_NOTE_CHARS: usize = 20_000;
const CHANGELOG_FILE: &str = "CHANGELOG.md";

#[derive(Debug, Clone)]
pub(super) struct Release {
	version: String,
	released_at: Option<DateTime<Utc>>,
	body: Option<String>,
	url: Option<String>
}

fn clean(text: Option<&str>) -> Option<String> {
	let text = text?.trim();
	let placeholder = text
		.trim_end_matches('.')
		.eq_ignore_ascii_case("no changelog provided");
	(!text.is_empty() && !placeholder).then(|| text.chars().take(MAX_NOTE_CHARS).collect())
}

pub(super) fn from_modrinth(
	project: &support_projects::Model,
	versions: &[ModrinthVersion]
) -> Vec<Release> {
	let reference = project
		.release_ref
		.as_deref()
		.map(str::trim)
		.filter(|reference| !reference.is_empty());
	let mut releases: Vec<Release> = Vec::new();
	let mut index: HashMap<String, usize> = HashMap::new();
	for version in versions {
		let number = version.version_number.trim();
		if number.is_empty() {
			continue;
		}
		let url = version
			.id
			.as_deref()
			.zip(reference)
			.map(|(id, reference)| {
				format!("https://modrinth.com/project/{reference}/version/{id}")
			});
		let body = clean(version.changelog.as_deref());
		match index.get(number) {
			Some(&at) => {
				let release = &mut releases[at];
				if release.body.is_none() {
					release.body = body;
				}
				if version.date_published.is_some_and(|published| {
					release
						.released_at
						.is_none_or(|known| published < known)
				}) {
					release.released_at = version.date_published;
					if url.is_some() {
						release.url = url;
					}
				}
			}
			None => {
				index.insert(number.to_owned(), releases.len());
				releases.push(Release {
					version: number.to_owned(),
					released_at: version.date_published,
					body,
					url
				});
			}
		}
	}
	releases
}

pub(super) fn from_github(found: &[GitHubRelease]) -> Vec<Release> {
	found
		.iter()
		.filter(|release| !release.tag_name.trim().is_empty())
		.map(|release| Release {
			version: release.tag_name.trim().to_owned(),
			released_at: release.published_at,
			body: clean(release.body.as_deref()),
			url: release.html_url.clone()
		})
		.collect()
}

pub(super) fn from_backend(version: Option<&str>) -> Vec<Release> {
	version
		.map(str::trim)
		.filter(|version| !version.is_empty())
		.map(|version| Release {
			version: version.to_owned(),
			released_at: None,
			body: None,
			url: None
		})
		.into_iter()
		.collect()
}

fn newest(mut releases: Vec<Release>) -> Vec<Release> {
	releases.sort_by(|left, right| match (left.released_at, right.released_at) {
		(Some(left), Some(right)) => right.cmp(&left),
		(Some(_), None) => Ordering::Less,
		(None, Some(_)) => Ordering::Greater,
		(None, None) => compare(&right.version, &left.version).unwrap_or(Ordering::Equal)
	});
	releases.truncate(NOTES_PER_CHECK);
	releases
}

fn bare(version: &str) -> &str {
	let version = version.trim();
	version.strip_prefix(['v', 'V']).unwrap_or(version)
}

fn same_version(found: &str, version: &str) -> bool {
	bare(found).eq_ignore_ascii_case(bare(version))
		|| compare(found, version) == Some(Ordering::Equal)
}

fn heading(line: &str) -> Option<&str> {
	let rest = line.trim_end().strip_prefix("## ")?.trim();
	let name = match rest.strip_prefix('[') {
		Some(inner) => inner.split(']').next()?,
		None => rest.split_whitespace().next()?
	};
	Some(name.trim())
}

fn link_definition(line: &str) -> bool {
	line.starts_with('[') && line.contains("]: ")
}

fn section(text: &str, version: &str) -> Option<String> {
	let mut lines = text.lines();
	lines.find(|line| heading(line).is_some_and(|found| same_version(found, version)))?;
	let body: Vec<&str> = lines
		.take_while(|line| heading(line).is_none() && !link_definition(line))
		.collect();
	clean(Some(&body.join("\n")))
}

fn refs(version: &str) -> Vec<Option<String>> {
	let trimmed = version.trim();
	let bare = bare(trimmed);
	let core = bare.split('+').next().unwrap_or(bare);
	let mut refs: Vec<Option<String>> = Vec::new();
	for candidate in [
		trimmed.to_owned(),
		format!("v{bare}"),
		bare.to_owned(),
		format!("v{core}"),
		core.to_owned()
	] {
		let candidate =
			Some(candidate).filter(|candidate| !candidate.is_empty() && candidate != "v");
		if candidate.is_some() && !refs.contains(&candidate) {
			refs.push(candidate);
		}
	}
	refs.push(None);
	refs
}

fn decode(content: &Value) -> Option<String> {
	if content.get("type").and_then(Value::as_str) != Some("file")
		|| content.get("encoding").and_then(Value::as_str) != Some("base64")
	{
		return None;
	}
	let packed: String = content
		.get("content")
		.and_then(Value::as_str)?
		.chars()
		.filter(|ch| !ch.is_whitespace())
		.collect();
	String::from_utf8(STANDARD.decode(packed).ok()?).ok()
}

enum Changelog {
	Found { text: String, url: String },
	Missing
}

async fn changelog(
	state: &ApiState,
	repo: &str,
	version: &str
) -> Result<Changelog, GitHubError> {
	let github = state.support_runtime.github();
	for reference in refs(version) {
		let path = match &reference {
			Some(reference) => format!(
				"contents/{CHANGELOG_FILE}?ref={}",
				urlencoding::encode(reference)
			),
			None => format!("contents/{CHANGELOG_FILE}")
		};
		match github
			.read_public::<Value>(&state.client, repo, &path)
			.await
		{
			Ok(content) =>
				if let Some(text) = decode(&content) {
					let at = reference.as_deref().unwrap_or("HEAD");
					return Ok(Changelog::Found {
						text,
						url: format!(
							"https://github.com/{repo}/blob/{}/{CHANGELOG_FILE}",
							urlencoding::encode(at)
						)
					});
				},
			Err(GitHubError::Status { status, .. }) if status == StatusCode::NOT_FOUND => {}
			Err(error) => return Err(error)
		}
	}
	Ok(Changelog::Missing)
}

fn repo_name(text: Option<&str>) -> Option<&str> {
	text.map(str::trim).filter(|repo| repo.contains('/'))
}

fn repo_of(project: &support_projects::Model) -> Option<&str> {
	repo_name(project.github_repo.as_deref()).or_else(|| {
		(project.release_source == SOURCE_GITHUB)
			.then(|| repo_name(project.release_ref.as_deref()))
			.flatten()
	})
}

pub(super) async fn collect(
	state: &ApiState,
	project: &support_projects::Model,
	releases: Vec<Release>
) {
	if let Err(error) = store(state, project, releases).await {
		tracing::warn!(project = %project.slug, error = %error, "couldn't store release notes");
	}
}

async fn store(
	state: &ApiState,
	project: &support_projects::Model,
	releases: Vec<Release>
) -> Result<(), DbErr> {
	let releases = newest(releases);
	if releases.is_empty() {
		return Ok(());
	}
	let known: HashSet<String> = SupportReleaseNotes::find()
		.select_only()
		.column(support_release_notes::Column::Version)
		.filter(support_release_notes::Column::ProjectId.eq(project.id))
		.filter(
			support_release_notes::Column::Version
				.is_in(releases.iter().map(|release| release.version.clone()))
		)
		.into_tuple::<String>()
		.all(&state.database)
		.await?
		.into_iter()
		.collect();
	let repo = repo_of(project);
	for release in releases {
		if known.contains(&release.version) {
			continue;
		}
		let (body, source_url) = match repo {
			Some(repo) => match changelog(state, repo, &release.version).await {
				Ok(Changelog::Found { text, url }) =>
					(section(&text, &release.version), Some(url)),
				Ok(Changelog::Missing) => (release.body, release.url),
				Err(error) => {
					tracing::warn!(
						project = %project.slug,
						version = %release.version,
						error = %error,
						"couldn't read a changelog"
					);
					continue;
				}
			},
			None => (release.body, release.url)
		};
		SupportReleaseNotes::insert(support_release_notes::ActiveModel {
			id: Set(Uuid::now_v7()),
			project_id: Set(project.id),
			version: Set(release.version),
			released_at: Set(release.released_at.map(|at| at.fixed_offset())),
			body: Set(body),
			source_url: Set(source_url),
			fetched_at: Set(Utc::now().fixed_offset())
		})
		.on_conflict(
			OnConflict::columns([
				support_release_notes::Column::ProjectId,
				support_release_notes::Column::Version
			])
			.do_nothing()
			.to_owned()
		)
		.exec_without_returning(&state.database)
		.await?;
	}
	Ok(())
}
