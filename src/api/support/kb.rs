use std::{
	cmp::Reverse,
	collections::{BTreeMap, HashMap, HashSet},
	sync::atomic::{AtomicBool, Ordering},
	time::Duration
};

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Query, State}
};
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use entities::{prelude::*, support_kb_articles, support_macros, support_messages};
use reqwest::{
	Client,
	Response,
	StatusCode,
	Url,
	header::{ACCEPT, USER_AGENT}
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	Set,
	prelude::DateTimeWithTimeZone,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::from_slice;
use tokio::time::sleep;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		copy,
		messages::player_visible,
		player::SupportPlayer,
		settings::SupportKbSettings
	}
};

const START_DELAY: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_NAME: &str = "plus-backend";
const MAX_ARTICLES: usize = 2000;
const INDEX_FILE: &str = "llms.txt";
const PRIVATE_SECTIONS: &[&str] = &["internal-policies", "internal_policies"];
const SITE_ACCEPT: &str = "text/markdown, text/plain;q=0.9";
const MAX_ARTICLE_BYTES: usize = 1024 * 1024;
const MAX_TREE_BYTES: usize = 16 * 1024 * 1024;
const MAX_KEYWORDS: usize = 40;
const MAX_QUERY_CHARS: usize = 500;
pub(in crate::api) const DEFLECTION_LIMIT: usize = 3;
const COMMON_LIMIT: usize = 5;

const STOPWORDS: &[&str] = &[
	"about", "after", "again", "all", "also", "and", "any", "are", "been", "before",
	"but", "can", "could", "does", "doesn", "for", "from", "get", "has", "have", "here",
	"how", "into", "its", "just", "may", "more", "not", "now", "one", "only", "our",
	"out", "over", "should", "some", "than", "that", "the", "them", "then", "there",
	"they", "this", "too", "under", "use", "using", "very", "was", "were", "what",
	"when", "which", "who", "why", "will", "with", "would", "you", "your"
];

pub(in crate::api) fn words(text: &str) -> Vec<String> {
	let mut out: Vec<String> = Vec::new();
	for word in text
		.split(|c: char| !c.is_alphanumeric())
		.map(str::to_lowercase)
	{
		if word.chars().count() >= 3
			&& !STOPWORDS.contains(&word.as_str())
			&& !out.contains(&word)
		{
			out.push(word);
		}
	}
	out
}

pub(in crate::api) fn is_article_path(path: &str) -> bool {
	let lower = path.to_ascii_lowercase();
	lower.ends_with(".md")
		&& lower != "summary.md"
		&& !lower
			.split('/')
			.next()
			.map(|section| section.strip_suffix(".md").unwrap_or(section))
			.is_some_and(|section| PRIVATE_SECTIONS.contains(&section))
		&& !path
			.split('/')
			.any(|segment| segment.starts_with('.') || segment.starts_with('~'))
}

fn split_front_matter(raw: &str) -> (Option<&str>, &str) {
	let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
	let Some(rest) = text
		.strip_prefix("---\n")
		.or_else(|| text.strip_prefix("---\r\n"))
	else {
		return (None, text);
	};
	let mut offset = 0;
	for line in rest.split_inclusive('\n') {
		if line.trim_end() == "---" {
			return (Some(&rest[..offset]), &rest[offset + line.len()..]);
		}
		offset += line.len();
	}
	(None, text)
}

fn front_matter_value<'a>(front: &'a str, key: &str) -> Option<&'a str> {
	front.lines().find_map(|line| {
		let value = line.strip_prefix(key)?.strip_prefix(':')?;
		let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
		(!value.is_empty()).then_some(value)
	})
}

fn stem(path: &str) -> &str {
	let name = path.rsplit('/').next().unwrap_or(path);
	name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

pub(in crate::api) fn article_key(path: &str) -> String {
	let without = path.rsplit_once('.').map_or(path, |(rest, extension)| {
		if extension.eq_ignore_ascii_case("md") {
			rest
		} else {
			path
		}
	});
	match without.rsplit_once('/') {
		Some((parent, name)) if name.eq_ignore_ascii_case("readme") => parent.to_owned(),
		None if without.eq_ignore_ascii_case("readme") => String::new(),
		_ => without.to_owned()
	}
}

pub(in crate::api) fn category_label(category: &str) -> String {
	match copy::category_label(category) {
		label if label == category => humanize(category),
		label => label.to_owned()
	}
}

fn humanize(name: &str) -> String {
	let spaced = name.replace(['_', '-'], " ");
	let mut chars = spaced.trim().chars();
	match chars.next() {
		Some(first) => first.to_uppercase().chain(chars).collect(),
		None => String::new()
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api) struct Parsed {
	pub(in crate::api) title: String,
	pub(in crate::api) category: Option<String>,
	pub(in crate::api) keywords: Vec<String>,
	pub(in crate::api) body: String
}

pub(in crate::api) fn parse_article(path: &str, raw: &str) -> Parsed {
	let (front, body) = split_front_matter(raw);
	let body = body.trim().to_owned();
	let heading = body.lines().find_map(|line| {
		let title = line.strip_prefix("# ")?.trim().trim_end_matches('#').trim();
		(!title.is_empty()).then(|| title.to_owned())
	});
	let title = heading.unwrap_or_else(|| {
		let key = article_key(path);
		let name = key.rsplit('/').next().filter(|name| !name.is_empty());
		humanize(name.unwrap_or_else(|| stem(path)))
	});
	let category = path
		.split_once('/')
		.map(|(first, _)| first.to_owned())
		.filter(|first| !first.is_empty());
	let mut sources = vec![title.clone(), article_key(path)];
	if let Some(description) =
		front.and_then(|front| front_matter_value(front, "description"))
	{
		sources.push(description.to_owned());
	}
	sources.extend(body.lines().filter_map(|line| {
		let heading = line.trim_start_matches('#');
		(line.starts_with("##") && heading.starts_with(' ')).then(|| heading.to_owned())
	}));
	let mut keywords: Vec<String> = Vec::new();
	for word in sources.iter().flat_map(|source| words(source)) {
		if keywords.len() >= MAX_KEYWORDS {
			break;
		}
		if !keywords.contains(&word) {
			keywords.push(word);
		}
	}
	Parsed {
		title,
		category,
		keywords,
		body
	}
}

pub(in crate::api) fn cutoff(fresh_since: Option<NaiveDate>) -> Option<DateTime<Utc>> {
	fresh_since
		.and_then(|date| date.and_hms_opt(0, 0, 0))
		.map(|start| start.and_utc())
}

pub(in crate::api) fn is_fresh(
	article: &support_kb_articles::Model,
	cutoff: Option<DateTime<Utc>>
) -> bool {
	let Some(cutoff) = cutoff else {
		return true;
	};
	[article.last_commit_at, article.confirmed_at]
		.iter()
		.flatten()
		.any(|at| at.with_timezone(&Utc) >= cutoff)
}

pub(in crate::api) fn articles_base<'a>(
	help_url: &'a str,
	kb: &'a SupportKbSettings
) -> &'a str {
	match help_url.trim() {
		"" => &kb.site_url,
		url => url
	}
}

pub(in crate::api) fn sections(
	categories: &BTreeMap<String, Vec<String>>,
	category: Option<&str>
) -> Vec<String> {
	let Some(category) = category
		.map(str::trim)
		.filter(|category| !category.is_empty())
	else {
		return Vec::new();
	};
	match categories.get(category) {
		Some(mapped) => mapped
			.iter()
			.map(|section| section.trim().to_ascii_lowercase())
			.collect(),
		None => vec![category.to_ascii_lowercase()]
	}
}

fn in_sections(article: &support_kb_articles::Model, sections: &[String]) -> bool {
	article.category.as_deref().is_some_and(|own| {
		let own = own.to_ascii_lowercase();
		sections.iter().any(|section| own.contains(section.as_str()))
	})
}

pub(in crate::api) fn article_url(help_url: &str, path: &str) -> Option<String> {
	let base = help_url.trim().trim_end_matches('/');
	if base.is_empty() {
		return None;
	}
	let key = article_key(path);
	Some(
		if key.is_empty() {
			base.to_owned()
		} else {
			format!("{base}/{key}")
		}
	)
}

fn score_in(
	article: &support_kb_articles::Model,
	query: &[String],
	sections: &[String]
) -> u32 {
	let title = words(&article.title);
	let mut score = 0;
	for word in query {
		if title.contains(word) {
			score += 3;
		} else if article.keywords.contains(word) {
			score += 1;
		}
	}
	if score > 0 && in_sections(article, sections) {
		score += 1;
	}
	score
}

fn word_root(word: &str) -> String {
	for suffix in ["ing", "ed"] {
		if let Some(base) = word.strip_suffix(suffix)
			&& base.chars().count() >= 3
		{
			return base.to_owned();
		}
	}
	if let Some(base) = word.strip_suffix("es")
		&& base.chars().count() >= 3
		&& ["s", "x", "z", "ch", "sh"].iter().any(|end| base.ends_with(end))
	{
		return base.to_owned();
	}
	if let Some(base) = word.strip_suffix('s')
		&& base.chars().count() >= 3
		&& !base.ends_with('s')
	{
		return base.to_owned();
	}
	word.to_owned()
}

fn stems(text: &str) -> HashSet<String> {
	text.split(|c: char| !c.is_alphanumeric())
		.filter(|word| word.chars().count() >= 3)
		.map(|word| word_root(&word.to_lowercase()))
		.collect()
}

pub(in crate::api) fn agent_score(
	article: &support_kb_articles::Model,
	query: &[String],
	category: Option<&str>
) -> u32 {
	let title = stems(&article.title);
	let keywords: HashSet<String> =
		article.keywords.iter().map(|word| word_root(word)).collect();
	let body = stems(&article.body);
	let mut score = 0;
	for word in query.iter().map(|word| word_root(word)) {
		if title.contains(&word) {
			score += 3;
		} else if keywords.contains(&word) {
			score += 2;
		} else if body.contains(&word) {
			score += 1;
		}
	}
	let sections: Vec<String> =
		category.map(str::to_ascii_lowercase).into_iter().collect();
	if score > 0 && in_sections(article, &sections) {
		score += 1;
	}
	score
}

pub(in crate::api) fn deflect<'a>(
	articles: &'a [support_kb_articles::Model],
	sections: &[String],
	text: &str,
	cutoff: Option<DateTime<Utc>>,
	limit: usize
) -> Vec<&'a support_kb_articles::Model> {
	let query = words(text);
	if query.is_empty() {
		return Vec::new();
	}
	let mut scored: Vec<(u32, &support_kb_articles::Model)> = articles
		.iter()
		.filter(|article| is_fresh(article, cutoff))
		.map(|article| (score_in(article, &query, sections), article))
		.filter(|(score, _)| *score > 0)
		.collect();
	scored.sort_by(|a, b| {
		Reverse(a.0)
			.cmp(&Reverse(b.0))
			.then_with(|| a.1.title.cmp(&b.1.title))
	});
	scored
		.into_iter()
		.take(limit)
		.map(|(_, article)| article)
		.collect()
}

fn common<'a>(
	articles: &'a [support_kb_articles::Model],
	sent: &HashMap<Uuid, i64>,
	sections: &[String],
	cutoff: Option<DateTime<Utc>>,
	limit: usize
) -> Vec<&'a support_kb_articles::Model> {
	let mut picked: Vec<&support_kb_articles::Model> = articles
		.iter()
		.filter(|article| is_fresh(article, cutoff))
		.filter(|article| sections.is_empty() || in_sections(article, sections))
		.collect();
	picked.sort_by(|a, b| {
		let count = |article: &support_kb_articles::Model| {
			sent.get(&article.id).copied().unwrap_or(0)
		};
		let touched = |article: &support_kb_articles::Model| {
			article.last_commit_at.max(article.confirmed_at)
		};
		Reverse(count(a))
			.cmp(&Reverse(count(b)))
			.then_with(|| Reverse(touched(a)).cmp(&Reverse(touched(b))))
			.then_with(|| a.title.cmp(&b.title))
	});
	picked.truncate(limit);
	picked
}

async fn sent_counts(db: &impl ConnectionTrait) -> Result<HashMap<Uuid, i64>, DbErr> {
	let rows: Vec<(Uuid, i64)> = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::ArticleId)
		.column_as(Expr::col(support_messages::Column::Id).count(), "sent")
		.filter(support_messages::Column::ArticleId.is_not_null())
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(player_visible())
		.group_by(support_messages::Column::ArticleId)
		.into_tuple()
		.all(db)
		.await?;
	Ok(rows.into_iter().collect())
}

pub(in crate::api) fn article_for_link<'a>(
	articles: &'a [support_kb_articles::Model],
	link: &str
) -> Option<&'a support_kb_articles::Model> {
	let url = Url::parse(link).ok()?;
	let path = url.path().trim_matches('/');
	articles.iter().find(|article| {
		let key = article_key(&article.path);
		!key.is_empty() && (path == key || path.ends_with(&format!("/{key}")))
	})
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct Topic {
	macro_id: Uuid,
	name: String,
	kb_url: Option<String>,
	article_id: Option<Uuid>,
	article_title: Option<String>,
	fresh: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct CategoryCoverage {
	category: String,
	covered: usize,
	total: usize,
	topics: Vec<Topic>
}

pub(in crate::api) fn coverage(
	categories: &[String],
	macros: &[support_macros::Model],
	articles: &[support_kb_articles::Model],
	cutoff: Option<DateTime<Utc>>
) -> Vec<CategoryCoverage> {
	categories
		.iter()
		.map(|category| {
			let topics: Vec<Topic> = macros
				.iter()
				.filter(|found| found.category.as_deref() == Some(category.as_str()))
				.map(|found| {
					let article = found
						.kb_url
						.as_deref()
						.and_then(|link| article_for_link(articles, link));
					Topic {
						macro_id: found.id,
						name: found.name.clone(),
						kb_url: found.kb_url.clone(),
						article_id: article.map(|article| article.id),
						article_title: article.map(|article| article.title.clone()),
						fresh: article.is_some_and(|article| is_fresh(article, cutoff))
					}
				})
				.collect();
			CategoryCoverage {
				category: category.clone(),
				covered: topics.iter().filter(|topic| topic.fresh).count(),
				total: topics.len(),
				topics
			}
		})
		.collect()
}

#[derive(Deserialize)]
struct Tree {
	tree: Vec<TreeEntry>,
	#[serde(default)]
	truncated: bool
}

#[derive(Deserialize)]
struct TreeEntry {
	path: String,
	#[serde(rename = "type")]
	kind: String
}

#[derive(Deserialize)]
struct CommitEntry {
	commit: CommitInfo
}

#[derive(Deserialize)]
struct CommitInfo {
	committer: Option<Signature>,
	author: Option<Signature>
}

#[derive(Deserialize)]
struct Signature {
	date: Option<DateTime<FixedOffset>>
}

enum Commit {
	At(Option<DateTime<FixedOffset>>),
	Unknown,
	Limited
}

#[derive(Debug, Default)]
struct SyncReport {
	added: usize,
	updated: usize,
	unchanged: usize,
	skipped: usize,
	removed: u64,
	limited: bool
}

fn repo_url(repo: &str, tail: &[&str]) -> SupportResult<Url> {
	let mut url = Url::parse("https://api.github.com/repos")
		.map_err(|error| SupportError::internal(error.to_string()))?;
	url.path_segments_mut()
		.map_err(|()| SupportError::internal("the GitHub API URL can't take a path"))?
		.extend(repo.split('/'))
		.extend(tail);
	Ok(url)
}

fn raw_url(kb: &SupportKbSettings, path: &str) -> SupportResult<Url> {
	let mut url = Url::parse("https://raw.githubusercontent.com")
		.map_err(|error| SupportError::internal(error.to_string()))?;
	url.path_segments_mut()
		.map_err(|()| SupportError::internal("the raw GitHub URL can't take a path"))?
		.extend(kb.repo.split('/'))
		.push(&kb.branch)
		.extend(path.split('/'));
	Ok(url)
}

async fn fetch(client: &Client, url: Url) -> SupportResult<Response> {
	Ok(client
		.get(url)
		.header(USER_AGENT, CLIENT_NAME)
		.header(ACCEPT, "application/vnd.github+json")
		.timeout(REQUEST_TIMEOUT)
		.send()
		.await?)
}

async fn last_commit(client: &Client, kb: &SupportKbSettings, path: &str) -> Commit {
	let Ok(mut url) = repo_url(&kb.repo, &["commits"]) else {
		return Commit::Unknown;
	};
	url.query_pairs_mut()
		.append_pair("sha", &kb.branch)
		.append_pair("path", path)
		.append_pair("per_page", "1");
	let response = match fetch(client, url).await {
		Ok(response) => response,
		Err(error) => {
			tracing::debug!(error = %error, "couldn't read a Knowledgebase commit date");
			return Commit::Unknown;
		}
	};
	match response.status() {
		StatusCode::OK => match response.json::<Vec<CommitEntry>>().await {
			Ok(entries) => Commit::At(entries.into_iter().next().and_then(|entry| {
				entry
					.commit
					.committer
					.and_then(|person| person.date)
					.or_else(|| entry.commit.author.and_then(|person| person.date))
			})),
			Err(_) => Commit::Unknown
		},
		StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => Commit::Limited,
		_ => Commit::Unknown
	}
}

async fn capped_body(
	mut response: Response,
	cap: usize
) -> SupportResult<Option<Vec<u8>>> {
	if response
		.content_length()
		.is_some_and(|length| length > cap as u64)
	{
		return Ok(None);
	}
	let mut bytes = Vec::new();
	while let Some(chunk) = response.chunk().await? {
		if bytes.len() + chunk.len() > cap {
			return Ok(None);
		}
		bytes.extend_from_slice(&chunk);
	}
	Ok(Some(bytes))
}

async fn article_text(
	client: &Client,
	kb: &SupportKbSettings,
	path: &str
) -> SupportResult<Option<String>> {
	let response = fetch(client, raw_url(kb, path)?).await?;
	if response.status() != StatusCode::OK {
		return Ok(None);
	}
	Ok(capped_body(response, MAX_ARTICLE_BYTES)
		.await?
		.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

fn site_base(site_url: &str) -> SupportResult<Url> {
	let trimmed = site_url.trim().trim_end_matches('/');
	Url::parse(&format!("{trimmed}/")).map_err(|error| {
		SupportError::internal(format!("support_kb.site_url isn't a link: {error}"))
	})
}

pub(in crate::api) fn index_paths(base: &Url, index: &str) -> Vec<String> {
	let mut paths: Vec<String> = Vec::new();
	for (start, _) in index.match_indices("](") {
		let rest = &index[start + 2..];
		let Some(end) = rest.find(')') else {
			continue;
		};
		let Some(target) = rest[..end].split_whitespace().next() else {
			continue;
		};
		let Ok(url) = base.join(target) else {
			continue;
		};
		if url.scheme() != base.scheme() || url.host_str() != base.host_str() {
			continue;
		}
		let Some(path) = url.path().strip_prefix(base.path()) else {
			continue;
		};
		let path = path.trim_matches('/');
		if path.is_empty()
			|| path
				.rsplit('/')
				.next()
				.is_some_and(|name| name.eq_ignore_ascii_case(INDEX_FILE))
		{
			continue;
		}
		let path = if path.to_ascii_lowercase().ends_with(".md") {
			path.to_owned()
		} else {
			format!("{path}.md")
		};
		if is_article_path(&path) && !paths.contains(&path) {
			paths.push(path);
		}
	}
	paths
}

async fn fetch_site(client: &Client, url: Url) -> SupportResult<Response> {
	Ok(client
		.get(url)
		.header(USER_AGENT, CLIENT_NAME)
		.header(ACCEPT, SITE_ACCEPT)
		.timeout(REQUEST_TIMEOUT)
		.send()
		.await?)
}

async fn site_text(
	client: &Client,
	base: &Url,
	path: &str
) -> SupportResult<Option<String>> {
	let Ok(url) = base.join(path) else {
		return Ok(None);
	};
	let response = fetch_site(client, url).await?;
	if response.status() != StatusCode::OK {
		return Ok(None);
	}
	Ok(capped_body(response, MAX_ARTICLE_BYTES)
		.await?
		.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

async fn save(
	db: &impl ConnectionTrait,
	existing: Option<support_kb_articles::Model>,
	path: &str,
	parsed: Parsed,
	last_commit_at: Option<DateTimeWithTimeZone>,
	report: &mut SyncReport
) -> Result<(), DbErr> {
	match existing {
		Some(row) => {
			let mut active: support_kb_articles::ActiveModel = row.into();
			active.title = Set(parsed.title);
			active.category = Set(parsed.category);
			active.keywords = Set(parsed.keywords);
			active.body = Set(parsed.body);
			active.last_commit_at = Set(last_commit_at);
			active.update(db).await?;
			report.updated += 1;
		}
		None => {
			SupportKbArticles::insert(support_kb_articles::ActiveModel {
				id: Set(Uuid::now_v7()),
				path: Set(path.to_owned()),
				title: Set(parsed.title),
				category: Set(parsed.category),
				keywords: Set(parsed.keywords),
				body: Set(parsed.body),
				last_commit_at: Set(last_commit_at),
				confirmed_by: Set(None),
				confirmed_at: Set(None)
			})
			.exec(db)
			.await?;
			report.added += 1;
		}
	}
	Ok(())
}

async fn sync_site(
	state: &ApiState,
	kb: &SupportKbSettings
) -> SupportResult<SyncReport> {
	let client = &state.client;
	let db = &state.database;
	let base = site_base(&kb.site_url)?;
	let index_url = base
		.join(INDEX_FILE)
		.map_err(|error| SupportError::internal(error.to_string()))?;
	let response = fetch_site(client, index_url).await?;
	if response.status() != StatusCode::OK {
		return Err(SupportError::BadGateway(format!(
			"{base} answered {} for {INDEX_FILE}",
			response.status()
		)));
	}
	let Some(body) = capped_body(response, MAX_TREE_BYTES).await? else {
		return Err(SupportError::BadGateway(
			"The Knowledgebase index is too big to read".to_owned()
		));
	};
	let mut paths = index_paths(&base, &String::from_utf8_lossy(&body));
	if paths.is_empty() {
		return Err(SupportError::BadGateway(
			"The Knowledgebase index lists no pages".to_owned()
		));
	}
	let complete = paths.len() <= MAX_ARTICLES;
	paths.truncate(MAX_ARTICLES);
	let mut known: HashMap<String, support_kb_articles::Model> =
		SupportKbArticles::find()
			.all(db)
			.await?
			.into_iter()
			.map(|article| (article.path.clone(), article))
			.collect();
	let mut report = SyncReport::default();
	for path in &paths {
		let existing = known.remove(path);
		let Some(raw) = site_text(client, &base, path).await? else {
			report.skipped += 1;
			continue;
		};
		let parsed = parse_article(path, &raw);
		if let Some(row) = &existing
			&& row.body == parsed.body
			&& row.title == parsed.title
			&& row.category == parsed.category
			&& row.keywords == parsed.keywords
			&& row.last_commit_at.is_some()
		{
			report.unchanged += 1;
			continue;
		}
		let committed = if kb.repo.is_empty() {
			Commit::Unknown
		} else if report.limited {
			Commit::Limited
		} else {
			last_commit(client, kb, path).await
		};
		let last_commit_at = match committed {
			Commit::At(Some(at)) => Some(at),
			Commit::Limited => {
				report.limited = true;
				if existing.is_some() {
					report.skipped += 1;
					continue;
				}
				None
			}
			Commit::At(None) | Commit::Unknown =>
				existing.as_ref().and_then(|row| row.last_commit_at)
		};
		save(db, existing, path, parsed, last_commit_at, &mut report).await?;
	}
	if complete && !known.is_empty() {
		let gone: Vec<Uuid> = known.values().map(|article| article.id).collect();
		report.removed = SupportKbArticles::delete_many()
			.filter(support_kb_articles::Column::Id.is_in(gone))
			.exec(db)
			.await?
			.rows_affected;
	}
	Ok(report)
}

fn sync_off(kb: &SupportKbSettings) -> bool {
	kb.site_url.is_empty() && kb.repo.is_empty()
}

async fn sync(state: &ApiState, kb: &SupportKbSettings) -> SupportResult<SyncReport> {
	if kb.site_url.is_empty() {
		sync_repo(state, kb).await
	} else {
		sync_site(state, kb).await
	}
}

async fn sync_repo(
	state: &ApiState,
	kb: &SupportKbSettings
) -> SupportResult<SyncReport> {
	let client = &state.client;
	let db = &state.database;
	let mut url = repo_url(&kb.repo, &["git", "trees", &kb.branch])?;
	url.query_pairs_mut().append_pair("recursive", "1");
	let response = fetch(client, url).await?;
	if response.status() != StatusCode::OK {
		return Err(SupportError::BadGateway(format!(
			"GitHub answered {} for the Knowledgebase tree",
			response.status()
		)));
	}
	let Some(body) = capped_body(response, MAX_TREE_BYTES).await? else {
		return Err(SupportError::BadGateway(
			"The Knowledgebase tree is too big to read".to_owned()
		));
	};
	let tree: Tree = from_slice(&body).map_err(|error| {
		SupportError::BadGateway(format!(
			"The Knowledgebase tree isn't readable: {error}"
		))
	})?;
	let mut paths: Vec<String> = tree
		.tree
		.into_iter()
		.filter(|entry| entry.kind == "blob" && is_article_path(&entry.path))
		.map(|entry| entry.path)
		.collect();
	let mut known: HashMap<String, support_kb_articles::Model> =
		SupportKbArticles::find()
			.all(db)
			.await?
			.into_iter()
			.map(|article| (article.path.clone(), article))
			.collect();
	let mut existing_rows: HashMap<String, support_kb_articles::Model> = HashMap::new();
	for path in &paths {
		if let Some(row) = known.remove(path) {
			existing_rows.insert(path.clone(), row);
		}
	}
	paths.truncate(MAX_ARTICLES);
	let mut report = SyncReport::default();
	for path in &paths {
		let existing = existing_rows.remove(path);
		let Some(raw) = article_text(client, kb, path).await? else {
			report.skipped += 1;
			continue;
		};
		let parsed = parse_article(path, &raw);
		if let Some(row) = &existing
			&& row.body == parsed.body
			&& row.title == parsed.title
			&& row.category == parsed.category
			&& row.keywords == parsed.keywords
			&& row.last_commit_at.is_some()
		{
			report.unchanged += 1;
			continue;
		}
		let committed = if report.limited {
			Commit::Limited
		} else {
			last_commit(client, kb, path).await
		};
		let last_commit_at = match committed {
			Commit::At(at) => at,
			Commit::Limited => {
				report.limited = true;
				if existing.is_some() {
					report.skipped += 1;
					continue;
				}
				None
			}
			Commit::Unknown => {
				if existing.is_some() {
					report.skipped += 1;
					continue;
				}
				None
			}
		};
		match existing {
			Some(row) => {
				let mut active: support_kb_articles::ActiveModel = row.into();
				active.title = Set(parsed.title);
				active.category = Set(parsed.category);
				active.keywords = Set(parsed.keywords);
				active.body = Set(parsed.body);
				active.last_commit_at = Set(last_commit_at);
				active.update(db).await?;
				report.updated += 1;
			}
			None => {
				SupportKbArticles::insert(support_kb_articles::ActiveModel {
					id: Set(Uuid::now_v7()),
					path: Set(path.clone()),
					title: Set(parsed.title),
					category: Set(parsed.category),
					keywords: Set(parsed.keywords),
					body: Set(parsed.body),
					last_commit_at: Set(last_commit_at),
					confirmed_by: Set(None),
					confirmed_at: Set(None)
				})
				.exec(db)
				.await?;
				report.added += 1;
			}
		}
	}
	if !tree.truncated && !known.is_empty() {
		let gone: Vec<Uuid> = known.values().map(|article| article.id).collect();
		report.removed = SupportKbArticles::delete_many()
			.filter(support_kb_articles::Column::Id.is_in(gone))
			.exec(db)
			.await?
			.rows_affected;
	}
	Ok(report)
}

static SYNCING: AtomicBool = AtomicBool::new(false);

struct Running;

impl Running {
	fn start() -> Option<Self> {
		SYNCING
			.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
			.ok()
			.map(|_| Self)
	}
}

impl Drop for Running {
	fn drop(&mut self) { SYNCING.store(false, Ordering::Release); }
}

async fn sync_logged(state: &ApiState, kb: &SupportKbSettings) {
	match sync(state, kb).await {
		Ok(report) => tracing::info!(
			added = report.added,
			updated = report.updated,
			unchanged = report.unchanged,
			skipped = report.skipped,
			removed = report.removed,
			rate_limited = report.limited,
			"synced the Knowledgebase"
		),
		Err(error) => {
			tracing::warn!(error = %error, "couldn't sync the Knowledgebase");
		}
	}
}

pub(in crate::api) fn sync_now(state: &ApiState) -> SupportResult<()> {
	let kb = state.settings.get().support_kb.clone();
	if sync_off(&kb) {
		return Err(SupportError::conflict(
			"kb_off",
			"support_kb.site_url and support_kb.repo are both empty, so there's nothing \
			 to sync"
		));
	}
	let Some(running) = Running::start() else {
		return Err(SupportError::conflict(
			"syncing",
			"A Knowledgebase sync is already running"
		));
	};
	let state = state.clone();
	tokio::spawn(async move {
		let _running = running;
		sync_logged(&state, &kb).await;
	});
	Ok(())
}

pub(in crate::api) fn spawn_kb_sync(state: ApiState) {
	tokio::spawn(async move {
		sleep(START_DELAY).await;
		let mut said_off = false;
		loop {
			let kb = state.settings.get().support_kb.clone();
			if sync_off(&kb) {
				if !said_off {
					tracing::info!(
						"support_kb.site_url and support_kb.repo are empty, so the \
						 Knowledgebase sync is off"
					);
					said_off = true;
				}
			} else {
				said_off = false;
				if let Some(_running) = Running::start() {
					sync_logged(&state, &kb).await;
				}
			}
			sleep(Duration::from_secs(kb.sync_interval_secs.max(60))).await;
		}
	});
}

type IndexRow = (
	Uuid,
	String,
	String,
	Option<String>,
	Vec<String>,
	Option<DateTimeWithTimeZone>,
	Option<i32>,
	Option<DateTimeWithTimeZone>
);

pub(in crate::api) async fn index(
	db: &impl ConnectionTrait
) -> Result<Vec<support_kb_articles::Model>, DbErr> {
	let rows: Vec<IndexRow> = SupportKbArticles::find()
		.select_only()
		.columns([
			support_kb_articles::Column::Id,
			support_kb_articles::Column::Path,
			support_kb_articles::Column::Title,
			support_kb_articles::Column::Category,
			support_kb_articles::Column::Keywords,
			support_kb_articles::Column::LastCommitAt,
			support_kb_articles::Column::ConfirmedBy,
			support_kb_articles::Column::ConfirmedAt
		])
		.into_tuple()
		.all(db)
		.await?;
	Ok(rows
		.into_iter()
		.map(
			|(
				id,
				path,
				title,
				category,
				keywords,
				last_commit_at,
				confirmed_by,
				confirmed_at
			)| {
				support_kb_articles::Model {
					id,
					path,
					title,
					category,
					keywords,
					body: String::new(),
					last_commit_at,
					confirmed_by,
					confirmed_at
				}
			}
		)
		.collect())
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ArticlesQuery {
	category: Option<String>,
	q: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
struct DeflectionArticle {
	id: Uuid,
	title: String,
	path: String,
	category: Option<String>,
	url: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
struct DeflectionArticles {
	articles: Vec<DeflectionArticle>
}

fn articles_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportArticles")
		.summary("Help articles that match a new ticket")
		.description(
			"Up to 3 fresh Knowledgebase articles that match the typed text, with the \
			 category as a tie-breaker. When `q` is missing or has no usable words, it \
			 lists up to 5 common fresh articles instead: the ones sent to players most \
			 often, then the most recently edited or confirmed. `category` then keeps \
			 only articles in the Knowledgebase sections `support_kb.categories` maps \
			 it to, or in a section named like it when it has no mapping. Article \
			 links use `support.help_url`, or `support_kb.site_url` when that's empty."
		)
		.tag("support")
}

async fn articles(
	State(state): State<ApiState>,
	_player: SupportPlayer,
	Query(query): Query<ArticlesQuery>
) -> SupportResult<Json<DeflectionArticles>> {
	let text: String = query
		.q
		.unwrap_or_default()
		.chars()
		.take(MAX_QUERY_CHARS)
		.collect();
	let settings = state.settings.get();
	let all = index(&state.database).await?;
	let fresh_since = cutoff(settings.support_kb.fresh_since);
	let sections = sections(&settings.support_kb.categories, query.category.as_deref());
	let picked = if words(&text).is_empty() {
		let sent = sent_counts(&state.database).await?;
		common(&all, &sent, &sections, fresh_since, COMMON_LIMIT)
	} else {
		deflect(&all, &sections, &text, fresh_since, DEFLECTION_LIMIT)
	};
	let base = articles_base(&settings.support.help_url, &settings.support_kb);
	Ok(Json(DeflectionArticles {
		articles: picked
			.into_iter()
			.map(|article| DeflectionArticle {
				id: article.id,
				title: article.title.clone(),
				path: article.path.clone(),
				category: article.category.clone(),
				url: article_url(base, &article.path)
			})
			.collect()
	}))
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/support/articles", get_with(articles, articles_doc))
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
	use entities::{support_kb_articles, support_macros};
	use reqwest::Url;
	use serde_json::json;
	use uuid::Uuid;

	use super::{
		article_for_link,
		article_key,
		article_url,
		coverage,
		cutoff,
		deflect,
		index_paths,
		is_article_path,
		is_fresh,
		parse_article,
		words
	};

	fn day(year: i32, month: u32, date: u32) -> Option<DateTime<FixedOffset>> {
		NaiveDate::from_ymd_opt(year, month, date)
			.and_then(|day| day.and_hms_opt(0, 0, 0))
			.map(|start| start.and_utc().fixed_offset())
	}

	fn article(path: &str, title: &str, keywords: &[&str]) -> support_kb_articles::Model {
		support_kb_articles::Model {
			id: Uuid::now_v7(),
			path: path.to_owned(),
			title: title.to_owned(),
			category: path.split_once('/').map(|(first, _)| first.to_owned()),
			keywords: keywords.iter().map(|word| (*word).to_owned()).collect(),
			body: String::new(),
			last_commit_at: day(2026, 12, 5),
			confirmed_by: None,
			confirmed_at: None
		}
	}

	#[test]
	fn articles_parse_title_category_and_keywords() {
		let raw = "---\ndescription: Fix crashes when Sodium is too old\n---\n\n# \
		           Sodium version mismatch\n\nText.\n\n## Updating Iris\nMore.";
		let parsed = parse_article("general_issues/sodium_mismatch.md", raw);
		assert_eq!(parsed.title, "Sodium version mismatch");
		assert_eq!(parsed.category.as_deref(), Some("general_issues"));
		assert!(parsed.body.starts_with("# Sodium version mismatch"));
		for word in ["sodium", "mismatch", "crashes", "iris", "general", "issues"] {
			assert!(parsed.keywords.contains(&word.to_owned()), "{word}");
		}
		let untitled = parse_article("launchers/README.md", "No heading here.");
		assert_eq!(untitled.title, "Launchers");
		assert_eq!(parse_article("SUMMARY.md", "").category, None);
	}

	#[test]
	fn the_site_index_lists_markdown_pages() {
		let index = "# Polyfrost Knowledgebase\n\n## OneConfig\n\n- [Failed to download](https://kb.polyfrost.org/oneconfig/failed-to-download.md): when the \
		             download fails\n- [HUD](/oneconfig/hud)\n- [Again](https://kb.polyfrost.org/oneconfig/hud.md)\n- [Elsewhere](https://modrinth.com/mod/polyplus.md)\n- [Home](https://kb.polyfrost.org/)\n- [Index](https://kb.polyfrost.org/llms.txt)\n- [Section](https://kb.polyfrost.org/oneconfig/llms.txt)\n- [MCP](https://kb.polyfrost.org/~gitbook/mcp)";
		let base = Url::parse("https://kb.polyfrost.org/").ok();
		let paths = base
			.map(|base| index_paths(&base, index))
			.unwrap_or_default();
		assert_eq!(paths, vec![
			"oneconfig/failed-to-download.md".to_owned(),
			"oneconfig/hud.md".to_owned()
		]);
		let page =
			"# Failed to download\n\nOneConfig couldn't download.\n\n## Fix it\nRetry.";
		let parsed = parse_article(&paths[0], page);
		assert_eq!(parsed.title, "Failed to download");
		assert_eq!(parsed.category.as_deref(), Some("oneconfig"));
		assert_eq!(
			article_url("https://kb.polyfrost.org", &paths[0]).as_deref(),
			Some("https://kb.polyfrost.org/oneconfig/failed-to-download")
		);
	}

	#[test]
	fn only_markdown_pages_sync() {
		assert!(is_article_path("oneconfig/hud.md"));
		assert!(is_article_path("README.md"));
		assert!(!is_article_path("SUMMARY.md"));
		assert!(!is_article_path(".gitbook/assets/note.md"));
		assert!(!is_article_path("~gitbook/mcp.md"));
		assert!(!is_article_path("images/logo.png"));
	}

	#[test]
	fn freshness_counts_edits_and_confirmations() {
		let since = cutoff(NaiveDate::from_ymd_opt(2026, 12, 1));
		let mut stale = article("a.md", "A", &[]);
		stale.last_commit_at = day(2026, 6, 1);
		assert!(!is_fresh(&stale, since));
		assert!(is_fresh(&stale, None));
		stale.confirmed_at = day(2026, 12, 2);
		assert!(is_fresh(&stale, since));
		assert!(is_fresh(&article("b.md", "B", &[]), since));
	}

	#[test]
	fn deflection_ranks_title_words_and_skips_stale_articles() {
		let since = cutoff(NaiveDate::from_ymd_opt(2026, 12, 1));
		let mut stale = article("general_issues/java.md", "Outdated Java", &["java"]);
		stale.last_commit_at = None;
		let articles = vec![
			article("general_issues/sodium.md", "Sodium version mismatch", &[
				"iris"
			]),
			article("oneconfig/hud.md", "Moving HUDs", &["sodium"]),
			stale,
		];
		let picked = deflect(
			&articles,
			&["crash".to_owned()],
			"My game crashes, sodium and java",
			since,
			3
		);
		let titles: Vec<&str> = picked
			.iter()
			.map(|article| article.title.as_str())
			.collect();
		assert_eq!(titles, vec!["Sodium version mismatch", "Moving HUDs"]);
		assert!(deflect(&articles, &[], "it is", since, 3).is_empty());
		assert_eq!(words("The HUD, the hud!"), vec!["hud".to_owned()]);
	}

	#[test]
	fn links_map_to_articles() {
		assert_eq!(article_key("launchers/README.md"), "launchers");
		assert_eq!(article_key("README.md"), "");
		assert_eq!(article_key("oneconfig/hud.md"), "oneconfig/hud");
		assert_eq!(
			article_url("https://docs.example.org/", "oneconfig/hud.md").as_deref(),
			Some("https://docs.example.org/oneconfig/hud")
		);
		assert_eq!(article_url("", "oneconfig/hud.md"), None);
		let articles = vec![article("oneconfig/hud.md", "Moving HUDs", &[])];
		assert!(
			article_for_link(&articles, "https://docs.example.org/kb/oneconfig/hud")
				.is_some()
		);
		assert!(
			article_for_link(&articles, "https://docs.example.org/oneconfig/hud-old")
				.is_none()
		);
	}

	#[test]
	fn coverage_counts_macros_with_fresh_articles() {
		let since = cutoff(NaiveDate::from_ymd_opt(2026, 12, 1));
		let articles = vec![article("oneconfig/hud.md", "Moving HUDs", &[])];
		let make = |name: &str, link: Option<&str>| support_macros::Model {
			id: Uuid::now_v7(),
			name: name.to_owned(),
			body: String::new(),
			category: Some("how_to".to_owned()),
			actions: json!({}),
			triage: false,
			kb_url: link.map(str::to_owned),
			owner_id: None,
			reviewed_at: None,
			reviewed_by: None,
			created_by: None,
			updated_at: Utc::now().fixed_offset(),
			uses: 0
		};
		let macros = vec![
			make("Move a HUD", Some("https://docs.example.org/oneconfig/hud")),
			make("Partnership", None),
		];
		let report = coverage(
			&["how_to".to_owned(), "crash".to_owned()],
			&macros,
			&articles,
			since
		);
		assert_eq!(report[0].covered, 1);
		assert_eq!(report[0].total, 2);
		assert_eq!(report[1].total, 0);
	}
}
