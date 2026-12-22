use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportIncidentStatus,
	support_incidents,
	support_settings_history
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	settings::merge,
	support::{
		SupportError,
		SupportResult,
		agent::fanout,
		history::{self, Change, INCIDENT_OVERFLOW_KEY, ReasonQuery},
		settings::{SupportAgentSettings, SupportSettings},
		staff::{
			access::{ManageGate, StaffGate},
			views::user_names
		}
	}
};

const PAGE: u64 = 50;
const MODE_MAPS: &[&str] = &["category_modes", "project_modes"];
const OVERFLOW_HOURS: i64 = 24;

type SettingsReadGate = StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;
type AdminGate = StaffGate<{ perm::ADMINISTRATOR }>;

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAgentSettings")
		.summary("The support agent's settings")
		.description(
			"Modes per category and project, the kill switch, caps, budgets, pacing, \
			 the link allowlist and shared hosts, keyword and pattern lists, screening \
			 and the key pool. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	_staff: SettingsReadGate
) -> Json<SupportAgentSettings> {
	Json(state.settings.get().support_agent.clone())
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportAgentSettings")
		.summary("Change the support agent's settings")
		.description(
			"Takes a JSON merge patch of the agent settings and returns the settings \
			 now in force. A `null` entry in `category_modes` or `project_modes` \
			 removes that override. Every changed key writes a settings history row. \
			 Caps, budgets, pacing and the kill switch need `MANAGE_SUPPORT`. The link \
			 allowlist, shared hosts, keyword and pattern lists, screening, `key_pool`, \
			 `overflow`, and any change that turns on `send` for a scope need \
			 `ADMINISTRATOR`. `reason` (at most 500 characters) is stored on every \
			 history row the change writes."
		)
		.tag("support")
}

fn apply(value: &mut Value, patch: Value) {
	let Some(section) = value.get_mut("support_agent") else {
		return;
	};
	merge(section, patch);
	for map in MODE_MAPS {
		if let Some(Value::Object(entries)) = section.get_mut(*map) {
			entries.retain(|_, mode| !mode.is_null());
		}
	}
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Query(query): Query<ReasonQuery>,
	Json(patch): Json<Value>
) -> SupportResult<Json<SupportAgentSettings>> {
	if !patch.is_object() {
		return Err(SupportError::invalid("Send the changes as a JSON object"));
	}
	let reason = query.cleaned()?;
	let admin = staff.holds(perm::ADMINISTRATOR);
	let (before, after) = state.settings.update_with(
		|value| apply(value, patch),
		|before, after| {
			let safety = history::changes(before, after)
				.iter()
				.any(Change::needs_admin);
			let send = before
				.support_agent
				.turns_on_send(&after.support_agent, &after.support.categories);
			if !admin && (safety || send) {
				return Err(SupportError::Forbidden(
					"Only administrators can change the agent's safety settings or turn \
					 on send"
				));
			}
			Ok(())
		}
	)?;
	tracing::info!(by = staff.user.id, "Changed the support agent settings");
	history::record_or_log(
		&state,
		&before,
		&after,
		Some(staff.user.id),
		history::with_reason(json!({ "via": "panel" }), reason)
	)
	.await;
	fanout::after_settings_change(&state, &before, &after, Some(staff.user.id)).await;
	Ok(Json(after.support_agent.clone()))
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
	op.id("getSupportSettingsHistory")
		.summary("Who changed which support setting")
		.description(
			"Newest first, 50 at a time; pass `next_cursor` back as `cursor` for more. \
			 `key` filters to that key and the keys under it, so \
			 `support_agent.screening` also lists \
			 `support_agent.screening.cutoff_days`. Rows the backend wrote itself have \
			 no actor and give the reason in `data`. Requires `VIEW_SUPPORT` or \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn history(
	State(state): State<ApiState>,
	_staff: SettingsReadGate,
	Query(query): Query<HistoryQuery>
) -> SupportResult<Json<HistoryPage>> {
	let db = &state.database;
	let mut select = SupportSettingsHistory::find()
		.order_by_desc(support_settings_history::Column::Id)
		.limit(PAGE + 1);
	if let Some(key) = query
		.key
		.as_deref()
		.map(str::trim)
		.filter(|key| !key.is_empty())
	{
		select = select.filter(Expr::cust_with_values(
			"(support_settings_history.key = $1 OR \
			 starts_with(support_settings_history.key, $2))",
			[key.to_owned(), format!("{key}.")]
		));
	}
	if let Some(cursor) = query.cursor {
		select = select.filter(support_settings_history::Column::Id.lt(cursor));
	}
	let mut rows = select.all(db).await?;
	let more = rows.len() > PAGE as usize;
	rows.truncate(PAGE as usize);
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

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IncidentPath {
	id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct OverflowConfirmed {
	incident_id: Uuid,
	overflow_until: DateTime<FixedOffset>
}

pub(super) fn overflow_doc(op: TransformOperation) -> TransformOperation {
	op.id("confirmSupportIncidentOverflow")
		.summary("Keep incident overflow on for another day")
		.description(
			"Lets turns on this incident's tickets keep using the overflow organization \
			 for 24 hours from now, and writes a settings history row with `reason` (at \
			 most 500 characters, `reconfirm` when it's left out). `409 not_active` \
			 when the incident isn't active. Requires `ADMINISTRATOR`."
		)
		.tag("support")
}

pub(super) async fn confirm_overflow(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate,
	Path(path): Path<IncidentPath>,
	Query(query): Query<ReasonQuery>
) -> SupportResult<Json<OverflowConfirmed>> {
	let reason = query.cleaned()?.unwrap_or_else(|| "reconfirm".to_owned());
	let txn = state.database.begin().await?;
	let incident = SupportIncidents::find_by_id(path.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if incident.status != SupportIncidentStatus::Active {
		return Err(SupportError::conflict(
			"not_active",
			"Overflow only applies to an active incident"
		));
	}
	let until = (Utc::now() + TimeDelta::hours(OVERFLOW_HOURS)).fixed_offset();
	let before = incident.overflow_until;
	let mut active: support_incidents::ActiveModel = incident.into();
	active.overflow_until = Set(Some(until));
	active.update(&txn).await?;
	let change = Change {
		key: INCIDENT_OVERFLOW_KEY.to_owned(),
		before: Some(json!({ "incident_id": path.id, "until": before })),
		after: Some(json!({ "incident_id": path.id, "until": until }))
	};
	history::record(
		&txn,
		&[change],
		Some(staff.user.id),
		&json!({ "via": "panel", "reason": reason, "incident_id": path.id })
	)
	.await?;
	txn.commit().await?;
	Ok(Json(OverflowConfirmed {
		incident_id: path.id,
		overflow_until: until
	}))
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitQueue {
	max_per_contact: u32
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitEscalation {
	next_after_hours: u32
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Waits {
	queue: WaitQueue,
	escalation: WaitEscalation,
	escalation_overdue_secs: u64,
	cover_hours_utc: [u8; 2]
}

impl Waits {
	fn of(support: &SupportSettings) -> Self {
		Self {
			queue: WaitQueue {
				max_per_contact: support.queue.max_per_contact
			},
			escalation: WaitEscalation {
				next_after_hours: support.escalation.next_after_hours
			},
			escalation_overdue_secs: support.escalation_overdue_secs,
			cover_hours_utc: support.cover_hours_utc
		}
	}
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitsPatch {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	queue: Option<WaitQueue>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	escalation: Option<WaitEscalation>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	escalation_overdue_secs: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	cover_hours_utc: Option<[u8; 2]>
}

pub(super) fn waits_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportWaitSettings")
		.summary("The support wait and queue settings")
		.description(
			"`support.queue.max_per_contact`, `support.escalation.next_after_hours`, \
			 `support.escalation_overdue_secs` and `support.cover_hours_utc`, in the \
			 same shape as under `support` in the server settings. Requires \
			 `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn waits(
	State(state): State<ApiState>,
	_staff: SettingsReadGate
) -> Json<Waits> {
	Json(Waits::of(&state.settings.get().support))
}

pub(super) fn patch_waits_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportWaitSettings")
		.summary("Change the support wait and queue settings")
		.description(
			"Takes any of `queue.max_per_contact`, `escalation.next_after_hours`, \
			 `escalation_overdue_secs` and `cover_hours_utc`; any other field is \
			 refused. Returns the settings now in force. Every changed key writes a \
			 settings history row, with `reason` (at most 500 characters) when given. \
			 Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn patch_waits(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Query(query): Query<ReasonQuery>,
	Json(patch): Json<WaitsPatch>
) -> SupportResult<Json<Waits>> {
	let reason = query.cleaned()?;
	let patch = serde_json::to_value(&patch)
		.map_err(|error| SupportError::internal(error.to_string()))?;
	let (before, after) = state.settings.update_with(
		|value| {
			if let Some(section) = value.get_mut("support") {
				merge(section, patch);
			}
		},
		|_, _| Ok::<_, SupportError>(())
	)?;
	tracing::info!(by = staff.user.id, "Changed the support wait settings");
	history::record_or_log(
		&state,
		&before,
		&after,
		Some(staff.user.id),
		history::with_reason(json!({ "via": "panel" }), reason)
	)
	.await;
	Ok(Json(Waits::of(&after.support)))
}
