use std::{
	collections::HashMap,
	fmt,
	sync::{Mutex, MutexGuard, PoisonError},
	time::Duration
};

use chrono::{DateTime, TimeDelta, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use moka::future::Cache;
use reqwest::{
	Client,
	RequestBuilder,
	Response,
	StatusCode,
	header::HeaderMap,
	redirect::Policy
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::commands::{Secret, ServeArgs};

const API_VERSION: &str = "2022-11-28";
const ACCEPT: &str = "application/vnd.github+json";
const TOKEN_TTL: Duration = Duration::from_secs(50 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_CHARS: usize = 300;
const CONCURRENT: usize = 2;
const FIRST_BACKOFF: TimeDelta = TimeDelta::seconds(60);
const LAST_BACKOFF: TimeDelta = TimeDelta::minutes(15);

#[derive(Debug, thiserror::Error)]
pub(in crate::api) enum ReadError {
	#[error("the GitHub app isn't configured")]
	NotConfigured,
	#[error("GitHub reads are paused until {0}")]
	Paused(DateTime<Utc>),
	#[error("unable to sign the GitHub app token: {0}")]
	Signing(#[from] jsonwebtoken::errors::Error),
	#[error("unable to reach GitHub: {0}")]
	Request(#[from] reqwest::Error),
	#[error("GitHub answered {status}: {body}")]
	Status { status: StatusCode, body: String },
	#[error("GitHub sent an answer that couldn't be read: {0}")]
	Shape(String),
	#[error("only read queries are allowed")]
	NotARead
}

pub(in crate::api) type ReadResult<T> = Result<T, ReadError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Pool {
	Rest(i64),
	Graphql(i64),
	App
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(in crate::api) struct Budget {
	limit: Option<u64>,
	remaining: Option<u64>,
	reset_at: Option<DateTime<Utc>>,
	backoff_until: Option<DateTime<Utc>>,
	backoff: Option<TimeDelta>
}

impl Budget {
	pub(in crate::api) fn paused_until(
		&self,
		floor: f64,
		now: DateTime<Utc>
	) -> Option<DateTime<Utc>> {
		if let Some(until) = self.backoff_until.filter(|until| *until > now) {
			return Some(until);
		}
		let (Some(limit), Some(remaining), Some(reset_at)) =
			(self.limit, self.remaining, self.reset_at)
		else {
			return None;
		};
		let low = (remaining as f64) < floor * limit as f64;
		(low && reset_at > now).then_some(reset_at)
	}

	pub(in crate::api) fn observe(
		&mut self,
		limit: Option<u64>,
		remaining: Option<u64>,
		reset_at: Option<DateTime<Utc>>
	) {
		if limit.is_some() {
			self.limit = limit;
		}
		if remaining.is_some() {
			self.remaining = remaining;
		}
		if reset_at.is_some() {
			self.reset_at = reset_at;
		}
	}

	pub(in crate::api) fn refused(
		&mut self,
		retry_after: Option<TimeDelta>,
		now: DateTime<Utc>
	) {
		let wait = retry_after.unwrap_or_else(|| {
			self.backoff
				.map_or(FIRST_BACKOFF, |last| (last * 2).min(LAST_BACKOFF))
		});
		if retry_after.is_none() {
			self.backoff = Some(wait);
		}
		self.backoff_until = Some(now + wait);
	}

	pub(in crate::api) fn worked(&mut self) {
		self.backoff = None;
		self.backoff_until = None;
	}
}

#[derive(Debug, Clone)]
pub(in crate::api) struct Reply {
	pub(in crate::api) status: StatusCode,
	pub(in crate::api) location: Option<String>,
	pub(in crate::api) body: Value
}

#[derive(Debug, Clone)]
pub(in crate::api) struct GithubUser {
	pub(in crate::api) id: i64,
	pub(in crate::api) login: String
}

struct AppKey {
	app_id: String,
	key: EncodingKey
}

pub(in crate::api) struct TrackerGitHub {
	app: Option<AppKey>,
	api: String,
	web: String,
	client_id: String,
	client_secret: Secret,
	client: Client,
	tokens: Cache<i64, String>,
	gate: Semaphore,
	budgets: Mutex<HashMap<Pool, Budget>>,
	floor: Mutex<f64>
}

impl fmt::Debug for TrackerGitHub {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("TrackerGitHub")
			.field("configured", &self.app.is_some())
			.field("api", &self.api)
			.field("linking", &self.linking_configured())
			.finish_non_exhaustive()
	}
}

#[derive(Debug, Serialize)]
struct Claims {
	iat: i64,
	exp: i64,
	iss: String
}

pub(in crate::api) fn read_permissions() -> Value {
	json!({
		"issues": "read",
		"pull_requests": "read",
		"metadata": "read",
		"members": "read"
	})
}

pub(in crate::api) fn is_read_query(query: &str) -> bool {
	let trimmed = query.trim_start();
	let lowered = trimmed.to_ascii_lowercase();
	(lowered.starts_with("query") || lowered.starts_with('{'))
		&& !lowered.contains("mutation")
		&& !lowered.contains("subscription")
}

fn number_header(headers: &HeaderMap, name: &str) -> Option<u64> {
	headers
		.get(name)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.trim().parse().ok())
}

fn retry_after(headers: &HeaderMap) -> Option<TimeDelta> {
	number_header(headers, "retry-after")
		.and_then(|secs| i64::try_from(secs).ok())
		.map(TimeDelta::seconds)
}

fn reset_header(headers: &HeaderMap) -> Option<DateTime<Utc>> {
	number_header(headers, "x-ratelimit-reset")
		.and_then(|secs| i64::try_from(secs).ok())
		.and_then(|secs| DateTime::from_timestamp(secs, 0))
}

fn trim_error(text: &str) -> String { text.chars().take(MAX_ERROR_CHARS).collect() }

impl TrackerGitHub {
	pub(in crate::api) fn from_args(args: &ServeArgs) -> Self {
		let app_id = args.github_app_id.trim();
		let pem = args.github_app_private_key.expose().replace("\\n", "\n");
		let app = if app_id.is_empty() || pem.trim().is_empty() {
			None
		} else {
			EncodingKey::from_rsa_pem(pem.as_bytes())
				.ok()
				.map(|key| AppKey {
					app_id: app_id.to_owned(),
					key
				})
		};
		Self {
			app,
			api: args.github_api_url.trim().trim_end_matches('/').to_owned(),
			web: args.github_web_url.trim().trim_end_matches('/').to_owned(),
			client_id: args.github_app_client_id.trim().to_owned(),
			client_secret: args.github_app_client_secret.clone(),
			client: Client::builder()
				.redirect(Policy::none())
				.timeout(REQUEST_TIMEOUT)
				.build()
				.unwrap_or_default(),
			tokens: Cache::builder().time_to_live(TOKEN_TTL).build(),
			gate: Semaphore::new(CONCURRENT),
			budgets: Mutex::new(HashMap::new()),
			floor: Mutex::new(0.2)
		}
	}

	pub(in crate::api) fn configured(&self) -> bool { self.app.is_some() }

	pub(in crate::api) fn web_url(&self) -> &str { &self.web }

	pub(in crate::api) fn linking_configured(&self) -> bool {
		!self.client_id.is_empty() && !self.client_secret.is_empty()
	}

	pub(in crate::api) fn set_floor(&self, floor: f64) {
		*self.floor.lock().unwrap_or_else(PoisonError::into_inner) = floor;
	}

	fn budgets(&self) -> MutexGuard<'_, HashMap<Pool, Budget>> {
		self.budgets.lock().unwrap_or_else(PoisonError::into_inner)
	}

	fn check(&self, pool: Pool) -> ReadResult<()> {
		let floor = *self.floor.lock().unwrap_or_else(PoisonError::into_inner);
		match self
			.budgets()
			.get(&pool)
			.and_then(|budget| budget.paused_until(floor, Utc::now()))
		{
			Some(until) => Err(ReadError::Paused(until)),
			None => Ok(())
		}
	}

	fn note(&self, pool: Pool, status: StatusCode, headers: &HeaderMap) {
		let mut budgets = self.budgets();
		let budget = budgets.entry(pool).or_default();
		budget.observe(
			number_header(headers, "x-ratelimit-limit"),
			number_header(headers, "x-ratelimit-remaining"),
			reset_header(headers)
		);
		let exhausted = number_header(headers, "x-ratelimit-remaining") == Some(0);
		if status == StatusCode::TOO_MANY_REQUESTS
			|| (status == StatusCode::FORBIDDEN
				&& (exhausted || headers.contains_key("retry-after")))
		{
			budget.refused(retry_after(headers), Utc::now());
		} else if status.is_success() {
			budget.worked();
		}
	}

	fn note_graphql(&self, installation: i64, body: &Value) {
		let Some(rate) = body.pointer("/data/rateLimit") else {
			return;
		};
		let reset = rate
			.get("resetAt")
			.and_then(Value::as_str)
			.and_then(|text| DateTime::parse_from_rfc3339(text).ok())
			.map(|at| at.with_timezone(&Utc));
		self.budgets()
			.entry(Pool::Graphql(installation))
			.or_default()
			.observe(
				rate.get("limit").and_then(Value::as_u64),
				rate.get("remaining").and_then(Value::as_u64),
				reset
			);
	}

	fn app_jwt(&self) -> ReadResult<String> {
		let app = self.app.as_ref().ok_or(ReadError::NotConfigured)?;
		let now = Utc::now().timestamp();
		let claims = Claims {
			iat: now - 60,
			exp: now + 9 * 60,
			iss: app.app_id.clone()
		};
		Ok(encode(&Header::new(Algorithm::RS256), &claims, &app.key)?)
	}

	fn headers(&self, builder: RequestBuilder, bearer: &str) -> RequestBuilder {
		builder
			.bearer_auth(bearer)
			.header("accept", ACCEPT)
			.header("x-github-api-version", API_VERSION)
			.header("user-agent", "polyfrost-issue-tracker")
	}

	async fn send(&self, pool: Pool, builder: RequestBuilder) -> ReadResult<Response> {
		self.check(pool)?;
		let _permit = self
			.gate
			.acquire()
			.await
			.map_err(|_| ReadError::Shape("the request gate closed".to_owned()))?;
		let response = builder.send().await?;
		self.note(pool, response.status(), response.headers());
		Ok(response)
	}

	async fn reply(response: Response) -> ReadResult<Reply> {
		let status = response.status();
		let location = response
			.headers()
			.get("location")
			.and_then(|value| value.to_str().ok())
			.map(str::to_owned);
		let text = response.text().await?;
		let body = if text.trim().is_empty() {
			Value::Null
		} else {
			serde_json::from_str(&text).unwrap_or(Value::String(trim_error(&text)))
		};
		Ok(Reply {
			status,
			location,
			body
		})
	}

	fn failed(reply: &Reply) -> ReadError {
		ReadError::Status {
			status: reply.status,
			body: trim_error(&reply.body.to_string())
		}
	}

	async fn token(&self, installation: i64) -> ReadResult<String> {
		if let Some(token) = self.tokens.get(&installation).await {
			return Ok(token);
		}
		let jwt = self.app_jwt()?;
		let response = self
			.send(
				Pool::App,
				self.headers(
					self.client.post(format!(
						"{}/app/installations/{installation}/access_tokens",
						self.api
					)),
					&jwt
				)
				.json(&json!({ "permissions": read_permissions() }))
			)
			.await?;
		let reply = Self::reply(response).await?;
		if !reply.status.is_success() {
			return Err(Self::failed(&reply));
		}
		let token = reply
			.body
			.get("token")
			.and_then(Value::as_str)
			.ok_or_else(|| {
				ReadError::Shape("an installation token without a token".to_owned())
			})?
			.to_owned();
		self.tokens.insert(installation, token.clone()).await;
		Ok(token)
	}

	pub(in crate::api) async fn get(
		&self,
		installation: i64,
		path: &str
	) -> ReadResult<Reply> {
		let token = self.token(installation).await?;
		let url = if path.starts_with("http") {
			if !path.starts_with(&self.api) {
				return Err(ReadError::Shape(
					"a link away from the GitHub API".to_owned()
				));
			}
			path.to_owned()
		} else {
			format!("{}/{}", self.api, path.trim_start_matches('/'))
		};
		let response = self
			.send(
				Pool::Rest(installation),
				self.headers(self.client.get(url), &token)
			)
			.await?;
		let reply = Self::reply(response).await?;
		if reply.status == StatusCode::UNAUTHORIZED {
			self.tokens.invalidate(&installation).await;
		}
		Ok(reply)
	}

	pub(in crate::api) async fn get_ok(
		&self,
		installation: i64,
		path: &str
	) -> ReadResult<Value> {
		let reply = self.get(installation, path).await?;
		if reply.status.is_success() {
			Ok(reply.body)
		} else {
			Err(Self::failed(&reply))
		}
	}

	pub(in crate::api) async fn graphql(
		&self,
		installation: i64,
		query: &str,
		variables: Value
	) -> ReadResult<Value> {
		if !is_read_query(query) {
			return Err(ReadError::NotARead);
		}
		let token = self.token(installation).await?;
		let response = self
			.send(
				Pool::Graphql(installation),
				self.headers(self.client.post(format!("{}/graphql", self.api)), &token)
					.json(&json!({ "query": query, "variables": variables }))
			)
			.await?;
		let reply = Self::reply(response).await?;
		if !reply.status.is_success() {
			if reply.status == StatusCode::UNAUTHORIZED {
				self.tokens.invalidate(&installation).await;
			}
			return Err(Self::failed(&reply));
		}
		self.note_graphql(installation, &reply.body);
		if let Some(errors) = reply.body.get("errors").filter(|errors| !errors.is_null())
		{
			return Err(ReadError::Shape(trim_error(&errors.to_string())));
		}
		Ok(reply.body.get("data").cloned().unwrap_or(Value::Null))
	}

	pub(in crate::api) async fn app_get(&self, path: &str) -> ReadResult<Value> {
		let jwt = self.app_jwt()?;
		let response = self
			.send(
				Pool::App,
				self.headers(
					self.client.get(format!(
						"{}/{}",
						self.api,
						path.trim_start_matches('/')
					)),
					&jwt
				)
			)
			.await?;
		let reply = Self::reply(response).await?;
		if reply.status.is_success() {
			Ok(reply.body)
		} else {
			Err(Self::failed(&reply))
		}
	}

	pub(in crate::api) fn authorize_url(
		&self,
		state: &str,
		redirect: &str
	) -> Option<String> {
		self.linking_configured().then(|| {
			format!(
				"{}/login/oauth/authorize?client_id={}&state={}&redirect_uri={}",
				self.web,
				urlencoding::encode(&self.client_id),
				urlencoding::encode(state),
				urlencoding::encode(redirect)
			)
		})
	}

	pub(in crate::api) async fn user_for_code(
		&self,
		code: &str,
		redirect: &str
	) -> ReadResult<GithubUser> {
		if !self.linking_configured() {
			return Err(ReadError::NotConfigured);
		}
		let response = self
			.client
			.post(format!("{}/login/oauth/access_token", self.web))
			.header("accept", "application/json")
			.form(&[
				("client_id", self.client_id.as_str()),
				("client_secret", self.client_secret.expose()),
				("code", code),
				("redirect_uri", redirect)
			])
			.send()
			.await?;
		let reply = Self::reply(response).await?;
		let token = reply
			.body
			.get("access_token")
			.and_then(Value::as_str)
			.filter(|_| reply.status.is_success())
			.ok_or_else(|| Self::failed(&reply))?
			.to_owned();
		let response = self
			.headers(self.client.get(format!("{}/user", self.api)), &token)
			.send()
			.await?;
		let reply = Self::reply(response).await?;
		drop(token);
		if !reply.status.is_success() {
			return Err(Self::failed(&reply));
		}
		let id = reply
			.body
			.get("id")
			.and_then(Value::as_i64)
			.ok_or_else(|| ReadError::Shape("a GitHub user without an id".to_owned()))?;
		let login = reply
			.body
			.get("login")
			.and_then(Value::as_str)
			.ok_or_else(|| ReadError::Shape("a GitHub user without a login".to_owned()))?
			.to_owned();
		Ok(GithubUser { id, login })
	}
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, Utc};
	use reqwest::header::{HeaderMap, HeaderValue};
	use serde_json::json;

	use super::{Budget, is_read_query, read_permissions, retry_after};

	#[test]
	fn tokens_ask_only_for_read_access() {
		let permissions = read_permissions();
		let map = permissions.as_object().expect("an object");
		assert_eq!(map.len(), 4);
		assert!(map.values().all(|level| level == &json!("read")));
	}

	#[test]
	fn only_queries_reach_graphql() {
		assert!(is_read_query(
			"query($owner: String!) { repository { id } }"
		));
		assert!(is_read_query("  { viewer { login } }"));
		assert!(!is_read_query(
			"mutation { addComment(input: {}) { clientMutationId } }"
		));
		assert!(!is_read_query("query { a } mutation { b }"));
		assert!(!is_read_query("subscription { x }"));
	}

	#[test]
	fn reads_pause_under_the_floor_until_the_reset() {
		let now = Utc::now();
		let mut budget = Budget::default();
		assert_eq!(budget.paused_until(0.2, now), None);
		budget.observe(Some(5000), Some(1200), Some(now + TimeDelta::minutes(10)));
		assert_eq!(budget.paused_until(0.2, now), None);
		budget.observe(None, Some(999), None);
		assert_eq!(
			budget.paused_until(0.2, now),
			Some(now + TimeDelta::minutes(10))
		);
		assert_eq!(budget.paused_until(0.2, now + TimeDelta::minutes(11)), None);
	}

	#[test]
	fn refusals_back_off_from_a_minute_to_fifteen() {
		let now = Utc::now();
		let mut budget = Budget::default();
		budget.refused(None, now);
		assert_eq!(
			budget.paused_until(0.2, now),
			Some(now + TimeDelta::seconds(60))
		);
		budget.refused(None, now);
		assert_eq!(
			budget.paused_until(0.2, now),
			Some(now + TimeDelta::seconds(120))
		);
		for _ in 0..10 {
			budget.refused(None, now);
		}
		assert_eq!(
			budget.paused_until(0.2, now),
			Some(now + TimeDelta::minutes(15))
		);
		budget.refused(Some(TimeDelta::seconds(7)), now);
		assert_eq!(
			budget.paused_until(0.2, now),
			Some(now + TimeDelta::seconds(7))
		);
		budget.worked();
		assert_eq!(budget.paused_until(0.2, now), None);
	}

	#[test]
	fn retry_after_is_read_in_seconds() {
		let mut headers = HeaderMap::new();
		assert_eq!(retry_after(&headers), None);
		headers.insert("retry-after", HeaderValue::from_static("30"));
		assert_eq!(retry_after(&headers), Some(TimeDelta::seconds(30)));
	}
}
