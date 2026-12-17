use entities::{prelude::*, staff_github_links, support_alerts, support_settings_history};
use sea_orm::{
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	Statement,
	Value as SqlValue,
	sea_query::Expr
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
	access::Viewer,
	routes::visible_row,
	score::{band_name, round1},
	settings::{AlertSettings, SETTINGS_KEY},
	store::write_event
};
use crate::api::{
	ApiState,
	permissions::{has, perm, roles_of, union},
	support::{
		alerts::{FEED_UPSERT, ISSUE_ALERT, raise, view},
		away::is_away,
		push::PushKind,
		staff::{access::maintained_projects, events::StaffEvent, views::user_names}
	}
};

pub(super) const ENTERED_P0: &str = "entered_p0";
pub(super) const BAND_JUMP: &str = "band_jump";
pub(super) const STALE_P0: &str = "stale_p0";
const SCORING_CHANGE: &str = "scoring_change";
const PUSH_TITLE: &str = "Issue alert";
const RECEIVES_ALERTS: u64 = perm::VIEW_SUPPORT
	| perm::MANAGE_SUPPORT
	| perm::SUPPORT_DEV
	| perm::MANAGE_ISSUES
	| perm::ADMINISTRATOR;

const CLAIM_SQL: &str = concat!(
	"INSERT INTO issue_alerts (issue_id, kind, sent_at) VALUES ($1, $2, now()) ",
	"ON CONFLICT (issue_id, kind) DO UPDATE SET sent_at = now() ",
	"WHERE issue_alerts.sent_at <= now() - make_interval(hours => $3) RETURNING issue_id"
);
const FACTS_SQL: &str = concat!(
	"SELECT g.id, r.full_name AS repo, g.number, g.title, g.state, g.project_id, ",
	"p.maintainer_ids, sc.score FROM github_issues g ",
	"JOIN github_repos r ON r.id = g.repo_id ",
	"LEFT JOIN support_projects p ON p.id = g.project_id ",
	"LEFT JOIN issue_scores sc ON sc.issue_id = g.id WHERE g.id = $1"
);
const MANAGERS_SQL: &str = concat!(
	"SELECT ur.user_id FROM user_role ur JOIN role r ON r.id = ur.role_id ",
	"JOIN \"user\" u ON u.id = ur.user_id WHERE NOT u.blacklisted ",
	"GROUP BY ur.user_id HAVING (bit_or(r.permissions) & $1) <> 0 ORDER BY ur.user_id"
);
macro_rules! unattended_p0 {
	() => {
		concat!(
			"g.state = 'open' AND g.gone_at IS NULL AND cardinality(g.assignee_logins) = 0 ",
			"AND EXISTS (SELECT 1 FROM issue_scores sc WHERE sc.issue_id = g.id AND sc.band = 0) ",
			"AND NOT EXISTS (SELECT 1 FROM github_issue_prs x WHERE x.issue_id = g.id ",
			"AND x.state IN ('open', 'draft'))"
		)
	};
}
const UNATTENDED_CLEAR_SQL: &str = concat!(
	"UPDATE github_issues g SET unattended_since = NULL WHERE g.unattended_since IS NOT NULL ",
	"AND NOT (",
	unattended_p0!(),
	")"
);
const UNATTENDED_START_SQL: &str = concat!(
	"UPDATE github_issues g SET unattended_since = now() WHERE g.unattended_since IS NULL AND ",
	unattended_p0!()
);
const STALE_SQL: &str = concat!(
	"SELECT g.id FROM github_issues g WHERE ",
	unattended_p0!(),
	" AND g.unattended_since <= now() - make_interval(hours => $1)"
);

#[derive(Debug, Clone)]
pub(super) struct Moved {
	pub(super) issue_id: Uuid,
	pub(super) from: Option<i16>,
	pub(super) to: i16,
	pub(super) score: f64,
	pub(super) previous_score: Option<f64>,
	pub(super) signal: Option<String>,
	pub(super) set_by: Option<i32>
}

#[derive(Debug, FromQueryResult)]
struct Facts {
	id: Uuid,
	repo: String,
	number: i32,
	title: String,
	state: String,
	project_id: Option<Uuid>,
	maintainer_ids: Option<Vec<i32>>,
	score: Option<f64>
}

#[derive(Debug, FromQueryResult)]
struct UserId {
	user_id: i32
}

#[derive(Debug, FromQueryResult)]
struct IssueId {
	id: Uuid
}

fn statement(sql: &str, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

pub(super) fn kind_of(moved: &Moved, fresh: bool, settings: &AlertSettings) -> Option<&'static str> {
	let jump = i16::try_from(settings.band_jump).unwrap_or(i16::MAX);
	match moved.from {
		Some(old) if moved.to == 0 && old != 0 => Some(ENTERED_P0),
		Some(old) if old - moved.to >= jump => Some(BAND_JUMP),
		None if fresh && moved.to == 0 => Some(ENTERED_P0),
		_ => None
	}
}

fn label(signal: &str) -> &'static str {
	match signal {
		"severity" => "Severity",
		"data_loss" => "Data loss",
		"kind" => "Type",
		"players" => "Players affected",
		"tickets_7d" => "Tickets this week",
		"trend" => "Trend",
		"incident" => "Active incident",
		"reach" => "Project reach",
		"upvotes" => "Thumbs-up on GitHub",
		"repro" => "Has a reproduction",
		"regression" => "Regression",
		"age" => "Age",
		"idle" => "Idle",
		_ => ""
	}
}

pub(super) fn biggest_rise(before: Option<&Value>, after: &Value) -> Option<String> {
	let points = |entries: Option<&Value>, signal: &str| {
		entries
			.and_then(Value::as_array)
			.into_iter()
			.flatten()
			.find(|entry| entry.get("signal").and_then(Value::as_str) == Some(signal))
			.and_then(|entry| entry.get("points"))
			.and_then(Value::as_f64)
			.unwrap_or(0.0)
	};
	after
		.as_array()?
		.iter()
		.filter_map(|entry| {
			let signal = entry.get("signal")?.as_str()?;
			let name = label(signal);
			let rise = round1(points(Some(after), signal) - points(before, signal));
			(!name.is_empty() && rise > 0.0).then(|| {
				let input = entry.get("input").and_then(Value::as_str).unwrap_or_default();
				(rise, format!("{name}: {input} (+{rise})"))
			})
		})
		.max_by(|left, right| left.0.total_cmp(&right.0))
		.map(|(_, text)| text)
}

async fn claim(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	kind: &str,
	settings: &AlertSettings
) -> Result<bool, DbErr> {
	let hours = i32::try_from(settings.repeat_hours).unwrap_or(i32::MAX);
	Ok(db
		.query_one(statement(CLAIM_SQL, vec![
			issue_id.into(),
			kind.into(),
			hours.into(),
		]))
		.await?
		.is_some())
}

async fn viewer_for(db: &impl ConnectionTrait, user_id: i32) -> Result<Option<Viewer>, DbErr> {
	let Some(user) = User::find_by_id(user_id).one(db).await? else {
		return Ok(None);
	};
	if user.blacklisted {
		return Ok(None);
	}
	let bits = union(&roles_of(db, user_id).await?);
	let projects = maintained_projects(db, user_id).await?;
	let link: Option<staff_github_links::Model> =
		StaffGithubLinks::find_by_id(user_id).one(db).await?;
	Ok(Some(Viewer::new(
		user_id,
		bits,
		projects,
		link.map(|link| (link.github_user_id, link.github_login))
	)))
}

async fn who_sees(
	state: &ApiState,
	issue_id: Option<Uuid>,
	candidates: Vec<i32>,
	skip: Option<i32>,
	manage_only: bool
) -> Result<Vec<i32>, DbErr> {
	let db = &state.database;
	let mut picked = Vec::new();
	for user_id in candidates {
		if Some(user_id) == skip || picked.contains(&user_id) || is_away(db, user_id).await? {
			continue;
		}
		let Some(viewer) = viewer_for(db, user_id).await? else {
			continue;
		};
		if viewer.bits & RECEIVES_ALERTS == 0 {
			continue;
		}
		if manage_only && !viewer.manages_settings() {
			continue;
		}
		let sees = match issue_id {
			Some(id) => visible_row(state, &viewer, id).await.is_ok(),
			None => true
		};
		if sees {
			picked.push(user_id);
		}
	}
	Ok(picked)
}

async fn managers(db: &impl ConnectionTrait) -> Result<Vec<i32>, DbErr> {
	let bits = i64::try_from(perm::MANAGE_ISSUES | perm::ADMINISTRATOR).unwrap_or(i64::MAX);
	Ok(UserId::find_by_statement(statement(MANAGERS_SQL, vec![bits.into()]))
		.all(db)
		.await?
		.into_iter()
		.map(|row| row.user_id)
		.collect())
}

async fn recipients(state: &ApiState, facts: &Facts, skip: Option<i32>) -> Result<Vec<i32>, DbErr> {
	let maintainers = facts.maintainer_ids.clone().unwrap_or_default();
	let picked = who_sees(state, Some(facts.id), maintainers, skip, false).await?;
	if !picked.is_empty() {
		return Ok(picked);
	}
	let holders = managers(&state.database).await?;
	who_sees(state, Some(facts.id), holders, skip, true).await
}

fn deliver(state: &ApiState, alert: &support_alerts::Model, user_id: i32, body: String, url: String) {
	state.support_runtime.staff_events().publish(StaffEvent {
		name: FEED_UPSERT,
		ticket_id: Uuid::nil(),
		appeal: false,
		data: json!({ "kind": "alert", "alert": view(alert) })
	});
	state
		.support_runtime
		.push()
		.notice_of(PushKind::IssueAlert, user_id, PUSH_TITLE, body, url);
}

fn push_body(kind: &str, facts: &Facts, moved: Option<&Moved>, settings: &AlertSettings) -> String {
	let reference = format!("{}#{}", facts.repo, facts.number);
	let mut text = match (kind, moved) {
		(ENTERED_P0, Some(moved)) => format!("{reference} moved into P0 (score {}).", moved.score),
		(BAND_JUMP, Some(moved)) => format!(
			"{reference} jumped from {} to {} (score {}).",
			band_name(moved.from.unwrap_or(3)).to_uppercase(),
			band_name(moved.to).to_uppercase(),
			moved.score
		),
		_ => format!(
			"{reference} has been P0 for {} h with no PR and nobody assigned.",
			settings.stale_p0_hours
		)
	};
	if let Some(signal) = moved.and_then(|moved| moved.signal.as_deref()) {
		text.push(' ');
		text.push_str(signal);
	}
	text
}

async fn send(
	state: &ApiState,
	issue_id: Uuid,
	kind: &'static str,
	moved: Option<&Moved>,
	settings: &AlertSettings
) -> Result<(), DbErr> {
	let db = &state.database;
	let Some(facts) = Facts::find_by_statement(statement(FACTS_SQL, vec![issue_id.into()]))
		.one(db)
		.await?
	else {
		return Ok(());
	};
	if facts.state != "open" {
		return Ok(());
	}
	let users = recipients(state, &facts, moved.and_then(|moved| moved.set_by)).await?;
	if users.is_empty() || !claim(db, issue_id, kind, settings).await? {
		return Ok(());
	}
	let url = format!("/issues?issue={issue_id}");
	let body = push_body(kind, &facts, moved, settings);
	let score = moved.map(|moved| moved.score).or(facts.score);
	for user_id in &users {
		let alert = raise(
			db,
			ISSUE_ALERT,
			json!({
				"user_id": user_id,
				"alert": kind,
				"issue_id": issue_id,
				"repo": facts.repo,
				"number": facts.number,
				"title": facts.title,
				"project_id": facts.project_id,
				"from": moved.and_then(|moved| moved.from).map(band_name),
				"band": moved.map_or("p0", |moved| band_name(moved.to)),
				"score": score,
				"previous_score": moved.and_then(|moved| moved.previous_score),
				"stale_hours": (kind == STALE_P0).then_some(settings.stale_p0_hours),
				"signal": moved.and_then(|moved| moved.signal.clone()),
				"url": url
			})
		)
		.await?;
		deliver(state, &alert, *user_id, body.clone(), url.clone());
	}
	write_event(
		db,
		issue_id,
		None,
		"alerted",
		json!({
			"kind": kind,
			"band": moved.map_or("p0", |moved| band_name(moved.to)),
			"score": score,
			"recipients": users.len()
		})
	)
	.await
}

pub(super) async fn band_moved(state: &ApiState, moves: Vec<(Moved, bool)>) {
	let settings = state.settings.get().issue_tracker.alerts.clone();
	for (moved, fresh) in moves {
		let Some(kind) = kind_of(&moved, fresh, &settings) else {
			continue;
		};
		if let Err(error) = send(state, moved.issue_id, kind, Some(&moved), &settings).await {
			tracing::warn!(%error, issue_id = %moved.issue_id, "couldn't send an issue alert");
		}
	}
}

pub(super) async fn stale_p0(state: &ApiState) -> Result<(), DbErr> {
	let settings = state.settings.get().issue_tracker.alerts.clone();
	let hours = i32::try_from(settings.stale_p0_hours).unwrap_or(i32::MAX);
	let db = &state.database;
	db.execute(statement(UNATTENDED_CLEAR_SQL, Vec::new())).await?;
	db.execute(statement(UNATTENDED_START_SQL, Vec::new())).await?;
	let stale = IssueId::find_by_statement(statement(STALE_SQL, vec![hours.into()]))
		.all(db)
		.await?;
	for issue in stale {
		send(state, issue.id, STALE_P0, None, &settings).await?;
	}
	Ok(())
}

pub(super) async fn scoring_changed(state: &ApiState, entered_p0: usize) -> Result<(), DbErr> {
	if entered_p0 == 0 {
		return Ok(());
	}
	let db = &state.database;
	let holders = managers(db).await?;
	let users = who_sees(state, None, holders, None, true).await?;
	let body = if entered_p0 == 1 {
		"The scoring change moved 1 issue into P0.".to_owned()
	} else {
		format!("The scoring change moved {entered_p0} issues into P0.")
	};
	let change = SupportSettingsHistory::find()
		.filter(Expr::cust_with_values(
			"starts_with(support_settings_history.key, $1)",
			[format!("{SETTINGS_KEY}.")]
		))
		.order_by_desc(support_settings_history::Column::Id)
		.one(db)
		.await?;
	let actor = change.as_ref().and_then(|change| change.actor_user_id);
	let actor_name = user_names(db, actor).await?.into_values().next();
	let settings_key = change.map(|change| change.key);
	for user_id in users {
		let lists_issues = viewer_for(db, user_id)
			.await?
			.is_some_and(|viewer| viewer.view_all || has(viewer.bits, perm::SUPPORT_DEV));
		let url = if lists_issues { "/issues?band=p0" } else { "/issues/scoring" }.to_owned();
		let alert = raise(
			db,
			ISSUE_ALERT,
			json!({
				"user_id": user_id,
				"alert": SCORING_CHANGE,
				"entered_p0": entered_p0,
				"actor_name": actor_name,
				"settings_key": settings_key,
				"url": url
			})
		)
		.await?;
		deliver(state, &alert, user_id, body.clone(), url);
	}
	Ok(())
}
