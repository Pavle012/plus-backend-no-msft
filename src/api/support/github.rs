use std::{
	fmt,
	sync::{
		Mutex,
		MutexGuard,
		PoisonError,
		atomic::{AtomicU32, Ordering}
	},
	time::Duration
};

use chrono::{DateTime, TimeDelta, Utc};
use hmac::{Hmac, Mac};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use moka::future::Cache;
use reqwest::{Client, RequestBuilder, Response, StatusCode, header, redirect::Policy};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::commands::ServeArgs;

const API: &str = "https://api.github.com";
const GRAPHQL: &str = "https://api.github.com/graphql";
const SIGNATURE_PREFIX: &str = "sha256=";
const API_VERSION: &str = "2022-11-28";
const ACCEPT: &str = "application/vnd.github+json";
const TOKEN_TTL: Duration = Duration::from_secs(50 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_ERROR_CHARS: usize = 300;
const FAILING_GRACE: TimeDelta = TimeDelta::minutes(10);
const SUPPORT_LABEL: &str = "support";
const FALLBACK_BUG_LABEL: &str = "bug";
const BUG_LABEL_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const LABEL_PAGE: usize = 100;

#[derive(Debug, thiserror::Error)]
pub(in crate::api) enum GitHubError {
	#[error("the GitHub app isn't configured")]
	NotConfigured,
	#[error("unable to sign the GitHub app token: {0}")]
	Signing(#[from] jsonwebtoken::errors::Error),
	#[error("unable to reach GitHub: {0}")]
	Request(#[from] reqwest::Error),
	#[error("GitHub answered {status}: {body}")]
	Status { status: StatusCode, body: String },
	#[error("GitHub sent an answer that couldn't be read: {0}")]
	Shape(String),
	#[error(transparent)]
	NotSent(Box<Self>)
}

impl GitHubError {
	/// Whether the write surely didn't happen, so sending it again can't duplicate it.
	pub(in crate::api) fn safe_to_retry(&self) -> bool {
		match self {
			Self::NotConfigured | Self::Signing(_) | Self::NotSent(_) => true,
			Self::Request(error) => error.is_connect(),
			Self::Status { status, .. } => status.is_client_error(),
			Self::Shape(_) => false
		}
	}
}

struct AppKey {
	app_id: String,
	key: EncodingKey
}

pub(in crate::api) struct GitHubApp {
	app: Option<AppKey>,
	webhook_secret: Option<Vec<u8>>,
	tokens: Cache<String, String>,
	bug_labels: Cache<String, String>,
	direct: Option<Client>,
	failures: AtomicU32,
	health: Mutex<Health>
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Health {
	last_success: Option<DateTime<Utc>>,
	failing_since: Option<DateTime<Utc>>
}

impl Health {
	fn succeeded(&mut self, now: DateTime<Utc>) {
		self.last_success = Some(now);
		self.failing_since = None;
	}

	fn failed(&mut self, now: DateTime<Utc>) { self.failing_since.get_or_insert(now); }

	fn ok(&self, configured: bool, now: DateTime<Utc>) -> bool {
		configured
			&& self
				.failing_since
				.is_none_or(|since| now - since < FAILING_GRACE)
	}
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
pub(in crate::api) struct GitHubStatus {
	pub(in crate::api) ok: bool,
	pub(in crate::api) last_success_at: Option<DateTime<Utc>>
}

fn reached(status: StatusCode) -> bool {
	!status.is_server_error()
		&& !matches!(
			status,
			StatusCode::UNAUTHORIZED
				| StatusCode::FORBIDDEN
				| StatusCode::TOO_MANY_REQUESTS
		)
}

impl fmt::Debug for GitHubApp {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("GitHubApp")
			.field("configured", &self.app.is_some())
			.field("webhooks", &self.webhook_secret.is_some())
			.finish_non_exhaustive()
	}
}

#[derive(Debug, Serialize)]
struct Claims {
	iat: i64,
	exp: i64,
	iss: String
}

#[derive(Debug, Deserialize)]
struct Installation {
	id: u64
}

#[derive(Debug, Deserialize)]
struct AccessToken {
	token: String
}

#[derive(Debug, Clone, Deserialize)]
struct CreatedComment {
	id: i64
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::api) struct CreatedIssue {
	pub(in crate::api) number: u64,
	pub(in crate::api) html_url: String
}

#[derive(Debug, Clone, Deserialize)]
pub(in crate::api) struct RemoteIssue {
	pub(in crate::api) number: u64,
	pub(in crate::api) html_url: String,
	pub(in crate::api) title: String,
	pub(in crate::api) state: String,
	#[serde(default)]
	pub(in crate::api) state_reason: Option<String>,
	#[serde(default)]
	pub(in crate::api) pull_request: Option<Value>,
	pub(in crate::api) repository_url: String
}

impl RemoteIssue {
	pub(in crate::api) fn repo(&self) -> Option<String> {
		repo_of_api_url(&self.repository_url)
	}
}

#[derive(Debug, Deserialize)]
struct RemoteRepo {
	full_name: String
}

#[derive(Debug, Deserialize)]
pub(in crate::api) struct SearchPage<T> {
	#[serde(default = "Vec::new")]
	pub(in crate::api) items: Vec<T>
}

#[derive(Debug, Deserialize)]
pub(in crate::api) struct FoundIssue {
	pub(in crate::api) number: u64,
	pub(in crate::api) title: String,
	#[serde(default)]
	pub(in crate::api) labels: Vec<FoundLabel>,
	#[serde(default)]
	pub(in crate::api) pull_request: Option<Value>,
	#[serde(default)]
	pub(in crate::api) repository_url: String
}

#[derive(Debug, Deserialize)]
pub(in crate::api) struct FoundLabel {
	pub(in crate::api) name: String
}

#[derive(Debug, Deserialize)]
pub(in crate::api) struct FoundCode {
	pub(in crate::api) path: String,
	pub(in crate::api) repository: FoundRepo
}

#[derive(Debug, Deserialize)]
pub(in crate::api) struct FoundRepo {
	pub(in crate::api) full_name: String
}

#[derive(Debug, Deserialize)]
pub(in crate::api) struct RepoInfo {
	pub(in crate::api) full_name: String,
	#[serde(default)]
	pub(in crate::api) private: bool,
	pub(in crate::api) default_branch: String
}

#[derive(Debug, Deserialize)]
pub(in crate::api) struct CommitRef {
	pub(in crate::api) sha: String
}

#[derive(Debug)]
pub(in crate::api) enum IssueLookup {
	Found(RemoteIssue),
	Moved(String),
	Gone
}

#[derive(Debug)]
pub(in crate::api) enum Followed {
	Found(RemoteIssue),
	Hidden
}

pub(in crate::api) fn repo_of_api_url(url: &str) -> Option<String> {
	let rest = url
		.trim_end_matches('/')
		.strip_prefix(API)?
		.strip_prefix("/repos/")?;
	let (owner, name) = rest.split_once('/')?;
	(!owner.is_empty() && !name.is_empty() && !name.contains('/'))
		.then(|| format!("{owner}/{name}"))
}

pub(in crate::api) fn signature_matches(
	secret: &[u8],
	header: Option<&str>,
	body: &[u8]
) -> bool {
	let Some(hex) = header.and_then(|value| value.trim().strip_prefix(SIGNATURE_PREFIX))
	else {
		return false;
	};
	let Some(expected) = decode_hex(hex) else {
		return false;
	};
	let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
		return false;
	};
	mac.update(body);
	mac.verify_slice(&expected).is_ok()
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
	if !text.len().is_multiple_of(2) {
		return None;
	}
	text.as_bytes()
		.chunks(2)
		.map(|pair| {
			let high = char::from(*pair.first()?).to_digit(16)?;
			let low = char::from(*pair.get(1)?).to_digit(16)?;
			u8::try_from(high * 16 + low).ok()
		})
		.collect()
}

impl GitHubApp {
	pub(in crate::api) fn from_args(args: &ServeArgs) -> Self {
		let app_id = args.github_app_id.trim();
		let pem = args.github_app_private_key.expose().replace("\\n", "\n");
		let app = if app_id.is_empty() || pem.trim().is_empty() {
			None
		} else {
			match EncodingKey::from_rsa_pem(pem.as_bytes()) {
				Ok(key) => Some(AppKey {
					app_id: app_id.to_owned(),
					key
				}),
				Err(error) => {
					tracing::error!(
						%error,
						"GITHUB_APP_PRIVATE_KEY isn't a valid RSA key, so filing GitHub issues is off"
					);
					None
				}
			}
		};
		let secret = args.github_webhook_secret.expose().trim();
		Self {
			app,
			webhook_secret: (!secret.is_empty()).then(|| secret.as_bytes().to_vec()),
			tokens: Cache::builder().time_to_live(TOKEN_TTL).build(),
			bug_labels: Cache::builder().time_to_live(BUG_LABEL_TTL).build(),
			direct: Client::builder().redirect(Policy::none()).build().ok(),
			failures: AtomicU32::new(0),
			health: Mutex::new(Health::default())
		}
	}

	pub(in crate::api) fn configured(&self) -> bool { self.app.is_some() }

	fn health(&self) -> MutexGuard<'_, Health> {
		self.health.lock().unwrap_or_else(PoisonError::into_inner)
	}

	pub(in crate::api) fn status(&self) -> GitHubStatus {
		let health = *self.health();
		GitHubStatus {
			ok: health.ok(self.configured(), Utc::now()),
			last_success_at: health.last_success
		}
	}

	async fn send(&self, builder: RequestBuilder) -> Result<Response, GitHubError> {
		let sent = builder.send().await;
		let now = Utc::now();
		match &sent {
			Ok(response) if reached(response.status()) => self.health().succeeded(now),
			_ => self.health().failed(now)
		}
		Ok(sent?)
	}

	pub(in crate::api) fn webhooks_configured(&self) -> bool {
		self.webhook_secret.is_some()
	}

	pub(in crate::api) fn verify_webhook(
		&self,
		header: Option<&str>,
		body: &[u8]
	) -> bool {
		self.webhook_secret
			.as_deref()
			.is_some_and(|secret| signature_matches(secret, header, body))
	}

	pub(in crate::api) fn note_failure(&self) -> u32 {
		self.failures
			.fetch_add(1, Ordering::SeqCst)
			.saturating_add(1)
	}

	pub(in crate::api) fn note_success(&self) {
		self.failures.store(0, Ordering::SeqCst);
	}

	fn app_token(&self) -> Result<String, GitHubError> {
		let app = self.app.as_ref().ok_or(GitHubError::NotConfigured)?;
		let now = Utc::now().timestamp();
		let claims = Claims {
			iat: now - 60,
			exp: now + 9 * 60,
			iss: app.app_id.clone()
		};
		encode(&Header::new(Algorithm::RS256), &claims, &app.key).map_err(|error| {
			self.health().failed(Utc::now());
			error.into()
		})
	}

	/// GitHub answers 404 or 422 here when the app isn't installed or lacks a
	/// permission, so any refusal counts against the app's health.
	fn noted(&self, token: Result<String, GitHubError>) -> Result<String, GitHubError> {
		if token.is_err() {
			self.health().failed(Utc::now());
		}
		token
	}

	async fn installation_token(
		&self,
		client: &Client,
		repo: &str
	) -> Result<String, GitHubError> {
		self.noted(self.fetch_installation_token(client, repo).await)
	}

	async fn fetch_installation_token(
		&self,
		client: &Client,
		repo: &str
	) -> Result<String, GitHubError> {
		if let Some(token) = self.tokens.get(repo).await {
			return Ok(token);
		}
		let jwt = self.app_token()?;
		let installation: Installation = read(
			request(client.get(format!("{API}/repos/{repo}/installation")), &jwt)
				.send()
				.await?
		)
		.await?;
		let name = repo.split_once('/').map_or(repo, |(_, name)| name);
		let access: AccessToken = read(
			request(
				client.post(format!(
					"{API}/app/installations/{}/access_tokens",
					installation.id
				)),
				&jwt
			)
			.json(&json!({
				"repositories": [name],
				"permissions": { "issues": "write", "contents": "read" },
			}))
			.send()
			.await?
		)
		.await?;
		self.tokens
			.insert(repo.to_owned(), access.token.clone())
			.await;
		Ok(access.token)
	}

	async fn org_token(
		&self,
		client: &Client,
		owner: &str
	) -> Result<String, GitHubError> {
		self.noted(self.fetch_org_token(client, owner).await)
	}

	async fn fetch_org_token(
		&self,
		client: &Client,
		owner: &str
	) -> Result<String, GitHubError> {
		let key = org_key(owner);
		if let Some(token) = self.tokens.get(&key).await {
			return Ok(token);
		}
		let jwt = self.app_token()?;
		let installation: Installation = read(
			request(client.get(format!("{API}/orgs/{owner}/installation")), &jwt)
				.send()
				.await?
		)
		.await?;
		let access: AccessToken = read(
			request(
				client.post(format!(
					"{API}/app/installations/{}/access_tokens",
					installation.id
				)),
				&jwt
			)
			.json(&json!({ "permissions": { "issues": "write" } }))
			.send()
			.await?
		)
		.await?;
		self.tokens.insert(key, access.token.clone()).await;
		Ok(access.token)
	}

	fn direct(&self) -> Result<&Client, GitHubError> {
		self.direct
			.as_ref()
			.ok_or_else(|| GitHubError::Shape("no client for GitHub reads".to_owned()))
	}

	pub(in crate::api) async fn issue(
		&self,
		client: &Client,
		repo: &str,
		number: i32
	) -> Result<IssueLookup, GitHubError> {
		let owner = owner_of(repo);
		let token = self.org_token(client, owner).await?;
		let response = self
			.send(request(
				self.direct()?
					.get(format!("{API}/repos/{repo}/issues/{number}")),
				&token
			))
			.await?;
		let status = response.status();
		if status.is_redirection() {
			let location = response
				.headers()
				.get(header::LOCATION)
				.and_then(|value| value.to_str().ok())
				.map(str::to_owned)
				.ok_or_else(|| {
					GitHubError::Shape("a redirect without a location".to_owned())
				})?;
			return Ok(IssueLookup::Moved(location));
		}
		if status == StatusCode::GONE {
			return Ok(IssueLookup::Gone);
		}
		if status == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(&org_key(owner)).await;
		}
		read(response).await.map(IssueLookup::Found)
	}

	pub(in crate::api) async fn follow(
		&self,
		client: &Client,
		owner: &str,
		location: &str
	) -> Result<Followed, GitHubError> {
		if !location.starts_with(API) {
			return Err(GitHubError::Shape(
				"a redirect away from the GitHub API".to_owned()
			));
		}
		let token = self.org_token(client, owner).await?;
		let response = self.send(request(client.get(location), &token)).await?;
		match response.status() {
			StatusCode::NOT_FOUND | StatusCode::FORBIDDEN | StatusCode::GONE =>
				Ok(Followed::Hidden),
			_ => read(response).await.map(Followed::Found)
		}
	}

	pub(in crate::api) async fn renamed_to(
		&self,
		client: &Client,
		repo: &str
	) -> Result<Option<String>, GitHubError> {
		let token = self.org_token(client, owner_of(repo)).await?;
		let found: RemoteRepo = read(
			self.send(request(client.get(format!("{API}/repos/{repo}")), &token))
				.await?
		)
		.await?;
		Ok((!found.full_name.eq_ignore_ascii_case(repo)).then_some(found.full_name))
	}

	pub(in crate::api) async fn graphql(
		&self,
		client: &Client,
		repo: &str,
		query: &str,
		variables: Value
	) -> Result<Value, GitHubError> {
		let token = self.installation_token(client, repo).await?;
		let response = self
			.send(
				request(client.post(GRAPHQL), &token)
					.json(&json!({ "query": query, "variables": variables }))
			)
			.await?;
		let body: Value = read(response).await?;
		if let Some(errors) = body.get("errors").filter(|errors| !errors.is_null()) {
			let text: String = errors.to_string().chars().take(MAX_ERROR_CHARS).collect();
			return Err(GitHubError::Shape(text));
		}
		Ok(body.get("data").cloned().unwrap_or(Value::Null))
	}

	async fn bug_label(&self, client: &Client, repo: &str, token: &str) -> String {
		let key = repo.to_lowercase();
		if let Some(label) = self.bug_labels.get(&key).await {
			return label;
		}
		let listed = match self
			.send(request(
				client.get(format!("{API}/repos/{repo}/labels?per_page={LABEL_PAGE}")),
				token
			))
			.await
		{
			Ok(response) => read::<Vec<FoundLabel>>(response).await,
			Err(error) => Err(error)
		};
		match listed {
			Ok(labels) => {
				let label = pick_bug_label(labels.iter().map(|label| label.name.as_str()))
					.unwrap_or(FALLBACK_BUG_LABEL)
					.to_owned();
				self.bug_labels.insert(key, label.clone()).await;
				label
			}
			Err(error) => {
				tracing::warn!(%error, repo, "couldn't read the repo's labels, using the default bug label");
				FALLBACK_BUG_LABEL.to_owned()
			}
		}
	}

	pub(in crate::api) async fn create_issue(
		&self,
		client: &Client,
		repo: &str,
		title: &str,
		body: &str
	) -> Result<CreatedIssue, GitHubError> {
		let token = self
			.installation_token(client, repo)
			.await
			.map_err(|error| GitHubError::NotSent(Box::new(error)))?;
		let labels = [
			SUPPORT_LABEL.to_owned(),
			self.bug_label(client, repo, &token).await
		];
		let response = self
			.send(
				request(client.post(format!("{API}/repos/{repo}/issues")), &token)
					.json(&json!({ "title": title, "body": body, "labels": labels }))
			)
			.await?;
		if response.status() == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(repo).await;
		}
		read(response).await
	}

	pub(in crate::api) async fn edit_issue_body(
		&self,
		client: &Client,
		repo: &str,
		number: i32,
		body: &str
	) -> Result<(), GitHubError> {
		let token = self.installation_token(client, repo).await?;
		let response = self
			.send(
				request(
					client.patch(format!("{API}/repos/{repo}/issues/{number}")),
					&token
				)
				.json(&json!({ "body": body }))
			)
			.await?;
		if response.status() == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(repo).await;
		}
		let _: Value = read(response).await?;
		Ok(())
	}

	pub(in crate::api) async fn create_issue_comment(
		&self,
		client: &Client,
		repo: &str,
		number: i32,
		body: &str
	) -> Result<i64, GitHubError> {
		let token = self.installation_token(client, repo).await?;
		let response = self
			.send(
				request(
					client.post(format!("{API}/repos/{repo}/issues/{number}/comments")),
					&token
				)
				.json(&json!({ "body": body }))
			)
			.await?;
		if response.status() == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(repo).await;
		}
		let created: CreatedComment = read(response).await?;
		Ok(created.id)
	}

	pub(in crate::api) async fn edit_issue_comment(
		&self,
		client: &Client,
		repo: &str,
		comment_id: i64,
		body: &str
	) -> Result<(), GitHubError> {
		let token = self.installation_token(client, repo).await?;
		let response = self
			.send(
				request(
					client.patch(format!(
						"{API}/repos/{repo}/issues/comments/{comment_id}"
					)),
					&token
				)
				.json(&json!({ "body": body }))
			)
			.await?;
		if response.status() == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(repo).await;
		}
		let _: Value = read(response).await?;
		Ok(())
	}
}

impl GitHubApp {
	pub(in crate::api) async fn read_public<T: for<'de> Deserialize<'de>>(
		&self,
		client: &Client,
		repo: &str,
		path: &str
	) -> Result<T, GitHubError> {
		let url = format!("{API}/repos/{repo}/{path}");
		if self.configured() {
			// The app has no access to other owners' repos, so a refusal here is normal.
			match self.fetch_installation_token(client, repo).await {
				Ok(token) => {
					let response = self.send(request(client.get(&url), &token)).await?;
					let status = response.status();
					if status == StatusCode::UNAUTHORIZED {
						self.tokens.invalidate(repo).await;
					}
					if status != StatusCode::UNAUTHORIZED
						&& status != StatusCode::FORBIDDEN
					{
						return read(response).await;
					}
				}
				Err(error) => {
					tracing::debug!(%error, repo, "reading GitHub without the app");
				}
			}
		}
		let response = client
			.get(&url)
			.header("accept", ACCEPT)
			.header("x-github-api-version", API_VERSION)
			.timeout(REQUEST_TIMEOUT)
			.send()
			.await?;
		read(response).await
	}

	pub(in crate::api) async fn search<T: for<'de> Deserialize<'de>>(
		&self,
		client: &Client,
		repo: &str,
		kind: &str,
		query: &str,
		per_page: usize
	) -> Result<SearchPage<T>, GitHubError> {
		let token = self.installation_token(client, repo).await?;
		let url = format!(
			"{API}/search/{kind}?q={}&per_page={per_page}",
			urlencoding::encode(query)
		);
		let response = self.send(request(client.get(url), &token)).await?;
		if response.status() == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(repo).await;
		}
		read(response).await
	}

	pub(in crate::api) async fn repository(
		&self,
		client: &Client,
		repo: &str
	) -> Result<RepoInfo, GitHubError> {
		let token = self.installation_token(client, repo).await?;
		let response = self
			.send(request(client.get(format!("{API}/repos/{repo}")), &token))
			.await?;
		if response.status() == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(repo).await;
		}
		read(response).await
	}

	pub(in crate::api) async fn read_with_app<T: for<'de> Deserialize<'de>>(
		&self,
		client: &Client,
		repo: &str,
		path: &str
	) -> Result<T, GitHubError> {
		let token = self.installation_token(client, repo).await?;
		let response = self
			.send(request(
				client.get(format!("{API}/repos/{repo}/{path}")),
				&token
			))
			.await?;
		if response.status() == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(repo).await;
		}
		read(response).await
	}
}

fn bug_label_rank(name: &str) -> Option<u8> {
	let lower = name.trim().to_lowercase();
	if lower == FALLBACK_BUG_LABEL {
		return Some(0);
	}
	let core = lower
		.rsplit([':', '/'])
		.next()
		.unwrap_or(&lower)
		.trim_matches(|c: char| !c.is_alphanumeric());
	match core {
		"bug" => Some(1),
		"bugs" | "bug report" => Some(2),
		_ => None
	}
}

fn pick_bug_label<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
	names
		.into_iter()
		.filter_map(|name| bug_label_rank(name).map(|rank| (rank, name)))
		.min_by_key(|(rank, _)| *rank)
		.map(|(_, name)| name)
}

fn owner_of(repo: &str) -> &str { repo.split_once('/').map_or(repo, |(owner, _)| owner) }

fn org_key(owner: &str) -> String { format!("org:{}", owner.to_lowercase()) }

fn request(builder: RequestBuilder, bearer: &str) -> RequestBuilder {
	builder
		.bearer_auth(bearer)
		.header("accept", ACCEPT)
		.header("x-github-api-version", API_VERSION)
		.timeout(REQUEST_TIMEOUT)
}

async fn read<T: for<'de> Deserialize<'de>>(
	response: Response
) -> Result<T, GitHubError> {
	let status = response.status();
	if !status.is_success() {
		let body: String = response
			.text()
			.await
			.unwrap_or_default()
			.chars()
			.take(MAX_ERROR_CHARS)
			.collect();
		return Err(GitHubError::Status { status, body });
	}
	Ok(response.json().await?)
}

#[cfg(test)]
mod tests {
	use std::sync::{Mutex, atomic::AtomicU32};

	use chrono::{TimeDelta, Utc};
	use hmac::{Hmac, Mac};
	use moka::future::Cache;
	use reqwest::StatusCode;
	use sha2::Sha256;

	use super::{
		FoundCode,
		FoundIssue,
		GitHubApp,
		GitHubError,
		Health,
		RepoInfo,
		SearchPage,
		decode_hex,
		reached,
		repo_of_api_url,
		signature_matches
	};

	#[test]
	fn only_filings_github_surely_dropped_are_safe_to_retry() {
		let status = |status| GitHubError::Status {
			status,
			body: String::new()
		};
		assert!(status(StatusCode::FORBIDDEN).safe_to_retry());
		assert!(!status(StatusCode::SERVICE_UNAVAILABLE).safe_to_retry());
		assert!(!status(StatusCode::BAD_GATEWAY).safe_to_retry());
		assert!(!GitHubError::Shape(String::new()).safe_to_retry());
		let token = GitHubError::NotSent(Box::new(status(StatusCode::BAD_GATEWAY)));
		assert!(token.safe_to_retry());
	}

	fn sign(secret: &[u8], body: &[u8]) -> String {
		let mut mac = Hmac::<Sha256>::new_from_slice(secret)
			.expect("hmac accepts keys of any length");
		mac.update(body);
		let hex: String = mac
			.finalize()
			.into_bytes()
			.iter()
			.map(|byte| format!("{byte:02x}"))
			.collect();
		format!("sha256={hex}")
	}

	#[test]
	fn webhook_signatures_are_checked_on_the_raw_body() {
		let body = br#"{"action":"closed","issue":{"number":1}}"#;
		let good = sign(b"secret", body);
		assert!(signature_matches(b"secret", Some(&good), body));
		assert!(signature_matches(
			b"secret",
			Some(&good.to_uppercase().replace("SHA256=", "sha256=")),
			body
		));
		assert!(!signature_matches(b"other", Some(&good), body));
		assert!(!signature_matches(
			b"secret",
			Some(&good),
			br#"{"action":"opened"}"#
		));
		assert!(!signature_matches(b"secret", None, body));
		assert!(!signature_matches(b"secret", Some("sha1=abcd"), body));
		assert!(!signature_matches(b"secret", Some("sha256=zz"), body));
		assert!(!signature_matches(
			b"secret",
			Some(&good[..good.len() - 2]),
			body
		));
	}

	#[test]
	fn hex_and_repo_urls_parse() {
		assert_eq!(decode_hex("00ff10"), Some(vec![0, 255, 16]));
		assert_eq!(decode_hex("0"), None);
		assert_eq!(decode_hex("gg"), None);
		assert_eq!(
			repo_of_api_url("https://api.github.com/repos/Polyfrost/PolyPlus"),
			Some("Polyfrost/PolyPlus".to_owned())
		);
		assert_eq!(
			repo_of_api_url("https://api.github.com/repositories/12"),
			None
		);
		assert_eq!(repo_of_api_url("https://example.com/repos/a/b"), None);
	}

	#[test]
	fn health_turns_bad_only_after_ten_minutes_of_failures() {
		let start = Utc::now();
		let mut health = Health::default();
		assert!(health.ok(true, start));
		assert!(!health.ok(false, start));

		health.failed(start);
		health.failed(start + TimeDelta::minutes(5));
		assert!(health.ok(true, start + TimeDelta::minutes(9)));
		assert!(!health.ok(true, start + TimeDelta::minutes(10)));

		health.succeeded(start + TimeDelta::minutes(11));
		assert_eq!(health.last_success, Some(start + TimeDelta::minutes(11)));
		assert!(health.ok(true, start + TimeDelta::minutes(30)));

		health.failed(start + TimeDelta::minutes(40));
		assert!(health.ok(true, start + TimeDelta::minutes(45)));
		assert!(!health.ok(true, start + TimeDelta::minutes(51)));
		assert_eq!(health.last_success, Some(start + TimeDelta::minutes(11)));
	}

	#[test]
	fn a_refused_token_counts_as_failing() {
		let app = GitHubApp {
			app: None,
			webhook_secret: None,
			tokens: Cache::new(1),
			bug_labels: Cache::new(1),
			direct: None,
			failures: AtomicU32::new(0),
			health: Mutex::default()
		};
		let refused = app.noted(Err(GitHubError::Status {
			status: StatusCode::NOT_FOUND,
			body: String::new()
		}));
		assert!(refused.is_err());
		assert!(app.health().failing_since.is_some());
	}

	#[test]
	fn only_answers_that_reach_the_app_count_as_working() {
		assert!(reached(StatusCode::OK));
		assert!(reached(StatusCode::NOT_FOUND));
		assert!(reached(StatusCode::GONE));
		assert!(reached(StatusCode::MOVED_PERMANENTLY));
		assert!(!reached(StatusCode::UNAUTHORIZED));
		assert!(!reached(StatusCode::FORBIDDEN));
		assert!(!reached(StatusCode::TOO_MANY_REQUESTS));
		assert!(!reached(StatusCode::BAD_GATEWAY));
	}

	#[test]
	fn search_answers_parse_from_github_fixtures() {
		let issues: SearchPage<FoundIssue> = serde_json::from_str(
			r#"{"total_count": 2, "incomplete_results": false, "items": [
				{"number": 12, "title": "Crash on start", "body": "secret", "state": "open",
				 "repository_url": "https://api.github.com/repos/Polyfrost/OneConfig",
				 "labels": [{"id": 1, "name": "bug"}, {"id": 2, "name": "support"}]},
				{"number": 13, "title": "A PR", "labels": [],
				 "repository_url": "https://api.github.com/repos/Polyfrost/OneConfig",
				 "pull_request": {"url": "https://api.github.com/repos/Polyfrost/OneConfig/pulls/13"}}
			]}"#
		)
		.expect("the issue search fixture parses");
		assert_eq!(issues.items.len(), 2);
		let first = &issues.items[0];
		assert_eq!(first.number, 12);
		assert_eq!(first.title, "Crash on start");
		let labels: Vec<&str> = first
			.labels
			.iter()
			.map(|label| label.name.as_str())
			.collect();
		assert_eq!(labels, ["bug", "support"]);
		assert!(first.pull_request.is_none());
		assert!(issues.items[1].pull_request.is_some());

		let code: SearchPage<FoundCode> = serde_json::from_str(
			r#"{"total_count": 1, "items": [{"name": "Config.kt", "path": "src/main/Config.kt",
				"sha": "abc", "repository": {"id": 5, "full_name": "Polyfrost/OneConfig", "private": false}}]}"#
		)
		.expect("the code search fixture parses");
		assert_eq!(code.items[0].path, "src/main/Config.kt");
		assert_eq!(code.items[0].repository.full_name, "Polyfrost/OneConfig");

		let empty: SearchPage<FoundCode> = serde_json::from_str(r#"{"total_count": 0}"#)
			.expect("an empty answer parses");
		assert!(empty.items.is_empty());

		let repo: RepoInfo = serde_json::from_str(
			r#"{"full_name": "Polyfrost/Hidden", "private": true, "default_branch": "main"}"#
		)
		.expect("the repo fixture parses");
		assert!(repo.private);
		assert_eq!(repo.default_branch, "main");
	}
}
