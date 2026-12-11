use std::collections::BTreeSet;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	response::{IntoResponse, Redirect, Response}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{prelude::*, staff_github_links, support_settings_history};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Statement,
	Value as SqlValue,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
	access::{self, Viewer, WRITE_ANY},
	alerts::{self, Moved},
	rescore::{effective_band, rescore},
	routes::{IssueDetail, IssuePath, ReadGate, detail_of, visible_row},
	score::{DATA_LOSS_KINDS, SEVERITIES, band_from_name, band_name},
	settings::{IssueTrackerSettings, SETTINGS_KEY, edit_versioned},
	settings_changed,
	store::write_event,
	webhook
};
use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		history::{self, ReasonQuery},
		staff::{access::StaffGate, views::user_names}
	}
};

type WriteGate = StaffGate<WRITE_ANY>;
type SettingsGate = StaffGate<{ perm::MANAGE_ISSUES }>;

const MAX_NOTE_CHARS: usize = 500;
const HISTORY_PAGE: u64 = 50;
const UNKNOWN: &str = "unknown";

pub(super) enum Edit {
	Severity {
		severity: String,
		data_loss_kinds: Vec<String>,
		note: Option<String>
	},
	ClearSeverity,
	Pin {
		note: Option<String>
	},
	Unpin,
	Priority {
		band: i16,
		note: Option<String>
	},
	ClearPriority,
	Repro(bool),
	ClearRepro,
	Regression(bool),
	ClearRegression
}

fn note_of(raw: Option<String>) -> SupportResult<Option<String>> {
	let note = raw
		.map(|note| note.trim().to_owned())
		.filter(|note| !note.is_empty());
	if note
		.as_deref()
		.is_some_and(|note| note.chars().count() > MAX_NOTE_CHARS)
	{
		return Err(SupportError::invalid(format!(
			"Keep the note to {MAX_NOTE_CHARS} characters"
		)));
	}
	Ok(note)
}

impl Edit {
	pub(super) fn severity(
		severity: &str,
		kinds: &[String],
		note: Option<String>
	) -> SupportResult<Self> {
		let severity = severity.trim();
		if !SEVERITIES.contains(&severity) || severity == UNKNOWN {
			return Err(SupportError::invalid(
				"severity takes game_breaking, experience_breaking or minor. Clear the \
				 override to go back to the guess."
			));
		}
		let mut unique = BTreeSet::new();
		for kind in kinds {
			let kind = kind.trim();
			if !DATA_LOSS_KINDS.contains(&kind) {
				return Err(SupportError::invalid(format!(
					"data_loss_kinds takes {}",
					DATA_LOSS_KINDS.join(", ")
				)));
			}
			unique.insert(kind.to_owned());
		}
		Ok(Self::Severity {
			severity: severity.to_owned(),
			data_loss_kinds: DATA_LOSS_KINDS
				.iter()
				.filter(|kind| unique.contains(**kind))
				.map(|kind| (*kind).to_owned())
				.collect(),
			note: note_of(note)?
		})
	}

	pub(super) fn pin(note: Option<String>) -> SupportResult<Self> {
		Ok(Self::Pin {
			note: note_of(note)?
		})
	}

	pub(super) fn priority(band: &str, note: Option<String>) -> SupportResult<Self> {
		let band = band_from_name(band.trim())
			.ok_or_else(|| SupportError::invalid("band takes p0, p1, p2 or p3"))?;
		Ok(Self::Priority {
			band,
			note: note_of(note)?
		})
	}

	fn kind(&self) -> &'static str {
		match self {
			Self::Severity { .. } => "severity_override",
			Self::ClearSeverity => "severity_cleared",
			Self::Pin { .. } => "pinned",
			Self::Unpin => "unpinned",
			Self::Priority { .. } => "priority_set",
			Self::ClearPriority => "priority_cleared",
			Self::Repro(_) => "repro_override",
			Self::ClearRepro => "repro_cleared",
			Self::Regression(_) => "regression_override",
			Self::ClearRegression => "regression_cleared"
		}
	}

	fn columns(&self) -> &'static [&'static str] {
		match self {
			Self::Severity { .. } | Self::ClearSeverity => &[
				"severity",
				"data_loss_kinds",
				"severity_note",
				"severity_by",
				"severity_at"
			],
			Self::Pin { .. } | Self::Unpin => &["pinned_at", "pinned_by", "pin_note"],
			Self::Priority { .. } | Self::ClearPriority => &[
				"manual_band",
				"manual_band_note",
				"manual_band_by",
				"manual_band_at"
			],
			Self::Repro(_) | Self::ClearRepro =>
				&["has_repro", "has_repro_by", "has_repro_at"],
			Self::Regression(_) | Self::ClearRegression =>
				&["regression", "regression_by", "regression_at"],
		}
	}

	fn set_values(
		&self,
		user_id: i32,
		now: DateTime<FixedOffset>
	) -> Option<Vec<SqlValue>> {
		Some(match self {
			Self::Severity {
				severity,
				data_loss_kinds,
				note
			} => vec![
				severity.clone().into(),
				data_loss_kinds.clone().into(),
				note.clone().into(),
				user_id.into(),
				now.into(),
			],
			Self::Pin { note } => vec![now.into(), user_id.into(), note.clone().into()],
			Self::Priority { band, note } => vec![
				(*band).into(),
				note.clone().into(),
				user_id.into(),
				now.into(),
			],
			Self::Repro(value) | Self::Regression(value) => {
				vec![(*value).into(), user_id.into(), now.into()]
			}
			_ => return None
		})
	}

	fn data(&self) -> Value {
		match self {
			Self::Severity {
				severity,
				data_loss_kinds,
				note
			} => json!({
				"severity": severity,
				"data_loss_kinds": data_loss_kinds,
				"note": note
			}),
			Self::Pin { note } => json!({ "note": note }),
			Self::Priority { band, note } => json!({
				"band": band_name(*band),
				"note": note
			}),
			Self::Repro(value) => json!({ "has_repro": value }),
			Self::Regression(value) => json!({ "regression": value }),
			_ => json!({})
		}
	}

	fn statement(&self, issue_id: Uuid, user_id: i32) -> Statement {
		let columns = self.columns();
		match self.set_values(user_id, Utc::now().fixed_offset()) {
			Some(values) => {
				let names = columns.join(", ");
				let slots: Vec<String> = (0..columns.len())
					.map(|index| format!("${}", index + 2))
					.collect();
				let updates: Vec<String> = columns
					.iter()
					.map(|column| format!("{column} = EXCLUDED.{column}"))
					.collect();
				let sql = format!(
					"INSERT INTO issue_overrides (issue_id, {names}, updated_at) VALUES \
					 ($1, {}, now()) ON CONFLICT (issue_id) DO UPDATE SET {}, \
					 updated_at = now()",
					slots.join(", "),
					updates.join(", ")
				);
				let mut all: Vec<SqlValue> = vec![issue_id.into()];
				all.extend(values);
				Statement::from_sql_and_values(DbBackend::Postgres, sql, all)
			}
			None => {
				let nulls: Vec<String> = columns
					.iter()
					.map(|column| format!("{column} = NULL"))
					.collect();
				let sql = format!(
					"UPDATE issue_overrides SET {}, updated_at = now() WHERE issue_id = \
					 $1 AND {} IS NOT NULL",
					nulls.join(", "),
					columns[0]
				);
				Statement::from_sql_and_values(
					DbBackend::Postgres,
					sql,
					[issue_id.into()]
				)
			}
		}
	}
}

async fn set_band(
	db: &impl ConnectionTrait,
	issue_id: Uuid,
	manual: Option<i16>,
	user_id: i32
) -> SupportResult<Option<Moved>> {
	let Some(scores) = IssueScores::find_by_id(issue_id).one(db).await? else {
		return Ok(None);
	};
	let band = effective_band(manual, scores.computed_band);
	if band == scores.band {
		return Ok(None);
	}
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"UPDATE issue_scores SET band = $2 WHERE issue_id = $1",
		[issue_id.into(), band.into()]
	))
	.await?;
	write_event(
		db,
		issue_id,
		None,
		"band_changed",
		json!({
			"from": band_name(scores.band),
			"to": band_name(band),
			"score": scores.score
		})
	)
	.await?;
	Ok(Some(Moved {
		issue_id,
		from: Some(scores.band),
		to: band,
		score: scores.score,
		previous_score: None,
		signal: manual.map(|_| "Priority set by hand".to_owned()),
		set_by: Some(user_id)
	}))
}

pub(super) async fn apply(
	state: &ApiState,
	viewer: &Viewer,
	issue_id: Uuid,
	edit: Edit
) -> SupportResult<IssueDetail> {
	let row = visible_row(state, viewer, issue_id).await?;
	if !viewer.can_manage(row.project_id) {
		return Err(SupportError::Forbidden(
			"Only maintainers of this issue's project or MANAGE_ISSUES holders can \
			 change it"
		));
	}
	let db = &state.database;
	let changed = db
		.execute(edit.statement(issue_id, viewer.user_id))
		.await?
		.rows_affected()
		> 0;
	if changed {
		write_event(db, issue_id, Some(viewer.user_id), edit.kind(), edit.data()).await?;
		let moved = match &edit {
			Edit::Priority { band, .. } =>
				set_band(db, issue_id, Some(*band), viewer.user_id).await?,
			Edit::ClearPriority => set_band(db, issue_id, None, viewer.user_id).await?,
			_ => None
		};
		if let Some(moved) = moved {
			alerts::band_moved(state, vec![(moved, false)]).await;
		}
		if let Err(error) = rescore(state, &[issue_id]).await {
			tracing::warn!(%error, %issue_id, "couldn't rescore an issue after an edit");
			state.support_runtime.tracker().mark_dirty([issue_id]);
		}
		tracing::info!(by = viewer.user_id, %issue_id, kind = edit.kind(), "Changed an issue");
	}
	detail_of(state, viewer, issue_id).await
}

async fn edit_by_gate(
	state: &ApiState,
	staff: &StaffGate<WRITE_ANY>,
	issue_id: Uuid,
	edit: Edit
) -> SupportResult<Json<IssueDetail>> {
	let viewer = Viewer::of(&state.database, &staff.0).await?;
	Ok(Json(apply(state, &viewer, issue_id, edit).await?))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SeverityBody {
	severity: String,
	#[serde(default)]
	data_loss_kinds: Vec<String>,
	note: Option<String>
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(super) struct PinBody {
	note: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PriorityBody {
	band: String,
	note: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ReproBody {
	has_repro: bool
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RegressionBody {
	regression: bool
}

fn write_doc<'t>(
	op: TransformOperation<'t>,
	id: &'static str,
	summary: &'static str,
	does: &'static str
) -> TransformOperation<'t> {
	op.id(id).summary(summary).description(does).tag("issues")
}

pub(super) fn set_severity_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"setIssueSeverity",
		"Override an issue's severity and data loss",
		concat!(
			"`severity` is `game_breaking`, `experience_breaking` or `minor`; to go \
			 back to the guess, clear the override instead. ",
			"`data_loss_kinds` takes `worlds`, `purchases` and `configs`. `note` is at \
			 most ",
			"500 characters. Needs `MANAGE_ISSUES`, or `SUPPORT_DEV` as a maintainer of \
			 the ",
			"issue's project."
		)
	)
}

pub(super) async fn set_severity(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<SeverityBody>
) -> SupportResult<Json<IssueDetail>> {
	let edit = Edit::severity(&body.severity, &body.data_loss_kinds, body.note)?;
	edit_by_gate(&state, &gate, path.id, edit).await
}

pub(super) fn clear_severity_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"clearIssueSeverity",
		"Clear a severity override",
		"Falls back to the AI guess, or `unknown`. Same rights as setting it."
	)
}

pub(super) async fn clear_severity(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<IssueDetail>> {
	edit_by_gate(&state, &gate, path.id, Edit::ClearSeverity).await
}

pub(super) fn pin_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"pinIssue",
		"Pin an issue to the top",
		"Pinned issues sort first in the score sort. `note` is optional, at most 500 \
		 characters. Same rights as a severity override."
	)
}

pub(super) async fn pin(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>,
	body: Option<Json<PinBody>>
) -> SupportResult<Json<IssueDetail>> {
	let body = body.map(|Json(body)| body).unwrap_or_default();
	edit_by_gate(&state, &gate, path.id, Edit::pin(body.note)?).await
}

pub(super) fn unpin_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"unpinIssue",
		"Unpin an issue",
		"Same rights as pinning it."
	)
}

pub(super) async fn unpin(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<IssueDetail>> {
	edit_by_gate(&state, &gate, path.id, Edit::Unpin).await
}

pub(super) fn set_priority_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"setIssuePriority",
		"Set an issue's priority by hand",
		"`band` is `p0` to `p3` and replaces the computed band until cleared. `note` is \
		 optional, at most 500 characters. Same rights as a severity override."
	)
}

pub(super) async fn set_priority(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<PriorityBody>
) -> SupportResult<Json<IssueDetail>> {
	let edit = Edit::priority(&body.band, body.note)?;
	edit_by_gate(&state, &gate, path.id, edit).await
}

pub(super) fn clear_priority_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"clearIssuePriority",
		"Go back to the computed priority",
		"Same rights as setting it."
	)
}

pub(super) async fn clear_priority(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<IssueDetail>> {
	edit_by_gate(&state, &gate, path.id, Edit::ClearPriority).await
}

pub(super) fn set_repro_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"setIssueRepro",
		"Say whether an issue has a reproduction",
		"Overrides the label and form answer. Same rights as a severity override."
	)
}

pub(super) async fn set_repro(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<ReproBody>
) -> SupportResult<Json<IssueDetail>> {
	edit_by_gate(&state, &gate, path.id, Edit::Repro(body.has_repro)).await
}

pub(super) fn clear_repro_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"clearIssueRepro",
		"Clear the repro override",
		"Same rights as setting it."
	)
}

pub(super) async fn clear_repro(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<IssueDetail>> {
	edit_by_gate(&state, &gate, path.id, Edit::ClearRepro).await
}

pub(super) fn set_regression_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"setIssueRegression",
		"Say whether an issue is a regression",
		"Overrides the label and the support signal. Same rights as a severity override."
	)
}

pub(super) async fn set_regression(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>,
	Json(body): Json<RegressionBody>
) -> SupportResult<Json<IssueDetail>> {
	edit_by_gate(&state, &gate, path.id, Edit::Regression(body.regression)).await
}

pub(super) fn clear_regression_doc(op: TransformOperation) -> TransformOperation {
	write_doc(
		op,
		"clearIssueRegression",
		"Clear the regression override",
		"Same rights as setting it."
	)
}

pub(super) async fn clear_regression(
	State(state): State<ApiState>,
	gate: WriteGate,
	Path(path): Path<IssuePath>
) -> SupportResult<Json<IssueDetail>> {
	edit_by_gate(&state, &gate, path.id, Edit::ClearRegression).await
}

pub(super) fn get_settings_doc(op: TransformOperation) -> TransformOperation {
	op.id("getIssueSettings")
		.summary("The tracker's scoring and sync settings")
		.description(
			"Weights, bands, label map, regression window, project reach, AI and sync \
			 settings. `version` goes up on every change. Needs `MANAGE_ISSUES`."
		)
		.tag("issues")
}

pub(super) async fn get_settings(
	State(state): State<ApiState>,
	_gate: SettingsGate
) -> Json<IssueTrackerSettings> {
	Json(state.settings.get().issue_tracker.clone())
}

pub(super) fn put_settings_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateIssueSettings")
		.summary("Replace the tracker's settings")
		.description(
			"Send the whole settings object; anything left out goes back to its \
			 default. If the body has `version` and it isn't the current one, the \
			 answer is `409 stale_settings`. The new version is one higher. Every \
			 changed key writes a settings history row with `reason` (at most 500 \
			 characters), and every open issue is rescored. Needs `MANAGE_ISSUES`."
		)
		.tag("issues")
}

pub(super) async fn put_settings(
	State(state): State<ApiState>,
	StaffGate(staff): SettingsGate,
	Query(query): Query<ReasonQuery>,
	Json(body): Json<Value>
) -> SupportResult<Json<IssueTrackerSettings>> {
	let Value::Object(mut body) = body else {
		return Err(SupportError::invalid("Send the settings as a JSON object"));
	};
	let reason = query.cleaned()?;
	let expected = match body.remove("version") {
		None | Some(Value::Null) => None,
		Some(version) => Some(
			version
				.as_u64()
				.and_then(|version| u32::try_from(version).ok())
				.ok_or_else(|| SupportError::invalid("version must be a whole number"))?
		)
	};
	let (before, after) = state.settings.update_with(
		|value| {
			edit_versioned(value, true, |value| {
				if let Some(section) = value.get_mut(SETTINGS_KEY) {
					*section = Value::Object(body);
				}
			});
		},
		|before, _| match expected {
			Some(version) if version != before.issue_tracker.version =>
				Err(SupportError::conflict(
					"stale_settings",
					"Someone else changed the settings. Reload and try again."
				)),
			_ => Ok(())
		}
	)?;
	tracing::info!(
		by = staff.user.id,
		version = after.issue_tracker.version,
		"Changed the issue tracker settings"
	);
	history::record_or_log(
		&state,
		&before,
		&after,
		Some(staff.user.id),
		history::with_reason(json!({ "via": "panel" }), reason)
	)
	.await;
	settings_changed(&state, &before, &after);
	Ok(Json(after.issue_tracker.clone()))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct HistoryQuery {
	key: Option<String>,
	cursor: Option<i64>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct HistoryItem {
	id: i64,
	key: String,
	before: Option<Value>,
	after: Option<Value>,
	actor_user_id: Option<i32>,
	actor_name: Option<String>,
	data: Option<Value>,
	created_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct HistoryPage {
	items: Vec<HistoryItem>,
	next_cursor: Option<i64>
}

pub(super) fn history_doc(op: TransformOperation) -> TransformOperation {
	op.id("listIssueSettingsHistory")
		.summary("Who changed which tracker setting")
		.description(
			"Only `issue_tracker.*` keys, newest first, 50 at a time; pass \
			 `next_cursor` back as `cursor`. `key` narrows to that key and the keys \
			 under it. Needs `MANAGE_ISSUES`."
		)
		.tag("issues")
}

pub(super) async fn history(
	State(state): State<ApiState>,
	_gate: SettingsGate,
	Query(query): Query<HistoryQuery>
) -> SupportResult<Json<HistoryPage>> {
	let db = &state.database;
	let key = query
		.key
		.as_deref()
		.map(str::trim)
		.filter(|key| !key.is_empty())
		.unwrap_or(SETTINGS_KEY);
	if key != SETTINGS_KEY && !key.starts_with("issue_tracker.") {
		return Err(SupportError::invalid("key must start with issue_tracker."));
	}
	let mut select = SupportSettingsHistory::find()
		.filter(Expr::cust_with_values(
			"(support_settings_history.key = $1 OR \
			 starts_with(support_settings_history.key, $2))",
			[key.to_owned(), format!("{key}.")]
		))
		.order_by_desc(support_settings_history::Column::Id)
		.limit(HISTORY_PAGE + 1);
	if let Some(cursor) = query.cursor {
		select = select.filter(support_settings_history::Column::Id.lt(cursor));
	}
	let mut rows = select.all(db).await?;
	let page = usize::try_from(HISTORY_PAGE).unwrap_or(usize::MAX);
	let more = rows.len() > page;
	rows.truncate(page);
	let names = user_names(db, rows.iter().filter_map(|row| row.actor_user_id)).await?;
	let next_cursor = more.then(|| rows.last().map(|row| row.id)).flatten();
	Ok(Json(HistoryPage {
		items: rows
			.into_iter()
			.map(|row| HistoryItem {
				id: row.id,
				actor_name: row.actor_user_id.and_then(|id| names.get(&id)).cloned(),
				key: row.key,
				before: row.before,
				after: row.after,
				actor_user_id: row.actor_user_id,
				data: row.data,
				created_at: row.created_at
			})
			.collect(),
		next_cursor
	}))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GithubLink {
	linked: bool,
	login: Option<String>,
	linked_at: Option<DateTime<FixedOffset>>,
	linking_available: bool,
	app_suspended: bool
}

pub(super) fn my_github_doc(op: TransformOperation) -> TransformOperation {
	op.id("getMyGithubLink")
		.summary("Whether the caller's GitHub account is linked")
		.description(
			"A linked account lets the caller see private repos they have access to on \
			 GitHub. `linking_available` is false when the backend has no GitHub \
			 sign-in set up. `app_suspended` is true while the GitHub App is suspended, \
			 so issue data may be stale."
		)
		.tag("issues")
}

pub(super) async fn my_github(
	State(state): State<ApiState>,
	gate: ReadGate
) -> SupportResult<Json<GithubLink>> {
	let db = &state.database;
	let link = StaffGithubLinks::find_by_id(gate.0.user.id).one(db).await?;
	Ok(Json(GithubLink {
		linked: link.is_some(),
		login: link.as_ref().map(|link| link.github_login.clone()),
		linked_at: link.map(|link| link.linked_at),
		linking_available: state
			.support_runtime
			.tracker()
			.github()
			.linking_configured(),
		app_suspended: webhook::suspended(db).await?
	}))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LinkStart {
	url: String
}

fn callback_url(state: &ApiState) -> String {
	format!(
		"{}/v1/admin/issues/github/callback",
		state.support_runtime.public_url().trim_end_matches('/')
	)
}

pub(super) fn start_link_doc(op: TransformOperation) -> TransformOperation {
	op.id("startGithubLink")
		.summary("Start linking a GitHub account")
		.description(
			"Returns the GitHub sign-in `url` to open in the browser. The link is good \
			 for 10 minutes. GitHub sends the browser back to the panel's `/issues` \
			 page with `github=linked`, `failed`, `expired` or `taken`. 503 when GitHub \
			 sign-in isn't set up."
		)
		.tag("issues")
}

pub(super) async fn start_link(
	State(state): State<ApiState>,
	gate: ReadGate
) -> SupportResult<Json<LinkStart>> {
	let runtime = state.support_runtime.tracker();
	let token = Uuid::new_v4().simple().to_string();
	let url = runtime
		.github()
		.authorize_url(&token, &callback_url(&state))
		.ok_or(SupportError::Unavailable)?;
	runtime.remember_link(token, gate.0.user.id).await;
	Ok(Json(LinkStart { url }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CallbackQuery {
	code: Option<String>,
	state: Option<String>
}

pub(super) fn finish_link_doc(op: TransformOperation) -> TransformOperation {
	op.id("finishGithubLink")
		.summary("GitHub's sign-in callback")
		.description(
			"GitHub sends the browser here. Saves the GitHub ID and login, never the \
			 user token, then redirects to the panel's `/issues` page."
		)
		.tag("issues")
}

fn panel_redirect(state: &ApiState, outcome: &str) -> Response {
	match state
		.dashboard_origins
		.first()
		.and_then(|origin| origin.to_str().ok())
	{
		Some(origin) => Redirect::to(&format!(
			"{}/issues?github={outcome}",
			origin.trim_end_matches('/')
		))
		.into_response(),
		None => format!("GitHub link: {outcome}. You can close this tab.").into_response()
	}
}

const LINK_SQL: &str = concat!(
	"INSERT INTO staff_github_links (user_id, github_user_id, github_login, linked_at, ",
	"last_checked_at) VALUES ($1, $2, $3, now(), now()) ON CONFLICT (user_id) DO UPDATE ",
	"SET github_user_id = EXCLUDED.github_user_id, github_login = \
	 EXCLUDED.github_login, ",
	"linked_at = now(), last_checked_at = now()"
);

async fn finish(state: &ApiState, query: CallbackQuery) -> &'static str {
	let runtime = state.support_runtime.tracker();
	let Some(user_id) = (match query.state.as_deref() {
		Some(token) => runtime.take_link(token).await,
		None => None
	}) else {
		return "expired";
	};
	let Some(code) = query.code.filter(|code| !code.is_empty()) else {
		return "failed";
	};
	let user = match runtime
		.github()
		.user_for_code(&code, &callback_url(state))
		.await
	{
		Ok(user) => user,
		Err(error) => {
			tracing::warn!(%error, user_id, "couldn't finish a GitHub link");
			return "failed";
		}
	};
	let db = &state.database;
	let taken = StaffGithubLinks::find()
		.filter(staff_github_links::Column::GithubUserId.eq(user.id))
		.filter(staff_github_links::Column::UserId.ne(user_id))
		.one(db)
		.await;
	match taken {
		Ok(Some(_)) => return "taken",
		Ok(None) => {}
		Err(error) => {
			tracing::warn!(%error, user_id, "couldn't check a GitHub link");
			return "failed";
		}
	}
	let saved = db
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			LINK_SQL,
			[user_id.into(), user.id.into(), user.login.clone().into()]
		))
		.await;
	match saved {
		Ok(_) => {
			tracing::info!(user_id, login = user.login, "Linked a GitHub account");
			"linked"
		}
		Err(error) => {
			tracing::warn!(%error, user_id, "couldn't save a GitHub link");
			"taken"
		}
	}
}

pub(super) async fn finish_link(
	State(state): State<ApiState>,
	Query(query): Query<CallbackQuery>
) -> Response {
	let outcome = finish(&state, query).await;
	panel_redirect(&state, outcome)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Unlinked {
	unlinked: bool
}

pub(super) fn unlink_github_doc(op: TransformOperation) -> TransformOperation {
	op.id("unlinkMyGithub")
		.summary("Unlink the caller's GitHub account")
		.description(
			"Private repos outside the caller's own projects stop showing right away. \
			 `unlinked` is false when nothing was linked."
		)
		.tag("issues")
}

pub(super) async fn unlink_github(
	State(state): State<ApiState>,
	gate: ReadGate
) -> SupportResult<Json<Unlinked>> {
	let unlinked = access::unlink(&state.database, gate.0.user.id).await?;
	if unlinked {
		tracing::info!(user_id = gate.0.user.id, "Unlinked a GitHub account");
	}
	Ok(Json(Unlinked { unlinked }))
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::Edit;

	#[test]
	fn edits_validate_and_order_their_values() {
		assert!(Edit::severity("awful", &[], None).is_err());
		assert!(Edit::severity("minor", &["photos".to_owned()], None).is_err());
		assert!(Edit::severity("minor", &[], Some("x".repeat(501))).is_err());
		assert!(Edit::priority("p7", None).is_err());
		let Ok(Edit::Severity {
			data_loss_kinds,
			note,
			..
		}) = Edit::severity(
			"game_breaking",
			&[
				"configs".to_owned(),
				"worlds".to_owned(),
				"configs".to_owned()
			],
			Some("  ".to_owned())
		)
		else {
			panic!("a valid severity was refused");
		};
		assert_eq!(data_loss_kinds, vec![
			"worlds".to_owned(),
			"configs".to_owned()
		]);
		assert_eq!(note, None);
	}

	#[test]
	fn clears_only_touch_rows_that_were_set() {
		let clear = Edit::ClearPriority.statement(Uuid::nil(), 1);
		assert!(
			clear
				.sql
				.starts_with("UPDATE issue_overrides SET manual_band = NULL")
		);
		assert!(clear.sql.ends_with("manual_band IS NOT NULL"));
		let Ok(set) = Edit::priority("p1", None) else {
			panic!("a valid band was refused");
		};
		let set = set.statement(Uuid::nil(), 1);
		assert!(set.sql.contains(
			"ON CONFLICT (issue_id) DO UPDATE SET manual_band = EXCLUDED.manual_band"
		));
		assert_eq!(set.values.map(|values| values.0.len()), Some(5));
	}
}
