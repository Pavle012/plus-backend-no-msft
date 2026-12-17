use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State}
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{
	ApiState,
	mcp::untrusted::{Source, wrap},
	support::{
		SupportError,
		agent::{
			AgentCaller,
			issues::{github_error, search_words}
		},
		github::{CommitRef, FoundCode, GitHubApp},
		issue_sync,
		staff::issues::IssueError
	}
};

const MAX_HITS: usize = 20;
const MAX_FILE_LINES: usize = 500;
const MAX_PATH_CHARS: usize = 512;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CodeSearch {
	repo: String,
	q: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CodeFileQuery {
	repo: String,
	path: String,
	from: Option<usize>,
	to: Option<usize>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CodeHits {
	repo: String,
	commit_sha: String,
	paths: Vec<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CodeFile {
	repo: String,
	path: String,
	commit_sha: String,
	from: usize,
	to: usize,
	total_lines: usize,
	code: String
}

struct Head {
	repo: String,
	sha: String
}

fn safe_ref(name: &str) -> bool {
	!name.is_empty()
		&& !name.contains("..")
		&& name
			.chars()
			.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/'))
}

fn encoded_path(path: &str) -> Option<String> {
	let path = path.trim().trim_start_matches('/');
	if path.is_empty() || path.chars().count() > MAX_PATH_CHARS {
		return None;
	}
	let segments: Vec<&str> = path.split('/').collect();
	if segments
		.iter()
		.any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
	{
		return None;
	}
	Some(
		segments
			.iter()
			.map(|segment| urlencoding::encode(segment).into_owned())
			.collect::<Vec<_>>()
			.join("/")
	)
}

fn decode(content: &Value) -> Result<String, IssueError> {
	let not_text = || {
		SupportError::unprocessable("not_text", "That file isn't a text file under 1 MB")
	};
	if content.get("type").and_then(Value::as_str) != Some("file") {
		return Err(
			SupportError::unprocessable("not_a_file", "That path isn't a file").into()
		);
	}
	if content.get("encoding").and_then(Value::as_str) != Some("base64") {
		return Err(not_text().into());
	}
	let packed: String = content
		.get("content")
		.and_then(Value::as_str)
		.unwrap_or_default()
		.chars()
		.filter(|ch| !ch.is_whitespace())
		.collect();
	let bytes = STANDARD.decode(packed).map_err(|_| not_text())?;
	String::from_utf8(bytes).map_err(|_| not_text().into())
}

fn slice(
	text: &str,
	from: Option<usize>,
	to: Option<usize>
) -> (usize, usize, usize, String) {
	let lines: Vec<&str> = text.lines().collect();
	let total = lines.len();
	let from = from.unwrap_or(1).max(1);
	let last = from.saturating_add(MAX_FILE_LINES - 1);
	let to = to.unwrap_or(last).min(last).min(total);
	let picked = if from > to {
		String::new()
	} else {
		lines
			.get(from - 1..to)
			.map(|lines| lines.join("\n"))
			.unwrap_or_default()
	};
	(from, to, total, picked)
}

async fn public_head(
	state: &ApiState,
	github: &GitHubApp,
	repo: &str
) -> Result<Head, IssueError> {
	let repo = issue_sync::require_repo(state, repo).await?;
	if !github.configured() {
		return Err(IssueError::NotConfigured);
	}
	let info = github
		.repository(&state.client, &repo)
		.await
		.map_err(github_error)?;
	if info.private {
		return Err(SupportError::Forbidden(
			"That repository is private, so its code can't be read"
		)
		.into());
	}
	if !safe_ref(&info.default_branch) {
		return Err(IssueError::GitHubDown);
	}
	let commit: CommitRef = github
		.read_with_app(
			&state.client,
			&info.full_name,
			&format!("commits/{}", info.default_branch)
		)
		.await
		.map_err(github_error)?;
	Ok(Head {
		repo: info.full_name,
		sha: commit.sha
	})
}

pub(super) fn search_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentSearchCode")
		.summary("Search a repo's code")
		.description(
			"Searches the default branch of a public allowlisted repo (`422 \
			 repo_not_allowed`, `403 forbidden` for a private one) and answers up to 20 \
			 matching file paths, each wrapped as `<untrusted source=\"github\">`, with \
			 the branch's `commit_sha`. Search qualifiers in `q` (anything with a `:`) \
			 are dropped. `503 github_not_configured` while the GitHub app isn't set \
			 up, `502 github_unavailable` when GitHub can't be reached."
		)
		.tag("support-agent")
}

pub(super) async fn search(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Query(query): Query<CodeSearch>
) -> Result<Json<CodeHits>, IssueError> {
	let words = search_words(&query.q)?;
	let github = state.support_runtime.github();
	let head = public_head(&state, github, &query.repo).await?;
	let found = github
		.search::<FoundCode>(
			&state.client,
			&head.repo,
			"code",
			&format!("repo:{} {words}", head.repo),
			MAX_HITS
		)
		.await
		.map_err(github_error)?;
	let paths = found
		.items
		.into_iter()
		.filter(|hit| hit.repository.full_name.eq_ignore_ascii_case(&head.repo))
		.take(MAX_HITS)
		.map(|hit| wrap(Source::Github, &hit.path))
		.collect();
	Ok(Json(CodeHits {
		repo: head.repo,
		commit_sha: head.sha,
		paths
	}))
}

pub(super) fn file_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentReadCode")
		.summary("Read a file from a repo")
		.description(
			"Reads lines `from` to `to` (1-based, at most 500 per call) of a text file \
			 on the default branch of a public allowlisted repo (`422 \
			 repo_not_allowed`, `403 forbidden` for a private one). `code` comes \
			 wrapped as `<untrusted source=\"github\">`; `commit_sha` names the commit \
			 read and `total_lines` the file's length. `404` for a missing file, `422 \
			 not_a_file` for a folder, `422 not_text` for a binary file or one over 1 \
			 MB. `503 github_not_configured` while the GitHub app isn't set up, `502 \
			 github_unavailable` when GitHub can't be reached."
		)
		.tag("support-agent")
}

pub(super) async fn file(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Query(query): Query<CodeFileQuery>
) -> Result<Json<CodeFile>, IssueError> {
	let path = encoded_path(&query.path)
		.ok_or_else(|| SupportError::invalid("That path isn't valid"))?;
	let github = state.support_runtime.github();
	let head = public_head(&state, github, &query.repo).await?;
	let content: Value = github
		.read_with_app(
			&state.client,
			&head.repo,
			&format!("contents/{path}?ref={}", head.sha)
		)
		.await
		.map_err(github_error)?;
	let text = decode(&content)?;
	let (from, to, total_lines, picked) = slice(&text, query.from, query.to);
	Ok(Json(CodeFile {
		repo: head.repo,
		path: query.path.trim().trim_start_matches('/').to_owned(),
		commit_sha: head.sha,
		from,
		to,
		total_lines,
		code: wrap(Source::Github, &picked)
	}))
}
