use std::{collections::HashMap, sync::OnceLock, time::Duration};

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{prelude::*, support_issues, support_ticket_issues, support_tickets};
use reqwest::StatusCode;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Select,
	sea_query::Expr
};
use serde_json::Value;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			github::GitHubError,
			issue_sync::linked_tickets,
			staff::{
				issues::{IssueError, public_value, ticket_blocklist},
				views::open_json
			},
			test_builds::recorded_version
		}
	},
	utils::{debounce::Debouncer, encryption::MessageCipher}
};

const DELAY: Duration = Duration::from_secs(30);
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(15);
const BATCH: u64 = 20;
const MAX_VALUES: usize = 8;
pub(super) const MINECRAFT_KEYS: [&str; 3] = ["minecraft_version", "minecraft", "mc_version"];
pub(super) const LOADER_KEYS: [&str; 2] = ["loader", "mod_loader"];

static UPDATER: OnceLock<Debouncer> = OnceLock::new();

enum Outcome {
	Posted(i64),
	Retry,
	Drop
}

#[derive(Default)]
struct Seen(HashMap<String, usize>);

impl Seen {
	fn add(&mut self, value: Option<String>) {
		if let Some(value) = value {
			*self.0.entry(value).or_default() += 1;
		}
	}

	fn line(&self, label: &str) -> Option<String> {
		if self.0.is_empty() {
			return None;
		}
		let mut values: Vec<(&String, &usize)> = self.0.iter().collect();
		values
			.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
		let mut parts: Vec<String> = values
			.iter()
			.take(MAX_VALUES)
			.map(|(value, count)| format!("{value} ({count})"))
			.collect();
		if values.len() > MAX_VALUES {
			parts.push(format!("{} more", values.len() - MAX_VALUES));
		}
		Some(format!("{label}: {}", parts.join(", ")))
	}
}

pub(super) fn start(state: &ApiState) {
	UPDATER.get_or_init(|| {
		let state = state.clone();
		Debouncer::spawn(DELAY, move || {
			let state = state.clone();
			async move {
				if let Err(error) = flush(&state).await {
					tracing::warn!(%error, "couldn't update the GitHub count comments");
				}
			}
		})
	});
}

pub(super) fn kick() {
	if let Some(updater) = UPDATER.get() {
		updater.trigger();
	}
}

fn due() -> Select<SupportIssues> {
	SupportIssues::find()
		.filter(support_issues::Column::CountCommentDueAt.lte(Utc::now().fixed_offset()))
		.filter(support_issues::Column::Number.is_not_null())
		.filter(support_issues::Column::GoneAt.is_null())
}

pub(super) async fn tick(state: &ApiState) -> Result<(), DbErr> {
	if !state.support_runtime.github().configured() {
		return Ok(());
	}
	if due().count(&state.database).await? > 0 {
		kick();
	}
	Ok(())
}

async fn flush(state: &ApiState) -> SupportResult<()> {
	if !state.support_runtime.github().configured() {
		return Ok(());
	}
	let cipher = state.support_runtime.cipher()?;
	let rows = due()
		.order_by_asc(support_issues::Column::CountCommentDueAt)
		.limit(BATCH)
		.all(&state.database)
		.await?;
	for row in &rows {
		update(state, cipher, row).await?;
	}
	if rows.len() as u64 >= BATCH {
		kick();
	}
	Ok(())
}

async fn update(
	state: &ApiState,
	cipher: &MessageCipher,
	row: &support_issues::Model
) -> SupportResult<()> {
	let (Some(number), Some(due_at)) = (row.number, row.count_comment_due_at) else {
		return Ok(());
	};
	let db = &state.database;
	let tickets = linked_tickets(db, row.id).await?;
	if tickets.is_empty() && row.count_comment_id.is_none() {
		settle(db, row.id, due_at, None).await?;
		return Ok(());
	}
	let body = body_of(db, cipher, row, &tickets).await?;
	match post(state, row, number, &body).await {
		Outcome::Posted(comment_id) =>
			settle(db, row.id, due_at, Some(comment_id)).await?,
		Outcome::Drop => settle(db, row.id, due_at, None).await?,
		Outcome::Retry => retry(db, row.id, due_at).await?
	}
	Ok(())
}

async fn settle(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	due_at: DateTime<FixedOffset>,
	comment_id: Option<i64>
) -> Result<(), DbErr> {
	let mut update = SupportIssues::update_many()
		.col_expr(
			support_issues::Column::CountCommentDueAt,
			Expr::cust_with_values(
				"CASE WHEN count_comment_due_at = $1 THEN NULL ELSE \
				 count_comment_due_at END",
				[due_at]
			)
		)
		.filter(support_issues::Column::Id.eq(issue_id));
	if let Some(comment_id) = comment_id {
		update = update.col_expr(
			support_issues::Column::CountCommentId,
			Expr::value(comment_id)
		);
	}
	update.exec(db).await?;
	Ok(())
}

async fn retry(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	due_at: DateTime<FixedOffset>
) -> Result<(), DbErr> {
	SupportIssues::update_many()
		.col_expr(
			support_issues::Column::CountCommentDueAt,
			Expr::value((Utc::now() + RETRY_AFTER).fixed_offset())
		)
		.filter(support_issues::Column::Id.eq(issue_id))
		.filter(support_issues::Column::CountCommentDueAt.eq(due_at))
		.exec(db)
		.await?;
	Ok(())
}

fn failed(row: &support_issues::Model, error: &GitHubError) -> Outcome {
	tracing::warn!(%error, repo = row.repo, number = row.number, "couldn't write a GitHub count comment");
	match error {
		GitHubError::Status { status, .. }
			if status.is_client_error()
				&& !matches!(
					*status,
					StatusCode::UNAUTHORIZED
						| StatusCode::FORBIDDEN
						| StatusCode::REQUEST_TIMEOUT
						| StatusCode::TOO_MANY_REQUESTS
				) =>
			Outcome::Drop,
		_ => Outcome::Retry
	}
}

async fn post(
	state: &ApiState,
	row: &support_issues::Model,
	number: i32,
	body: &str
) -> Outcome {
	let github = state.support_runtime.github();
	let client = &state.client;
	if let Some(comment_id) = row.count_comment_id {
		match github
			.edit_issue_comment(client, &row.repo, comment_id, body)
			.await
		{
			Ok(()) => return Outcome::Posted(comment_id),
			Err(GitHubError::Status {
				status: StatusCode::NOT_FOUND,
				..
			}) => {}
			Err(error) => return failed(row, &error)
		}
	}
	match github
		.create_issue_comment(client, &row.repo, number, body)
		.await
	{
		Ok(comment_id) => Outcome::Posted(comment_id),
		Err(error) => failed(row, &error)
	}
}

pub(super) fn text_of<'a>(sources: &[Option<&'a Value>], keys: &[&str]) -> Option<&'a str> {
	sources.iter().flatten().find_map(|source| {
		keys.iter()
			.find_map(|key| source.get(*key).and_then(Value::as_str))
			.map(str::trim)
			.filter(|text| !text.is_empty())
	})
}

pub(super) fn capitalized(text: &str) -> String {
	let mut chars = text.chars();
	match chars.next() {
		Some(first) => first.to_uppercase().chain(chars).collect(),
		None => String::new()
	}
}

async fn blocked_names(
	db: &impl ConnectionTrait,
	tickets: &[support_tickets::Model]
) -> SupportResult<Vec<String>> {
	let mut blocked = Vec::new();
	for ticket in tickets {
		match ticket_blocklist(db, ticket).await {
			Ok(names) => blocked.extend(names),
			Err(IssueError::Support(SupportError::NotFound)) => {}
			Err(IssueError::Support(error)) => return Err(error),
			Err(_) => {}
		}
	}
	blocked.sort();
	blocked.dedup();
	Ok(blocked)
}

async fn body_of(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	row: &support_issues::Model,
	tickets: &[support_tickets::Model]
) -> SupportResult<String> {
	let project = match row.project_id {
		Some(id) => SupportProjects::find_by_id(id).one(db).await?,
		None => None
	};
	let mod_ids: Vec<String> = match (&row.fixed_mod_id, &project) {
		(Some(id), _) => vec![id.clone()],
		(None, Some(project)) => project.mod_ids.clone(),
		(None, None) => Vec::new()
	};
	let blocked = blocked_names(db, tickets).await?;
	let mut versions = Seen::default();
	let mut minecraft = Seen::default();
	let mut renderers = Seen::default();
	let mut gpus = Seen::default();
	for ticket in tickets {
		let info = open_json(cipher, ticket.client_info.clone()).ok().flatten();
		let summary = open_json(cipher, ticket.log_summary.clone()).ok().flatten();
		let sources = [info.as_ref(), summary.as_ref()];
		versions.add(
			recorded_version(info.as_ref(), summary.as_ref(), &mod_ids)
				.and_then(|version| public_value(&version, &blocked))
		);
		let game = text_of(&sources, &MINECRAFT_KEYS).map(|version| {
			match text_of(&sources, &LOADER_KEYS) {
				Some(loader) => format!("{version} {}", capitalized(loader)),
				None => version.to_owned()
			}
		});
		minecraft.add(game.and_then(|game| public_value(&game, &blocked)));
		renderers.add(
			text_of(&sources, &["renderer"])
				.and_then(|renderer| public_value(renderer, &blocked))
		);
		gpus.add(text_of(&sources, &["gpu"]).and_then(|gpu| public_value(gpu, &blocked)));
	}
	let after_fix = SupportTicketIssues::find()
		.filter(support_ticket_issues::Column::IssueId.eq(row.id))
		.filter(support_ticket_issues::Column::AfterFixAt.is_not_null())
		.count(db)
		.await?;
	let mut lines = vec![format!("**Linked support tickets: {}**", tickets.len())];
	if after_fix > 0 {
		lines.push(format!("Reports after the fix: {after_fix}"));
	}
	if let Some(label) = project
		.as_ref()
		.and_then(|project| public_value(&project.name, &[]))
	{
		lines.extend(versions.line(&label));
	}
	lines.extend(minecraft.line("Minecraft"));
	lines.extend(renderers.line("Renderer"));
	lines.extend(gpus.line("GPU"));
	Ok(lines.join("\n"))
}
