use chrono::{DateTime, FixedOffset};
use serde_json::Value;

pub(super) const MAX_BODY_CHARS: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RepoData {
	pub(super) github_id: i64,
	pub(super) node_id: String,
	pub(super) owner: String,
	pub(super) name: String,
	pub(super) full_name: String,
	pub(super) private: bool,
	pub(super) archived: Option<bool>,
	pub(super) has_issues: Option<bool>
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrData {
	pub(super) github_id: i64,
	pub(super) repo_github_id: i64,
	pub(super) number: i32,
	pub(super) title: String,
	pub(super) state: &'static str,
	pub(super) url: String,
	pub(super) author_login: String,
	pub(super) updated_at: DateTime<FixedOffset>
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IssueData {
	pub(super) github_id: i64,
	pub(super) node_id: String,
	pub(super) number: i32,
	pub(super) title: String,
	pub(super) body: String,
	pub(super) body_truncated: bool,
	pub(super) author_login: String,
	pub(super) open: bool,
	pub(super) state_reason: Option<String>,
	pub(super) issue_type: Option<String>,
	pub(super) labels: Vec<String>,
	pub(super) assignees: Vec<String>,
	pub(super) comments_count: i32,
	pub(super) reactions_up: Option<i32>,
	pub(super) created_at: DateTime<FixedOffset>,
	pub(super) updated_at: DateTime<FixedOffset>,
	pub(super) closed_at: Option<DateTime<FixedOffset>>,
	pub(super) last_comment_at: Option<DateTime<FixedOffset>>,
	pub(super) closing_prs: Option<Vec<PrData>>
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
	value.pointer(pointer).and_then(Value::as_str)
}

fn owned(value: &Value, pointer: &str) -> String {
	text(value, pointer).unwrap_or_default().to_owned()
}

fn int(value: &Value, pointer: &str) -> Option<i64> { value.pointer(pointer)?.as_i64() }

fn small(value: &Value, pointer: &str) -> Option<i32> {
	int(value, pointer).and_then(|number| i32::try_from(number).ok())
}

fn time(value: &Value, pointer: &str) -> Option<DateTime<FixedOffset>> {
	text(value, pointer).and_then(|text| DateTime::parse_from_rfc3339(text).ok())
}

fn names(value: &Value, pointer: &str, field: &str) -> Vec<String> {
	value
		.pointer(pointer)
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(|item| item.get(field).and_then(Value::as_str))
		.map(str::to_owned)
		.collect()
}

pub(super) fn cut_body(body: &str) -> (String, bool) {
	let mut chars = body.char_indices();
	match chars.nth(MAX_BODY_CHARS) {
		Some((index, _)) => (body.get(..index).unwrap_or(body).to_owned(), true),
		None => (body.to_owned(), false)
	}
}

pub(super) fn repo_from_rest(repo: &Value) -> Option<RepoData> {
	let full_name = text(repo, "/full_name")?.to_owned();
	let (owner, name) = full_name.split_once('/')?;
	Some(RepoData {
		github_id: int(repo, "/id")?,
		node_id: owned(repo, "/node_id"),
		owner: text(repo, "/owner/login").unwrap_or(owner).to_owned(),
		name: text(repo, "/name").unwrap_or(name).to_owned(),
		private: repo
			.get("private")
			.and_then(Value::as_bool)
			.unwrap_or(false),
		archived: repo.get("archived").and_then(Value::as_bool),
		has_issues: repo.get("has_issues").and_then(Value::as_bool),
		full_name
	})
}

pub(super) fn is_pull_request(issue: &Value) -> bool {
	issue
		.get("pull_request")
		.is_some_and(|pull| !pull.is_null())
}

pub(super) fn issue_from_rest(issue: &Value) -> Option<IssueData> {
	if is_pull_request(issue) {
		return None;
	}
	let (body, body_truncated) = cut_body(text(issue, "/body").unwrap_or_default());
	let created_at = time(issue, "/created_at")?;
	Some(IssueData {
		github_id: int(issue, "/id")?,
		node_id: owned(issue, "/node_id"),
		number: small(issue, "/number")?,
		title: owned(issue, "/title"),
		body,
		body_truncated,
		author_login: owned(issue, "/user/login"),
		open: text(issue, "/state") != Some("closed"),
		state_reason: text(issue, "/state_reason").map(str::to_owned),
		issue_type: text(issue, "/type/name").map(str::to_owned),
		labels: names(issue, "/labels", "name"),
		assignees: names(issue, "/assignees", "login"),
		comments_count: small(issue, "/comments").unwrap_or(0),
		reactions_up: small(issue, "/reactions/+1"),
		updated_at: time(issue, "/updated_at").unwrap_or(created_at),
		created_at,
		closed_at: time(issue, "/closed_at"),
		last_comment_at: None,
		closing_prs: None
	})
}

fn thumbs_up(node: &Value) -> Option<i32> {
	let groups = node.get("reactionGroups")?.as_array()?;
	Some(
		groups
			.iter()
			.find(|group| text(group, "/content") == Some("THUMBS_UP"))
			.and_then(|group| small(group, "/reactors/totalCount"))
			.unwrap_or(0)
	)
}

fn graphql_reason(reason: Option<&str>) -> Option<String> {
	reason.map(str::to_ascii_lowercase)
}

pub(super) fn pr_from_graphql(pr: &Value) -> Option<PrData> {
	let state = if pr.get("merged").and_then(Value::as_bool).unwrap_or(false)
		|| text(pr, "/state") == Some("MERGED")
	{
		"merged"
	} else if text(pr, "/state") == Some("CLOSED") {
		"closed"
	} else if pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false) {
		"draft"
	} else {
		"open"
	};
	Some(PrData {
		github_id: int(pr, "/databaseId")?,
		repo_github_id: int(pr, "/repository/databaseId")?,
		number: small(pr, "/number")?,
		title: owned(pr, "/title"),
		state,
		url: owned(pr, "/url"),
		author_login: owned(pr, "/author/login"),
		updated_at: time(pr, "/updatedAt")?
	})
}

pub(super) fn issue_from_graphql(node: &Value) -> Option<IssueData> {
	let (body, body_truncated) = cut_body(text(node, "/body").unwrap_or_default());
	let created_at = time(node, "/createdAt")?;
	let closing_prs = node
		.pointer("/closedByPullRequestsReferences/nodes")
		.and_then(Value::as_array)
		.map(|prs| prs.iter().filter_map(pr_from_graphql).collect());
	Some(IssueData {
		github_id: int(node, "/databaseId")?,
		node_id: owned(node, "/id"),
		number: small(node, "/number")?,
		title: owned(node, "/title"),
		body,
		body_truncated,
		author_login: owned(node, "/author/login"),
		open: text(node, "/state") != Some("CLOSED"),
		state_reason: graphql_reason(text(node, "/stateReason")),
		issue_type: text(node, "/issueType/name").map(str::to_owned),
		labels: names(node, "/labels/nodes", "name"),
		assignees: names(node, "/assignees/nodes", "login"),
		comments_count: small(node, "/comments/totalCount").unwrap_or(0),
		reactions_up: thumbs_up(node),
		updated_at: time(node, "/updatedAt").unwrap_or(created_at),
		created_at,
		closed_at: time(node, "/closedAt"),
		last_comment_at: node
			.pointer("/comments/nodes")
			.and_then(Value::as_array)
			.and_then(|nodes| nodes.last())
			.and_then(|comment| time(comment, "/createdAt")),
		closing_prs
	})
}

pub(super) fn issue_fields() -> &'static str {
	concat!(
		"databaseId id number title body state stateReason createdAt updatedAt closedAt ",
		"author { login } issueType { name } ",
		"labels(first: 50) { nodes { name } } ",
		"assignees(first: 20) { nodes { login } } ",
		"comments(last: 1) { totalCount nodes { createdAt } } ",
		"reactionGroups { content reactors { totalCount } } ",
		"closedByPullRequestsReferences(first: 10, includeClosedPrs: true) { nodes { ",
		"databaseId number title state isDraft merged url updatedAt author { login } ",
		"repository { databaseId } } }"
	)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{
		MAX_BODY_CHARS,
		cut_body,
		issue_from_graphql,
		issue_from_rest,
		pr_from_graphql,
		repo_from_rest
	};

	#[test]
	fn rest_issues_parse_and_pull_requests_are_skipped() {
		let issue = json!({
			"id": 99, "node_id": "I_1", "number": 7, "title": "Crash on launch",
			"body": "Steps to reproduce", "user": {"login": "kiwi"}, "state": "closed",
			"state_reason": "not_planned", "type": {"name": "Bug"},
			"labels": [{"name": "bug"}, {"name": "crash"}], "assignees": [{"login": "rook"}],
			"comments": 3, "created_at": "2026-12-01T10:00:00Z",
			"updated_at": "2026-12-02T10:00:00Z", "closed_at": "2026-12-03T10:00:00Z"
		});
		let parsed = issue_from_rest(&issue).expect("parses");
		assert_eq!(parsed.github_id, 99);
		assert!(!parsed.open);
		assert_eq!(parsed.state_reason.as_deref(), Some("not_planned"));
		assert_eq!(parsed.issue_type.as_deref(), Some("Bug"));
		assert_eq!(parsed.labels, vec!["bug", "crash"]);
		assert_eq!(parsed.assignees, vec!["rook"]);
		assert_eq!(parsed.comments_count, 3);
		let mut pull = issue.clone();
		pull["pull_request"] = json!({"url": "x"});
		assert!(issue_from_rest(&pull).is_none());
		pull["pull_request"] = json!(null);
		assert!(issue_from_rest(&pull).is_some());
	}

	#[test]
	fn long_bodies_are_cut_on_a_character_boundary() {
		let body = "é".repeat(MAX_BODY_CHARS + 5);
		let (cut, truncated) = cut_body(&body);
		assert!(truncated);
		assert_eq!(cut.chars().count(), MAX_BODY_CHARS);
		assert_eq!(cut_body("short"), ("short".to_owned(), false));
	}

	#[test]
	fn graphql_issues_carry_their_closing_prs() {
		let node = json!({
			"databaseId": 5, "id": "I_5", "number": 12, "title": "HUD resets",
			"body": null, "state": "OPEN", "stateReason": "REOPENED",
			"createdAt": "2026-11-01T00:00:00Z", "updatedAt": "2026-11-02T00:00:00Z",
			"author": {"login": "mossy"}, "issueType": null,
			"labels": {"nodes": [{"name": "bug"}]},
			"assignees": {"nodes": []},
			"comments": {"totalCount": 2, "nodes": [{"createdAt": "2026-11-05T00:00:00Z"}]},
			"closedByPullRequestsReferences": {"nodes": [{
				"databaseId": 70, "number": 13, "title": "Fix HUD", "state": "OPEN",
				"isDraft": true, "merged": false, "url": "https://github.com/a/b/pull/13",
				"updatedAt": "2026-11-03T00:00:00Z", "author": {"login": "nyx"},
				"repository": {"databaseId": 1}
			}]}
		});
		let parsed = issue_from_graphql(&node).expect("parses");
		assert!(parsed.open);
		assert_eq!(parsed.state_reason.as_deref(), Some("reopened"));
		assert_eq!(parsed.body, "");
		assert_eq!(parsed.comments_count, 2);
		assert!(parsed.last_comment_at.is_some());
		let prs = parsed.closing_prs.expect("prs");
		assert_eq!(prs.len(), 1);
		assert_eq!(prs.first().map(|pr| pr.state), Some("draft"));
	}

	#[test]
	fn pr_states_follow_merge_then_close_then_draft() {
		let base = json!({
			"databaseId": 1, "number": 2, "title": "t", "url": "u",
			"updatedAt": "2026-11-03T00:00:00Z", "repository": {"databaseId": 3}
		});
		let with = |patch: serde_json::Value| {
			let mut pr = base.clone();
			if let (Some(target), Some(fields)) = (pr.as_object_mut(), patch.as_object())
			{
				target.extend(fields.clone());
			}
			pr_from_graphql(&pr).map(|pr| pr.state)
		};
		assert_eq!(
			with(json!({"state": "MERGED", "merged": true})),
			Some("merged")
		);
		assert_eq!(with(json!({"state": "CLOSED"})), Some("closed"));
		assert_eq!(
			with(json!({"state": "OPEN", "isDraft": true})),
			Some("draft")
		);
		assert_eq!(with(json!({"state": "OPEN"})), Some("open"));
	}

	#[test]
	fn repos_parse_from_payloads() {
		let repo = json!({
			"id": 1, "node_id": "R_1", "name": "Polydium", "full_name": "Polyfrost/Polydium",
			"owner": {"login": "Polyfrost"}, "private": true, "archived": false
		});
		let parsed = repo_from_rest(&repo).expect("parses");
		assert_eq!(parsed.owner, "Polyfrost");
		assert!(parsed.private);
		assert_eq!(parsed.has_issues, None);
		assert!(repo_from_rest(&json!({"id": 1, "full_name": "nope"})).is_none());
	}
}
