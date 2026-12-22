use std::slice;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::settings::{Bands, IssueTrackerSettings, LabelMap, Weights};

const CRASH_MARKERS: [&str; 4] = [
	"---- Minecraft Crash Report ----",
	"Exception in thread",
	"hs_err_pid",
	"at net.minecraft."
];
const STEP_HEADINGS: [&str; 2] = ["steps to reproduce", "how to reproduce"];

pub(super) const SEVERITIES: [&str; 4] =
	["game_breaking", "experience_breaking", "minor", "unknown"];
pub(super) const DATA_LOSS_KINDS: [&str; 3] = ["worlds", "purchases", "configs"];
pub(super) const BANDS: [&str; 4] = ["p0", "p1", "p2", "p3"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
	Crash,
	Bug,
	Other
}

impl Kind {
	pub(super) fn as_str(self) -> &'static str {
		match self {
			Self::Crash => "crash",
			Self::Bug => "bug",
			Self::Other => "other"
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Provenance {
	pub(super) origin: &'static str,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) by_name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) at: Option<DateTime<Utc>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) detail: Option<String>
}

impl Provenance {
	pub(super) fn none() -> Self { Self::of("none", None) }

	pub(super) fn of(origin: &'static str, detail: Option<String>) -> Self {
		Self {
			origin,
			by_name: None,
			at: None,
			detail
		}
	}

	pub(super) fn by(name: Option<String>, at: Option<DateTime<Utc>>) -> Self {
		Self {
			origin: "override",
			by_name: name,
			at,
			detail: None
		}
	}

	fn source(&self) -> String {
		match self.origin {
			"override" => match &self.by_name {
				Some(name) => format!("Set by {name}"),
				None => "Set by hand".to_owned()
			},
			"guess" => "Haiku guess".to_owned(),
			"none" => String::new(),
			_ => self.detail.clone().unwrap_or_default()
		}
	}
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Release {
	pub(super) version: String,
	pub(super) released_at: DateTime<Utc>
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Reach {
	pub(super) players: i64,
	pub(super) source: String
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Inputs {
	pub(super) severity: String,
	pub(super) severity_source: Provenance,
	pub(super) data_loss_kinds: Vec<String>,
	pub(super) data_loss_source: Provenance,
	pub(super) kind: Kind,
	pub(super) kind_source: String,
	pub(super) players: i64,
	pub(super) tickets_7d: i64,
	pub(super) tickets_prev_7d: i64,
	pub(super) incident: Option<(Uuid, String)>,
	pub(super) reach: Option<Reach>,
	pub(super) upvotes: i64,
	pub(super) has_repro: bool,
	pub(super) repro_source: Provenance,
	pub(super) regression: bool,
	pub(super) regression_source: Provenance,
	pub(super) age_days: i64,
	pub(super) idle_days: i64
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Entry {
	pub(super) signal: &'static str,
	pub(super) input: String,
	pub(super) points: f64,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) raw: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) weight: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(super) cap: Option<f64>,
	pub(super) capped: bool,
	pub(super) source: String
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Scored {
	pub(super) score: f64,
	pub(super) computed_band: i16,
	pub(super) breakdown: Vec<Entry>,
	pub(super) inputs: Value
}

pub(super) fn round1(value: f64) -> f64 { (value * 10.0).round() / 10.0 }

pub(super) fn band_of(score: f64, bands: &Bands) -> i16 {
	if score >= bands.p0 {
		0
	} else if score >= bands.p1 {
		1
	} else if score >= bands.p2 {
		2
	} else {
		3
	}
}

pub(super) fn band_name(band: i16) -> &'static str {
	usize::try_from(band)
		.ok()
		.and_then(|index| BANDS.get(index))
		.copied()
		.unwrap_or("p3")
}

pub(super) fn band_from_name(name: &str) -> Option<i16> {
	BANDS
		.iter()
		.position(|band| band.eq_ignore_ascii_case(name.trim()))
		.and_then(|index| i16::try_from(index).ok())
}

fn plain(value: &str) -> String { value.replace('_', " ") }

fn count(value: i64, one: &str, many: &str) -> String {
	let label = if value == 1 { one } else { many };
	format!("{} {label}", grouped(value))
}

fn grouped(value: i64) -> String {
	let digits = value.unsigned_abs().to_string();
	let mut out = String::new();
	for (index, digit) in digits.chars().enumerate() {
		if index > 0 && (digits.len() - index).is_multiple_of(3) {
			out.push(',');
		}
		out.push(digit);
	}
	if value < 0 { format!("-{out}") } else { out }
}

fn capped(
	signal: &'static str,
	input: String,
	raw: f64,
	weight: f64,
	cap: f64,
	source: String
) -> Entry {
	let raw = round1(raw.max(0.0));
	let is_capped = raw > cap;
	Entry {
		signal,
		input,
		points: if is_capped { round1(cap) } else { raw },
		raw: is_capped.then_some(raw),
		weight: Some(weight),
		cap: Some(cap),
		capped: is_capped,
		source
	}
}

fn flat(signal: &'static str, input: String, points: f64, source: String) -> Entry {
	Entry {
		signal,
		input,
		points: round1(points),
		raw: None,
		weight: Some(points),
		cap: None,
		capped: false,
		source
	}
}

fn severity_weight(weights: &Weights, severity: &str) -> f64 {
	match severity {
		"game_breaking" => weights.severity.game_breaking,
		"experience_breaking" => weights.severity.experience_breaking,
		"minor" => weights.severity.minor,
		_ => weights.severity.unknown
	}
}

fn data_loss_weight(weights: &Weights, kind: &str) -> f64 {
	match kind {
		"worlds" => weights.data_loss.worlds,
		"purchases" => weights.data_loss.purchases,
		"configs" => weights.data_loss.configs,
		_ => 0.0
	}
}

fn kind_weight(weights: &Weights, kind: Kind) -> f64 {
	match kind {
		Kind::Crash => weights.kind.crash,
		Kind::Bug => weights.kind.bug,
		Kind::Other => weights.kind.other
	}
}

fn severity_source(source: &Provenance) -> String {
	match source.origin {
		"none" => "No guess yet".to_owned(),
		_ => source.source()
	}
}

fn yes_no(value: bool) -> String { if value { "yes" } else { "no" }.to_owned() }

pub(super) fn compute(inputs: &Inputs, settings: &IssueTrackerSettings) -> Scored {
	let weights = &settings.weights;
	let mut breakdown = Vec::with_capacity(14);

	breakdown.push(flat(
		"severity",
		plain(&inputs.severity),
		severity_weight(weights, &inputs.severity),
		severity_source(&inputs.severity_source)
	));

	let worst = inputs
		.data_loss_kinds
		.iter()
		.map(|kind| data_loss_weight(weights, kind))
		.fold(0.0, f64::max);
	let data_loss_input = if inputs.data_loss_kinds.is_empty() {
		"none".to_owned()
	} else {
		inputs.data_loss_kinds.join(", ")
	};
	breakdown.push(flat(
		"data_loss",
		data_loss_input,
		worst,
		if inputs.data_loss_kinds.is_empty() && inputs.data_loss_source.origin == "none" {
			String::new()
		} else {
			severity_source(&inputs.data_loss_source)
		}
	));

	breakdown.push(flat(
		"kind",
		inputs.kind.as_str().to_owned(),
		kind_weight(weights, inputs.kind),
		inputs.kind_source.clone()
	));

	let players = inputs.players.max(0);
	breakdown.push(capped(
		"players",
		count(players, "player", "players"),
		weights.players.per_doubling * (1.0 + players as f64).log2(),
		weights.players.per_doubling,
		weights.players.cap,
		if players > 0 {
			"Linked tickets".to_owned()
		} else {
			String::new()
		}
	));

	let tickets = inputs.tickets_7d.max(0);
	breakdown.push(capped(
		"tickets_7d",
		count(tickets, "ticket", "tickets"),
		weights.tickets_7d.each * tickets as f64,
		weights.tickets_7d.each,
		weights.tickets_7d.cap,
		if tickets > 0 {
			"Linked tickets".to_owned()
		} else {
			String::new()
		}
	));

	let rise = (tickets - inputs.tickets_prev_7d.max(0)).max(0);
	breakdown.push(capped(
		"trend",
		if rise > 0 {
			format!("{} more than the week before", grouped(rise))
		} else {
			"no rise".to_owned()
		},
		weights.trend.each * rise as f64,
		weights.trend.each,
		weights.trend.cap,
		if rise > 0 {
			"Linked tickets".to_owned()
		} else {
			String::new()
		}
	));

	breakdown.push(match &inputs.incident {
		Some((_, title)) => flat(
			"incident",
			title.clone(),
			weights.incident,
			"Active incident".to_owned()
		),
		None => Entry {
			weight: Some(weights.incident),
			..flat("incident", "none".to_owned(), 0.0, String::new())
		}
	});

	breakdown.push(match &inputs.reach {
		Some(reach) => capped(
			"reach",
			count(reach.players.max(0), "player", "players"),
			weights.reach.per_decade * (1.0 + reach.players.max(0) as f64).log10(),
			weights.reach.per_decade,
			weights.reach.cap,
			reach.source.clone()
		),
		None => Entry {
			weight: Some(weights.reach.per_decade),
			cap: Some(weights.reach.cap),
			..flat("reach", "no project".to_owned(), 0.0, String::new())
		}
	});

	let upvotes = inputs.upvotes.max(0);
	breakdown.push(capped(
		"upvotes",
		format!("{} on GitHub", count(upvotes, "thumbs-up", "thumbs-up")),
		weights.upvotes.per_doubling * (1.0 + upvotes as f64).log2(),
		weights.upvotes.per_doubling,
		weights.upvotes.cap,
		if upvotes > 0 {
			"GitHub reactions".to_owned()
		} else {
			String::new()
		}
	));

	breakdown.push(Entry {
		weight: Some(weights.repro),
		..flat(
			"repro",
			yes_no(inputs.has_repro),
			if inputs.has_repro { weights.repro } else { 0.0 },
			inputs.repro_source.source()
		)
	});

	breakdown.push(Entry {
		weight: Some(weights.regression),
		..flat(
			"regression",
			yes_no(inputs.regression),
			if inputs.regression {
				weights.regression
			} else {
				0.0
			},
			inputs.regression_source.source()
		)
	});

	let age_days = inputs.age_days.max(0);
	breakdown.push(capped(
		"age",
		count(age_days, "day", "days"),
		weights.age.per_30_days * (age_days / 30) as f64,
		weights.age.per_30_days,
		weights.age.cap,
		String::new()
	));

	let idle_days = inputs.idle_days.max(0);
	let idle = &weights.idle;
	let idle_points = if idle_days >= i64::from(idle.days_2) {
		idle.points_2
	} else if idle_days >= i64::from(idle.days_1) {
		idle.points_1
	} else {
		0.0
	};
	breakdown.push(Entry {
		signal: "idle",
		input: count(idle_days, "day", "days"),
		points: -round1(idle_points),
		raw: None,
		weight: None,
		cap: None,
		capped: false,
		source: String::new()
	});

	let sum = round1(breakdown.iter().map(|entry| entry.points).sum());
	if sum < 0.0 {
		breakdown.push(Entry {
			signal: "floor",
			input: "Floor at 0".to_owned(),
			points: round1(-sum),
			raw: None,
			weight: None,
			cap: None,
			capped: false,
			source: String::new()
		});
	}
	let score = round1(sum.max(0.0));
	Scored {
		score,
		computed_band: band_of(score, &settings.bands),
		inputs: json!({
			"players": inputs.players,
			"tickets_7d": inputs.tickets_7d,
			"tickets_prev_7d": inputs.tickets_prev_7d,
			"incident_id": inputs.incident.as_ref().map(|(id, _)| id),
			"project_players": inputs.reach.as_ref().map(|reach| reach.players),
			"upvotes": inputs.upvotes,
			"age_days": inputs.age_days,
			"idle_days": inputs.idle_days,
			"severity": inputs.severity,
			"severity_source": inputs.severity_source,
			"data_loss_kinds": inputs.data_loss_kinds,
			"data_loss_source": inputs.data_loss_source,
			"kind": inputs.kind.as_str(),
			"kind_source": inputs.kind_source,
			"has_repro": inputs.has_repro,
			"repro_source": inputs.repro_source,
			"regression": inputs.regression,
			"regression_source": inputs.regression_source
		}),
		breakdown
	}
}

fn first_label<'a>(wanted: &[String], labels: &'a [String]) -> Option<&'a String> {
	labels
		.iter()
		.find(|label| IssueTrackerSettings::has_label(wanted, slice::from_ref(label)))
}

pub(super) fn has_crash_marker(body: &str) -> bool {
	CRASH_MARKERS.iter().any(|marker| body.contains(marker))
}

pub(super) fn detect_kind(
	labels: &[String],
	body: &str,
	issue_type: Option<&str>,
	crash_tickets: i64,
	tickets: i64,
	map: &LabelMap
) -> (Kind, String) {
	if let Some(label) = first_label(&map.crash, labels) {
		return (Kind::Crash, format!("label `{label}`"));
	}
	if has_crash_marker(body) {
		return (Kind::Crash, "Crash report in the body".to_owned());
	}
	if let Some(label) = first_label(&map.bug, labels) {
		return (Kind::Bug, format!("label `{label}`"));
	}
	if let Some(label) = first_label(&map.other, labels) {
		return (Kind::Other, format!("label `{label}`"));
	}
	match issue_type.map(str::trim) {
		Some(name) if name.eq_ignore_ascii_case("bug") =>
			return (Kind::Bug, format!("GitHub type {name}")),
		Some(name)
			if name.eq_ignore_ascii_case("feature")
				|| name.eq_ignore_ascii_case("task") =>
			return (Kind::Other, format!("GitHub type {name}")),
		_ => {}
	}
	if tickets > 0 {
		let kind = if crash_tickets * 2 > tickets {
			Kind::Crash
		} else {
			Kind::Bug
		};
		return (kind, "Linked tickets".to_owned());
	}
	(Kind::Bug, "Default".to_owned())
}

fn is_heading(line: &str) -> bool {
	let trimmed = line.trim();
	trimmed.starts_with('#')
		|| (trimmed.starts_with("**") && trimmed.ends_with("**") && trimmed.len() > 4)
}

fn list_item_text(line: &str) -> Option<&str> {
	let trimmed = line.trim_start();
	if let Some(text) = ["- ", "* ", "+ "]
		.iter()
		.find_map(|bullet| trimmed.strip_prefix(bullet))
	{
		return Some(text.trim());
	}
	let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
	let text = trimmed[digits..].strip_prefix(['.', ')'])?;
	(digits > 0 && text.chars().next().is_some_and(char::is_whitespace))
		.then(|| text.trim())
}

fn is_real_step(text: &str) -> bool {
	!text.is_empty() && !text.to_ascii_lowercase().starts_with("unknown")
}

pub(super) fn has_steps_section(body: &str) -> bool {
	let mut in_section = false;
	for line in body.lines() {
		let lower = line.trim().to_ascii_lowercase();
		let names_steps = STEP_HEADINGS.iter().any(|heading| lower.contains(heading));
		if names_steps && (is_heading(line) || lower.trim_end_matches(':').len() <= 30) {
			in_section = true;
			continue;
		}
		if in_section {
			if is_heading(line) {
				in_section = false;
				continue;
			}
			if list_item_text(line).is_some_and(is_real_step) {
				return true;
			}
		}
	}
	false
}

pub(super) fn template_has_steps(fields: &Value) -> bool {
	fields
		.get("steps")
		.and_then(Value::as_array)
		.and_then(|steps| steps.first())
		.and_then(Value::as_str)
		.map(str::trim)
		.is_some_and(is_real_step)
}

pub(super) fn detect_repro(
	labels: &[String],
	template_fields: Option<&Value>,
	body: &str,
	map: &LabelMap
) -> (bool, Provenance) {
	if let Some(label) = first_label(&map.repro, labels) {
		return (
			true,
			Provenance::of("label", Some(format!("label `{label}`")))
		);
	}
	if template_fields.is_some_and(template_has_steps) {
		return (
			true,
			Provenance::of("template", Some("Steps in the support template".to_owned()))
		);
	}
	if has_steps_section(body) {
		return (
			true,
			Provenance::of(
				"steps_section",
				Some("Steps section in the body".to_owned())
			)
		);
	}
	(false, Provenance::none())
}

pub(super) fn release_window(
	created_at: DateTime<Utc>,
	releases: &[Release],
	window_days: u32,
	ticket_versions: &[Option<String>]
) -> Option<Release> {
	let window = TimeDelta::days(i64::from(window_days));
	let known: Vec<&String> = ticket_versions.iter().flatten().collect();
	if known.is_empty() {
		return None;
	}
	releases
		.iter()
		.filter(|release| {
			release.released_at <= created_at
				&& created_at - release.released_at <= window
		})
		.filter(|release| {
			let on_release = known
				.iter()
				.filter(|version| version.trim().eq_ignore_ascii_case(release.version.trim()))
				.count();
			on_release * 2 >= known.len()
		})
		.max_by_key(|release| release.released_at)
		.cloned()
}

pub(super) fn release_detail(release: &Release) -> String {
	format!(
		"Release {} on {}",
		release.version,
		release.released_at.format("%-d %b")
	)
}

pub(super) fn detect_regression(
	labels: &[String],
	release: Option<&Release>,
	after_fix: bool,
	map: &LabelMap
) -> (bool, Provenance) {
	if let Some(label) = first_label(&map.regression, labels) {
		return (
			true,
			Provenance::of("label", Some(format!("label `{label}`")))
		);
	}
	if let Some(release) = release {
		return (
			true,
			Provenance::of("release_window", Some(release_detail(release)))
		);
	}
	if after_fix {
		return (
			true,
			Provenance::of("after_fix", Some("Reports after the fix".to_owned()))
		);
	}
	(false, Provenance::none())
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, TimeZone, Utc};
	use serde_json::json;
	use uuid::Uuid;

	use super::{
		Inputs,
		Kind,
		Provenance,
		Reach,
		Release,
		band_from_name,
		band_name,
		compute,
		detect_kind,
		detect_repro,
		has_steps_section,
		release_window,
		template_has_steps
	};
	use crate::api::support::tracker::settings::{IssueTrackerSettings, LabelMap};

	fn guess() -> Provenance { Provenance::of("guess", None) }

	fn base() -> Inputs {
		Inputs {
			severity: "unknown".to_owned(),
			severity_source: Provenance::none(),
			data_loss_kinds: Vec::new(),
			data_loss_source: Provenance::none(),
			kind: Kind::Bug,
			kind_source: "Default".to_owned(),
			players: 0,
			tickets_7d: 0,
			tickets_prev_7d: 0,
			incident: None,
			reach: None,
			upvotes: 0,
			has_repro: false,
			repro_source: Provenance::none(),
			regression: false,
			regression_source: Provenance::none(),
			age_days: 0,
			idle_days: 0
		}
	}

	fn points(scored: &super::Scored, signal: &str) -> f64 {
		scored
			.breakdown
			.iter()
			.find(|entry| entry.signal == signal)
			.map(|entry| entry.points)
			.expect("signal")
	}

	#[test]
	fn example_a_scores_155_and_lands_in_p0() {
		let inputs = Inputs {
			severity: "game_breaking".to_owned(),
			severity_source: guess(),
			kind: Kind::Crash,
			kind_source: "Crash report in the body".to_owned(),
			players: 15,
			tickets_7d: 16,
			incident: Some((Uuid::nil(), "Polydium crash".to_owned())),
			reach: Some(Reach {
				players: 8000,
				source: "Players with the mod".to_owned()
			}),
			has_repro: true,
			repro_source: Provenance::of("template", None),
			regression: true,
			regression_source: Provenance::of("release_window", None),
			age_days: 1,
			..base()
		};
		let scored = compute(&inputs, &IssueTrackerSettings::default());
		assert_eq!(scored.score, 155.0);
		assert_eq!(scored.computed_band, 0);
		assert_eq!(points(&scored, "players"), 30.0);
		let players = scored
			.breakdown
			.iter()
			.find(|entry| entry.signal == "players")
			.expect("players");
		assert!(players.capped);
		assert_eq!(players.raw, Some(40.0));
		assert_eq!(points(&scored, "tickets_7d"), 15.0);
		assert_eq!(points(&scored, "trend"), 10.0);
		assert_eq!(points(&scored, "reach"), 15.0);
		let total: f64 = scored.breakdown.iter().map(|entry| entry.points).sum();
		assert_eq!(total, scored.score);
	}

	#[test]
	fn example_b_scores_70_and_drops_to_p2_without_data_loss() {
		let inputs = Inputs {
			severity: "experience_breaking".to_owned(),
			severity_source: guess(),
			data_loss_kinds: vec!["configs".to_owned()],
			data_loss_source: guess(),
			kind: Kind::Bug,
			reach: Some(Reach {
				players: 3000,
				source: String::new()
			}),
			has_repro: true,
			repro_source: Provenance::of("steps_section", None),
			age_days: 20,
			idle_days: 5,
			..base()
		};
		let settings = IssueTrackerSettings::default();
		let scored = compute(&inputs, &settings);
		assert_eq!(scored.score, 70.0);
		assert_eq!(scored.computed_band, 1);
		let overridden = Inputs {
			data_loss_kinds: Vec::new(),
			data_loss_source: Provenance::by(Some("Kiwi".to_owned()), None),
			..inputs
		};
		let scored = compute(&overridden, &settings);
		assert_eq!(scored.score, 45.0);
		assert_eq!(scored.computed_band, 2);
		let data_loss = scored
			.breakdown
			.iter()
			.find(|entry| entry.signal == "data_loss")
			.expect("data loss");
		assert_eq!(data_loss.source, "Set by Kiwi");
	}

	#[test]
	fn example_c_scores_21_with_the_idle_penalty() {
		let inputs = Inputs {
			severity: "minor".to_owned(),
			severity_source: guess(),
			reach: Some(Reach {
				players: 20_000,
				source: String::new()
			}),
			age_days: 200,
			idle_days: 120,
			..base()
		};
		let scored = compute(&inputs, &IssueTrackerSettings::default());
		assert_eq!(points(&scored, "age"), 6.0);
		assert_eq!(points(&scored, "idle"), -10.0);
		assert_eq!(scored.score, 21.0);
		assert_eq!(scored.computed_band, 3);
	}

	#[test]
	fn worst_data_loss_counts_once() {
		let inputs = Inputs {
			data_loss_kinds: vec!["configs".to_owned(), "worlds".to_owned()],
			..base()
		};
		let scored = compute(&inputs, &IssueTrackerSettings::default());
		assert_eq!(points(&scored, "data_loss"), 40.0);
	}

	#[test]
	fn a_falling_trend_scores_nothing() {
		let inputs = Inputs {
			tickets_7d: 2,
			tickets_prev_7d: 9,
			..base()
		};
		let scored = compute(&inputs, &IssueTrackerSettings::default());
		assert_eq!(points(&scored, "trend"), 0.0);
		assert_eq!(points(&scored, "tickets_7d"), 6.0);
	}

	#[test]
	fn the_floor_entry_makes_the_breakdown_add_up() {
		let mut settings = IssueTrackerSettings::default();
		settings.weights.severity.minor = 0.0;
		settings.weights.kind.other = 0.0;
		let inputs = Inputs {
			severity: "minor".to_owned(),
			kind: Kind::Other,
			idle_days: 400,
			..base()
		};
		let scored = compute(&inputs, &settings);
		assert_eq!(scored.score, 0.0);
		let floor = scored
			.breakdown
			.iter()
			.find(|entry| entry.signal == "floor")
			.expect("floor");
		assert_eq!(floor.points, 20.0);
		let total: f64 = scored.breakdown.iter().map(|entry| entry.points).sum();
		assert_eq!(total, 0.0);
	}

	#[test]
	fn players_follow_the_doubling_table() {
		let settings = IssueTrackerSettings::default();
		for (players, expected) in [(1, 10.0), (3, 20.0), (7, 30.0), (50, 30.0)] {
			let scored = compute(&Inputs { players, ..base() }, &settings);
			assert_eq!(points(&scored, "players"), expected, "{players} players");
		}
	}

	#[test]
	fn bands_follow_the_thresholds_and_names() {
		let bands = IssueTrackerSettings::default().bands;
		assert_eq!(super::band_of(100.0, &bands), 0);
		assert_eq!(super::band_of(99.9, &bands), 1);
		assert_eq!(super::band_of(65.0, &bands), 1);
		assert_eq!(super::band_of(64.9, &bands), 2);
		assert_eq!(super::band_of(40.0, &bands), 2);
		assert_eq!(super::band_of(39.9, &bands), 3);
		assert_eq!(band_name(0), "p0");
		assert_eq!(band_name(3), "p3");
		assert_eq!(band_from_name("P2"), Some(2));
		assert_eq!(band_from_name("p4"), None);
	}

	#[test]
	fn type_detection_checks_crashes_before_the_bug_label() {
		let map = LabelMap::default();
		let labels = vec!["bug".to_owned()];
		let body = "---- Minecraft Crash Report ----\nTime: now";
		assert_eq!(detect_kind(&labels, body, None, 0, 0, &map).0, Kind::Crash);
		assert_eq!(
			detect_kind(&labels, "nothing", None, 0, 0, &map).0,
			Kind::Bug
		);
		let crash_label = vec!["Crash".to_owned(), "bug".to_owned()];
		assert_eq!(
			detect_kind(&crash_label, "", None, 0, 0, &map).1,
			"label `Crash`"
		);
		assert_eq!(
			detect_kind(&[], "", Some("Feature"), 0, 0, &map).0,
			Kind::Other
		);
		assert_eq!(detect_kind(&[], "", Some("Bug"), 5, 5, &map).0, Kind::Bug);
		assert_eq!(detect_kind(&[], "", None, 3, 5, &map).0, Kind::Crash);
		assert_eq!(detect_kind(&[], "", None, 2, 4, &map).0, Kind::Bug);
		assert_eq!(detect_kind(&[], "", None, 0, 0, &map).1, "Default");
		let enhancement = vec!["enhancement".to_owned()];
		assert_eq!(
			detect_kind(&enhancement, "", Some("Bug"), 0, 0, &map).0,
			Kind::Other
		);
	}

	#[test]
	fn steps_sections_need_a_list_item() {
		assert!(has_steps_section(
			"## Steps to reproduce\n\n1. Open the game\n2. Crash"
		));
		assert!(has_steps_section("**How to reproduce**\n- click it"));
		assert!(has_steps_section("Steps to reproduce:\n* one"));
		assert!(!has_steps_section(
			"## Steps to reproduce\n\nNo idea really"
		));
		assert!(!has_steps_section(
			"## Steps to reproduce\n\n## Logs\n- a log line"
		));
		assert!(!has_steps_section(
			"I tried the steps to reproduce from the wiki and it worked\n- fine"
		));
	}

	#[test]
	fn repro_reads_labels_the_template_then_the_body() {
		let map = LabelMap::default();
		let fields = json!({"steps": ["Launch with Iris 1.8 installed"]});
		let unknown = json!({"steps": ["Unknown, the player couldn't say"]});
		assert_eq!(
			detect_repro(&["Confirmed".to_owned()], None, "", &map)
				.1
				.origin,
			"label"
		);
		assert_eq!(
			detect_repro(&[], Some(&fields), "", &map).1.origin,
			"template"
		);
		assert!(!detect_repro(&[], Some(&unknown), "", &map).0);
		assert!(template_has_steps(&fields));
		assert!(!template_has_steps(&json!({"steps": []})));
		assert_eq!(
			detect_repro(&[], None, "### Steps to reproduce\n1. a", &map)
				.1
				.origin,
			"steps_section"
		);
	}

	#[test]
	fn the_release_window_needs_half_the_known_versions() {
		let released = Utc
			.with_ymd_and_hms(2026, 12, 1, 12, 0, 0)
			.single()
			.expect("time");
		let releases = vec![
			Release {
				version: "1.4.0".to_owned(),
				released_at: released - TimeDelta::days(40)
			},
			Release {
				version: "1.5.0".to_owned(),
				released_at: released
			},
		];
		let opened = released + TimeDelta::days(1);
		let on = |versions: &[Option<&str>]| {
			let versions: Vec<Option<String>> = versions
				.iter()
				.map(|version| version.map(str::to_owned))
				.collect();
			release_window(opened, &releases, 14, &versions)
				.map(|release| release.version)
		};
		assert_eq!(
			on(&[Some("1.5.0"), Some("1.4.0"), None]),
			Some("1.5.0".to_owned())
		);
		assert_eq!(on(&[Some("1.4.0"), Some("1.4.0"), Some("1.5.0")]), None);
		assert_eq!(on(&[None, None]), None);
		let late = released + TimeDelta::days(20);
		assert_eq!(
			release_window(late, &releases, 14, &[Some("1.5.0".to_owned())]),
			None
		);
	}
}
