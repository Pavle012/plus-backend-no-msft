use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use entities::{prelude::*, support_settings_history};
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, DbErr, EntityTrait, Set};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::api::{
	ApiState,
	mcp::audit,
	settings::{Settings, SettingsError},
	support::SupportResult
};

const SECTIONS: &[&str] =
	&["support", "support_agent", "support_kb", "admin", "issue_tracker"];
const UNTRACKED: &[&str] = &["issue_tracker.version"];
const MAX_REASON_CHARS: usize = 500;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(in crate::api) struct ReasonQuery {
	reason: Option<String>
}

impl ReasonQuery {
	pub(in crate::api) fn cleaned(&self) -> Result<Option<String>, SettingsError> {
		clean_reason(self.reason.as_deref())
	}
}

fn clean_reason(raw: Option<&str>) -> Result<Option<String>, SettingsError> {
	let Some(reason) = raw.map(str::trim).filter(|reason| !reason.is_empty()) else {
		return Ok(None);
	};
	if reason.chars().count() > MAX_REASON_CHARS {
		return Err(SettingsError::Invalid(format!(
			"reason takes at most {MAX_REASON_CHARS} characters"
		)));
	}
	Ok(Some(reason.to_owned()))
}

pub(in crate::api) fn with_reason(mut data: Value, reason: Option<String>) -> Value {
	if let (Value::Object(fields), Some(reason)) = (&mut data, reason) {
		fields.insert("reason".to_owned(), Value::String(reason));
	}
	data
}

const SAFETY_KEYS: &[&str] = &[
	"support_agent.link_allowlist",
	"support_agent.shared_hosts",
	"support_agent.human_keywords",
	"support_agent.human_only_keywords",
	"support_agent.human_only_categories",
	"support_agent.self_harm_keywords",
	"support_agent.data_loss_keywords",
	"support_agent.money_patterns",
	"support_agent.secret_patterns",
	"support_agent.screening",
	"support_agent.key_pool",
	"support_agent.overflow",
	"support_agent.persona_arm",
	"support_agent.legal_check_confirmed",
	"support_agent.canary",
	"support_agent.live_prompt_version",
	"support_agent.live_model"
];

pub(in crate::api) const INCIDENT_OVERFLOW_KEY: &str = "support_agent.incident_overflow";

#[derive(Debug, Clone, PartialEq)]
pub(in crate::api) struct Change {
	pub(in crate::api) key: String,
	pub(in crate::api) before: Option<Value>,
	pub(in crate::api) after: Option<Value>
}

impl Change {
	pub(in crate::api) fn needs_admin(&self) -> bool {
		SAFETY_KEYS.iter().any(|key| under(&self.key, key))
	}
}

fn under(key: &str, prefix: &str) -> bool {
	key == prefix
		|| key
			.strip_prefix(prefix)
			.is_some_and(|rest| rest.starts_with('.'))
}

const WHOLE_KEYS: &[&str] = &["support.panel"];

fn flatten(prefix: &str, value: &Value, out: &mut BTreeMap<String, Value>) {
	match value {
		Value::Object(map) if !WHOLE_KEYS.contains(&prefix) =>
			for (key, inner) in map {
				flatten(&format!("{prefix}.{key}"), inner, out);
			},
		other => {
			out.insert(prefix.to_owned(), other.clone());
		}
	}
}

fn leaves(settings: &Settings) -> BTreeMap<String, Value> {
	let mut out = BTreeMap::new();
	let Ok(Value::Object(root)) = serde_json::to_value(settings) else {
		return out;
	};
	for section in SECTIONS {
		if let Some(value) = root.get(*section) {
			flatten(section, value, &mut out);
		}
	}
	out.retain(|key, _| !UNTRACKED.contains(&key.as_str()));
	out
}

pub(in crate::api) fn changes(before: &Settings, after: &Settings) -> Vec<Change> {
	let before = leaves(before);
	let after = leaves(after);
	let keys: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
	keys.into_iter()
		.filter_map(|key| {
			let old = before.get(key);
			let new = after.get(key);
			(old != new).then(|| Change {
				key: key.clone(),
				before: old.cloned(),
				after: new.cloned()
			})
		})
		.collect()
}

pub(in crate::api) async fn record(
	db: &impl ConnectionTrait,
	changes: &[Change],
	actor_user_id: Option<i32>,
	data: &Value
) -> Result<(), DbErr> {
	if changes.is_empty() {
		return Ok(());
	}
	let now = Utc::now().fixed_offset();
	let data = audit::stamp_history(data.clone());
	SupportSettingsHistory::insert_many(changes.iter().map(|change| {
		support_settings_history::ActiveModel {
			key: Set(change.key.clone()),
			before: Set(change.before.clone()),
			after: Set(change.after.clone()),
			actor_user_id: Set(actor_user_id),
			data: Set(Some(data.clone())),
			created_at: Set(now),
			..Default::default()
		}
	}))
	.exec(db)
	.await?;
	Ok(())
}

pub(in crate::api) async fn record_or_log(
	state: &ApiState,
	before: &Settings,
	after: &Settings,
	actor_user_id: Option<i32>,
	data: Value
) {
	let changes = changes(before, after);
	if let Err(error) = record(&state.database, &changes, actor_user_id, &data).await {
		let keys: Vec<&str> = changes.iter().map(|change| change.key.as_str()).collect();
		tracing::error!(%error, ?keys, "couldn't write the support settings history");
	}
}

pub(in crate::api) async fn system_change(
	state: &ApiState,
	patch: Value,
	reason: &str,
	extra: Map<String, Value>
) -> SupportResult<()> {
	let (before, after) = state.settings.update(patch)?;
	let mut data = extra;
	data.insert("reason".to_owned(), json!(reason));
	record_or_log(state, &before, &after, None, Value::Object(data)).await;
	Ok(())
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{Change, changes, clean_reason, under, with_reason};
	use crate::api::{settings::Settings, support::settings::AgentMode};

	#[test]
	fn changes_list_each_leaf_that_moved() {
		let before = Settings::default();
		let mut after = Settings::default();
		after.support_agent.overflow = true;
		after
			.support_agent
			.category_modes
			.insert("crash".to_owned(), AgentMode::Send);
		after
			.support_agent
			.link_allowlist
			.push("example.org".to_owned());
		after.outfits.max_outfits = 1;
		let found = changes(&before, &after);
		let keys: Vec<&str> = found.iter().map(|change| change.key.as_str()).collect();
		assert_eq!(keys, [
			"support_agent.category_modes.crash",
			"support_agent.link_allowlist",
			"support_agent.overflow"
		]);
		assert_eq!(found[0].before, None);
		assert_eq!(found[0].after, Some(json!("send")));
		assert!(!found[0].needs_admin());
		assert!(found[1].needs_admin() && found[2].needs_admin());
	}

	#[test]
	fn caps_and_kill_switch_stay_with_managers() {
		let change = |key: &str, after| Change {
			key: key.to_owned(),
			before: Some(json!("off")),
			after: Some(after)
		};
		assert!(!change("support_agent.enabled", json!(false)).needs_admin());
		assert!(!change("support_agent.caps.turns_per_hour", json!(5)).needs_admin());
		assert!(!change("support_agent.mode", json!("send")).needs_admin());
		assert!(change("support_agent.screening.cutoff_days", json!(9)).needs_admin());
		assert!(!change("support_agent.overflowing", json!(true)).needs_admin());
	}

	#[test]
	fn reasons_are_trimmed_capped_and_stored_in_data() {
		assert_eq!(clean_reason(Some("  ")).ok(), Some(None));
		assert_eq!(
			clean_reason(Some(" tuning caps ")).ok(),
			Some(Some("tuning caps".to_owned()))
		);
		assert!(clean_reason(Some(&"a".repeat(501))).is_err());
		assert_eq!(
			with_reason(json!({ "via": "panel" }), Some("why".to_owned())),
			json!({ "via": "panel", "reason": "why" })
		);
		assert_eq!(
			with_reason(json!({ "via": "panel" }), None),
			json!({ "via": "panel" })
		);
	}

	#[test]
	fn filters_match_whole_key_segments() {
		assert!(under(
			"support_agent.screening.cutoff_days",
			"support_agent"
		));
		assert!(under("support_agent.mode", "support_agent.mode"));
		assert!(!under("support_agent.modes", "support_agent.mode"));
	}
}
