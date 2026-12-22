use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};

pub(crate) const SETTINGS_KEY: &str = "issue_tracker";
pub(crate) const ONECLIENT_LAUNCHER: &str = "oneclient-launcher";
pub(crate) const POLYPLUS_SERVICES: &str = "polyplus-services";
pub(crate) const ONECLIENT_BUNDLES: &str = "oneclient-bundles";
const MAX_LABELS: usize = 50;
const MAX_LABEL_CHARS: usize = 100;
const MAX_REACH: usize = 500;
const MAX_WEIGHT: f64 = 1000.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct IssueTrackerSettings {
	pub(crate) version: u32,
	pub(crate) weights: Weights,
	pub(crate) bands: Bands,
	pub(crate) labels: LabelMap,
	pub(crate) regression_window_days: u32,
	pub(crate) reach: BTreeMap<String, ReachSource>,
	pub(crate) ai: AiSettings,
	pub(crate) sync: SyncSettings,
	pub(crate) alerts: AlertSettings,
	pub(crate) send_to_tickets: SendToTicketsSettings
}

impl Default for IssueTrackerSettings {
	fn default() -> Self {
		Self {
			version: 1,
			weights: Weights::default(),
			bands: Bands::default(),
			labels: LabelMap::default(),
			regression_window_days: 14,
			reach: BTreeMap::from([
				(
					ONECLIENT_LAUNCHER.to_owned(),
					ReachSource::Named(ReachKind::OneclientActive)
				),
				(
					POLYPLUS_SERVICES.to_owned(),
					ReachSource::Named(ReachKind::PolyplusActive)
				)
			]),
			ai: AiSettings::default(),
			sync: SyncSettings::default(),
			alerts: AlertSettings::default(),
			send_to_tickets: SendToTicketsSettings::default()
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReachKind {
	OneclientActive,
	PolyplusActive
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum ReachSource {
	Named(ReachKind),
	Manual(u32)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SeverityWeights {
	pub(crate) game_breaking: f64,
	pub(crate) experience_breaking: f64,
	pub(crate) minor: f64,
	pub(crate) unknown: f64
}

impl Default for SeverityWeights {
	fn default() -> Self {
		Self {
			game_breaking: 40.0,
			experience_breaking: 20.0,
			minor: 5.0,
			unknown: 10.0
		}
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct DataLossWeights {
	pub(crate) worlds: f64,
	pub(crate) purchases: f64,
	pub(crate) configs: f64
}

impl Default for DataLossWeights {
	fn default() -> Self {
		Self {
			worlds: 40.0,
			purchases: 40.0,
			configs: 25.0
		}
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct KindWeights {
	pub(crate) crash: f64,
	pub(crate) bug: f64,
	pub(crate) other: f64
}

impl Default for KindWeights {
	fn default() -> Self {
		Self {
			crash: 10.0,
			bug: 5.0,
			other: 0.0
		}
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct PerDoubling {
	pub(crate) per_doubling: f64,
	pub(crate) cap: f64
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct Each {
	pub(crate) each: f64,
	pub(crate) cap: f64
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct PerDecade {
	pub(crate) per_decade: f64,
	pub(crate) cap: f64
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct PerThirtyDays {
	pub(crate) per_30_days: f64,
	pub(crate) cap: f64
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct IdleSteps {
	pub(crate) days_1: u32,
	pub(crate) points_1: f64,
	pub(crate) days_2: u32,
	pub(crate) points_2: f64
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct Weights {
	pub(crate) severity: SeverityWeights,
	pub(crate) data_loss: DataLossWeights,
	pub(crate) kind: KindWeights,
	pub(crate) players: PerDoubling,
	pub(crate) tickets_7d: Each,
	pub(crate) trend: Each,
	pub(crate) incident: f64,
	pub(crate) reach: PerDecade,
	pub(crate) upvotes: PerDoubling,
	pub(crate) repro: f64,
	pub(crate) regression: f64,
	pub(crate) age: PerThirtyDays,
	pub(crate) idle: IdleSteps
}

impl Default for Weights {
	fn default() -> Self {
		Self {
			severity: SeverityWeights::default(),
			data_loss: DataLossWeights::default(),
			kind: KindWeights::default(),
			players: PerDoubling {
				per_doubling: 10.0,
				cap: 30.0
			},
			tickets_7d: Each {
				each: 3.0,
				cap: 15.0
			},
			trend: Each {
				each: 2.0,
				cap: 10.0
			},
			incident: 20.0,
			reach: PerDecade {
				per_decade: 5.0,
				cap: 15.0
			},
			upvotes: PerDoubling {
				per_doubling: 3.0,
				cap: 12.0
			},
			repro: 5.0,
			regression: 10.0,
			age: PerThirtyDays {
				per_30_days: 1.0,
				cap: 6.0
			},
			idle: IdleSteps {
				days_1: 90,
				points_1: 10.0,
				days_2: 180,
				points_2: 20.0
			}
		}
	}
}

impl Weights {
	fn numbers(&self) -> [f64; 28] {
		[
			self.severity.game_breaking,
			self.severity.experience_breaking,
			self.severity.minor,
			self.severity.unknown,
			self.data_loss.worlds,
			self.data_loss.purchases,
			self.data_loss.configs,
			self.kind.crash,
			self.kind.bug,
			self.kind.other,
			self.players.per_doubling,
			self.players.cap,
			self.tickets_7d.each,
			self.tickets_7d.cap,
			self.trend.each,
			self.trend.cap,
			self.incident,
			self.reach.per_decade,
			self.reach.cap,
			self.upvotes.per_doubling,
			self.upvotes.cap,
			self.repro,
			self.regression,
			self.age.per_30_days,
			self.age.cap,
			self.idle.points_1,
			self.idle.points_2,
			f64::from(self.idle.days_1)
		]
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct Bands {
	pub(crate) p0: f64,
	pub(crate) p1: f64,
	pub(crate) p2: f64
}

impl Default for Bands {
	fn default() -> Self {
		Self {
			p0: 100.0,
			p1: 65.0,
			p2: 40.0
		}
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct LabelMap {
	pub(crate) crash: Vec<String>,
	pub(crate) bug: Vec<String>,
	pub(crate) other: Vec<String>,
	pub(crate) regression: Vec<String>,
	pub(crate) repro: Vec<String>
}

fn owned(items: &[&str]) -> Vec<String> {
	items.iter().map(|&item| item.to_owned()).collect()
}

impl Default for LabelMap {
	fn default() -> Self {
		Self {
			crash: owned(&["crash"]),
			bug: owned(&["bug", "type: bug"]),
			other: owned(&["enhancement", "feature", "question", "documentation"]),
			regression: owned(&["regression"]),
			repro: owned(&["confirmed", "reproduced"])
		}
	}
}

impl LabelMap {
	fn lists(&self) -> [&Vec<String>; 5] {
		[
			&self.crash,
			&self.bug,
			&self.other,
			&self.regression,
			&self.repro
		]
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct AiSettings {
	pub(crate) enabled: bool,
	pub(crate) model: String,
	pub(crate) daily_cap: u32,
	pub(crate) debounce_minutes: u32,
	pub(crate) ticket_reguess_hours: u32
}

impl Default for AiSettings {
	fn default() -> Self {
		Self {
			enabled: true,
			model: String::new(),
			daily_cap: 2000,
			debounce_minutes: 10,
			ticket_reguess_hours: 24
		}
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SyncSettings {
	pub(crate) closed_backfill_days: u32,
	pub(crate) rate_floor: f64,
	pub(crate) reconcile_hour_utc: u32
}

impl Default for SyncSettings {
	fn default() -> Self {
		Self {
			closed_backfill_days: 90,
			rate_floor: 0.2,
			reconcile_hour_utc: 3
		}
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct AlertSettings {
	pub(crate) band_jump: u32,
	pub(crate) stale_p0_hours: u32,
	pub(crate) repeat_hours: u32
}

impl Default for AlertSettings {
	fn default() -> Self {
		Self {
			band_jump: 2,
			stale_p0_hours: 48,
			repeat_hours: 24
		}
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SendToTicketsSettings {
	pub(crate) max_tickets: u32
}

impl Default for SendToTicketsSettings {
	fn default() -> Self { Self { max_tickets: 50 } }
}

impl IssueTrackerSettings {
	pub(crate) fn validate(&self) -> Result<(), &'static str> {
		let weights = self.weights.numbers();
		let idle = &self.weights.idle;
		let bands = &self.bands;
		let rules = [
			(
				weights.iter().all(|weight| {
					weight.is_finite() && (0.0..=MAX_WEIGHT).contains(weight)
				}),
				"issue_tracker.weights must be numbers from 0 to 1000"
			),
			(
				idle.days_1 > 0 && idle.days_2 > idle.days_1,
				"issue_tracker.weights.idle needs days_2 after days_1"
			),
			(
				[bands.p0, bands.p1, bands.p2]
					.iter()
					.all(|band| band.is_finite() && *band >= 0.0)
					&& bands.p0 > bands.p1
					&& bands.p1 > bands.p2,
				"issue_tracker.bands must fall from p0 to p2"
			),
			(
				self.labels.lists().iter().all(|list| {
					list.len() <= MAX_LABELS
						&& list.iter().all(|label| {
							!label.trim().is_empty()
								&& label.chars().count() <= MAX_LABEL_CHARS
						})
				}),
				"issue_tracker.labels lists hold at most 50 non-empty labels"
			),
			(
				(1..=365).contains(&self.regression_window_days),
				"issue_tracker.regression_window_days must be from 1 to 365"
			),
			(
				self.reach.len() <= MAX_REACH
					&& self.reach.keys().all(|slug| !slug.trim().is_empty()),
				"issue_tracker.reach is keyed by project slugs"
			),
			(
				self.ai.model.len() <= 100
					&& self.ai.daily_cap <= 100_000
					&& self.ai.debounce_minutes <= 24 * 60
					&& (1..=24 * 30).contains(&self.ai.ticket_reguess_hours),
				"issue_tracker.ai has a limit out of range"
			),
			(
				(1..=365).contains(&self.sync.closed_backfill_days)
					&& self.sync.rate_floor.is_finite()
					&& (0.0..1.0).contains(&self.sync.rate_floor)
					&& self.sync.reconcile_hour_utc < 24,
				"issue_tracker.sync has a value out of range"
			),
			(
				(1..=3).contains(&self.alerts.band_jump)
					&& (1..=24 * 30).contains(&self.alerts.stale_p0_hours)
					&& (1..=24 * 30).contains(&self.alerts.repeat_hours),
				"issue_tracker.alerts has a value out of range"
			),
			(
				(1..=500).contains(&self.send_to_tickets.max_tickets),
				"issue_tracker.send_to_tickets.max_tickets must be from 1 to 500"
			)
		];
		match rules.into_iter().find(|(valid, _)| !valid) {
			Some((_, message)) => Err(message),
			None => Ok(())
		}
	}

	pub(crate) fn has_label(list: &[String], labels: &[String]) -> bool {
		labels.iter().any(|label| {
			list.iter()
				.any(|wanted| wanted.eq_ignore_ascii_case(label.trim()))
		})
	}

	fn same_rules(&self, other: &Self) -> bool {
		Self {
			version: other.version,
			..self.clone()
		} == *other
	}
}

fn section(value: &Value) -> Option<IssueTrackerSettings> {
	value
		.get(SETTINGS_KEY)
		.cloned()
		.and_then(|section| from_value(section).ok())
}

pub(crate) fn edit_versioned(value: &mut Value, always_bump: bool, edit: impl FnOnce(&mut Value)) {
	let before = section(value).unwrap_or_default();
	edit(value);
	let changed =
		always_bump || section(value).is_none_or(|after| !after.same_rules(&before));
	let version = if changed {
		before.version.saturating_add(1)
	} else {
		before.version
	};
	if let Some(Value::Object(section)) = value.get_mut(SETTINGS_KEY) {
		section.insert("version".to_owned(), json!(version));
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{IssueTrackerSettings, ReachKind, ReachSource};

	#[test]
	fn defaults_match_the_published_table() {
		let settings = IssueTrackerSettings::default();
		assert!(settings.validate().is_ok());
		let value = serde_json::to_value(&settings.weights).expect("weights serialize");
		assert_eq!(value["players"], json!({"per_doubling": 10.0, "cap": 30.0}));
		assert_eq!(
			value["idle"],
			json!({"days_1": 90, "points_1": 10.0, "days_2": 180, "points_2": 20.0})
		);
		assert_eq!(
			serde_json::to_value(&settings.bands).expect("bands"),
			json!({
				"p0": 100.0, "p1": 65.0, "p2": 40.0
			})
		);
		assert_eq!(
			settings.reach.get("oneclient-launcher"),
			Some(&ReachSource::Named(ReachKind::OneclientActive))
		);
	}

	#[test]
	fn reach_takes_a_source_or_a_count() {
		let parsed: IssueTrackerSettings = serde_json::from_value(json!({
			"reach": {"areas-store": 1200, "polyplus-services": "polyplus_active"}
		}))
		.expect("parses");
		assert_eq!(
			parsed.reach.get("areas-store"),
			Some(&ReachSource::Manual(1200))
		);
		assert_eq!(
			parsed.reach.get("polyplus-services"),
			Some(&ReachSource::Named(ReachKind::PolyplusActive))
		);
		assert!(
			serde_json::from_value::<IssueTrackerSettings>(
				json!({"reach": {"x": "nope"}})
			)
			.is_err()
		);
	}

	#[test]
	fn broken_bands_and_weights_are_refused() {
		let mut settings = IssueTrackerSettings::default();
		settings.bands.p1 = 120.0;
		assert!(settings.validate().is_err());
		let mut settings = IssueTrackerSettings::default();
		settings.weights.incident = -1.0;
		assert!(settings.validate().is_err());
		let mut settings = IssueTrackerSettings::default();
		settings.weights.idle.days_2 = 60;
		assert!(settings.validate().is_err());
	}

	#[test]
	fn labels_match_without_case() {
		let list = vec!["Type: Bug".to_owned()];
		assert!(IssueTrackerSettings::has_label(&list, &[
			"type: bug".to_owned()
		]));
		assert!(!IssueTrackerSettings::has_label(&list, &["bug".to_owned()]));
	}
}
