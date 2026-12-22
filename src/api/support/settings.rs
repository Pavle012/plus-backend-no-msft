use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::support::copy;

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
const MB: u64 = 1024 * 1024;
const MAX_SECS: u64 = 10 * 365 * DAY;
const MAX_FILE_BYTES: u64 = 25 * MB;
const MAX_CATEGORIES: usize = 20;
const BUG_CATEGORY: &str = "bug";

pub(crate) const DEFAULT_CATEGORIES: &[&str] = &[
	"crash",
	"bug",
	"performance",
	"how_to",
	"cosmetics_store",
	"account",
	"feature_request",
	"partnership",
	"appeal",
	"other"
];

const DEFAULT_CRASH_PACKAGES: &[&str] = &[
	"org.polyfrost.",
	"cc.polyfrost.",
	"net.caffeinemc.",
	"net.irisshaders.",
	"net.coderbot.iris."
];
const MAX_CRASH_PACKAGES: usize = 200;

const DEFAULT_KB_CATEGORIES: &[(&str, &[&str])] = &[
	("crash", &["general-known-issues", "issue-diagnosis"]),
	("bug", &["general-known-issues", "issue-diagnosis"]),
	("performance", &["general-known-issues", "issue-diagnosis"]),
	("how_to", &["oneconfig", "launchers"])
];

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportSettings {
	pub(crate) privacy_contact: String,
	pub(crate) help_url: String,
	pub(crate) categories: Vec<String>,
	pub(crate) github_repos: Vec<String>,
	pub(crate) max_claims: u32,
	pub(crate) claim_timeout_secs: u64,
	pub(crate) release_warning_secs: u64,
	pub(crate) escalation_overdue_secs: u64,
	pub(crate) feed_all_tickets: bool,
	pub(crate) limits: SupportLimitSettings,
	pub(crate) queue: SupportQueueSettings,
	pub(crate) clocks: SupportClockSettings,
	pub(crate) retention: SupportRetentionSettings,
	pub(crate) alt: SupportAltSettings,
	pub(crate) releases: SupportReleaseSettings,
	pub(crate) issues: SupportIssueSettings,
	pub(crate) panel: SupportPanelSettings,
	pub(crate) pointer: SupportPointerSettings,
	pub(crate) cover_hours_utc: [u8; 2],
	pub(crate) escalation: SupportEscalationSettings,
	pub(crate) crash_packages: Vec<String>
}

impl Default for SupportSettings {
	fn default() -> Self {
		Self {
			privacy_contact: String::new(),
			help_url: String::new(),
			categories: DEFAULT_CATEGORIES
				.iter()
				.map(|&name| name.to_owned())
				.collect(),
			github_repos: Vec::new(),
			max_claims: 10,
			claim_timeout_secs: 36 * HOUR,
			release_warning_secs: 6 * HOUR,
			escalation_overdue_secs: 72 * HOUR,
			feed_all_tickets: false,
			limits: SupportLimitSettings::default(),
			queue: SupportQueueSettings::default(),
			clocks: SupportClockSettings::default(),
			retention: SupportRetentionSettings::default(),
			alt: SupportAltSettings::default(),
			releases: SupportReleaseSettings::default(),
			issues: SupportIssueSettings::default(),
			panel: SupportPanelSettings::default(),
			pointer: SupportPointerSettings::default(),
			cover_hours_utc: [14, 3],
			escalation: SupportEscalationSettings::default(),
			crash_packages: DEFAULT_CRASH_PACKAGES
				.iter()
				.map(|&package| package.to_owned())
				.collect()
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportEscalationSettings {
	pub(crate) next_after_hours: u32
}

impl Default for SupportEscalationSettings {
	fn default() -> Self {
		Self {
			next_after_hours: 24
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct PanelField {
	pub(crate) name: String,
	pub(crate) value: String
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportPanelSettings {
	pub(crate) channel_id: Option<String>,
	pub(crate) message_id: Option<String>,
	pub(crate) title: String,
	pub(crate) fields: Vec<PanelField>,
	pub(crate) footer: String,
	pub(crate) emoji: Option<String>,
	pub(crate) posted_at: Option<DateTime<Utc>>,
	pub(crate) posted_by: Option<i32>
}

impl Default for SupportPanelSettings {
	fn default() -> Self {
		Self {
			channel_id: None,
			message_id: None,
			title: copy::PANEL_TITLE.to_owned(),
			fields: copy::PANEL_FIELDS
				.iter()
				.map(|(name, value)| PanelField {
					name: (*name).to_owned(),
					value: (*value).to_owned()
				})
				.collect(),
			footer: copy::PANEL_FOOTER.to_owned(),
			emoji: None,
			posted_at: None,
			posted_by: None
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PointerMode {
	Off,
	Shadow,
	Send
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PointerChannelKind {
	Channel,
	Category
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct PointerChannel {
	pub(crate) kind: PointerChannelKind,
	pub(crate) id: String
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportPointerSettings {
	pub(crate) mode: PointerMode,
	pub(crate) channels: Vec<PointerChannel>,
	pub(crate) skip_roles: Vec<String>,
	pub(crate) staff_roles: Vec<String>,
	pub(crate) log_bots: Vec<String>,
	pub(crate) cooldown_hours: u32
}

impl Default for SupportPointerSettings {
	fn default() -> Self {
		Self {
			mode: PointerMode::Send,
			channels: Vec::new(),
			skip_roles: Vec::new(),
			staff_roles: Vec::new(),
			log_bots: Vec::new(),
			cooldown_hours: 3
		}
	}
}

impl SupportPointerSettings {
	pub(crate) fn channel_ids(&self, kind: PointerChannelKind) -> Vec<String> {
		self.channels
			.iter()
			.filter(|channel| channel.kind == kind)
			.map(|channel| channel.id.clone())
			.collect()
	}
}

pub(crate) fn discord_id(id: &str) -> bool {
	(17..=20).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportIssueSettings {
	pub(crate) daily_cap: u32
}

impl Default for SupportIssueSettings {
	fn default() -> Self { Self { daily_cap: 10 } }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportLimitSettings {
	pub(crate) open_tickets: u32,
	pub(crate) new_tickets_per_day: u32,
	pub(crate) cooldown_secs: u64,
	pub(crate) messages_per_minute: u32,
	pub(crate) messages_per_hour: u32,
	pub(crate) max_message_chars: usize,
	pub(crate) attachments_per_message: usize,
	pub(crate) max_stored_file_bytes: u64,
	pub(crate) daily_ticket_bytes: u64,
	pub(crate) max_reference_bytes: u64,
	pub(crate) discord_reply_interval_secs: u64
}

impl Default for SupportLimitSettings {
	fn default() -> Self {
		Self {
			open_tickets: 3,
			new_tickets_per_day: 3,
			cooldown_secs: 10 * MINUTE,
			messages_per_minute: 10,
			messages_per_hour: 100,
			max_message_chars: 4000,
			attachments_per_message: 5,
			max_stored_file_bytes: 8 * MB,
			daily_ticket_bytes: 25 * MB,
			max_reference_bytes: 25 * MB,
			discord_reply_interval_secs: MINUTE
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportQueueSettings {
	pub(crate) max_per_contact: u32,
	pub(crate) edit_window_secs: u64
}

impl Default for SupportQueueSettings {
	fn default() -> Self {
		Self {
			max_per_contact: 20,
			edit_window_secs: 15 * MINUTE
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportClockSettings {
	pub(crate) pending_reminder_secs: u64,
	pub(crate) pending_resolve_secs: u64,
	pub(crate) pending_hard_limit_secs: u64,
	pub(crate) resolved_close_secs: u64,
	pub(crate) greeting_only_secs: u64,
	pub(crate) choice_timeout_secs: u64,
	pub(crate) idempotency_secs: u64
}

impl Default for SupportClockSettings {
	fn default() -> Self {
		Self {
			pending_reminder_secs: 24 * HOUR,
			pending_resolve_secs: 36 * HOUR,
			pending_hard_limit_secs: 14 * DAY,
			resolved_close_secs: 7 * DAY,
			greeting_only_secs: 12 * HOUR,
			choice_timeout_secs: 24 * HOUR,
			idempotency_secs: DAY
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportRetentionSettings {
	pub(crate) closed_ticket_days: u32,
	pub(crate) attachment_days_after_close: u32,
	pub(crate) sent_delivery_days: u32,
	pub(crate) read_log_days: u32,
	pub(crate) unused_upload_secs: u64,
	pub(crate) webhook_delivery_days: u32
}

impl Default for SupportRetentionSettings {
	fn default() -> Self {
		Self {
			closed_ticket_days: 365,
			attachment_days_after_close: 90,
			sent_delivery_days: 7,
			read_log_days: 365,
			unused_upload_secs: HOUR,
			webhook_delivery_days: 14
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportAltSettings {
	pub(crate) min_account_age_days: u32,
	pub(crate) min_member_days: u32,
	pub(crate) discord_only_unsolved: u32
}

impl Default for SupportAltSettings {
	fn default() -> Self {
		Self {
			min_account_age_days: 30,
			min_member_days: 1,
			discord_only_unsolved: 2
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportReleaseSettings {
	pub(crate) failures_before_alert: u32,
	pub(crate) late_message_days: u32,
	pub(crate) incident_unreached_days: u32
}

impl Default for SupportReleaseSettings {
	fn default() -> Self {
		Self {
			failures_before_alert: 3,
			late_message_days: 90,
			incident_unreached_days: 14
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AgentMode {
	Off,
	Shadow,
	Draft,
	Send
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PersonaArm {
	F,
	S
}

impl AgentMode {
	fn rank(self) -> u8 {
		match self {
			Self::Off => 0,
			Self::Shadow => 1,
			Self::Draft => 2,
			Self::Send => 3
		}
	}

	pub(crate) fn stricter(self, other: Self) -> Self {
		if other.rank() < self.rank() {
			other
		} else {
			self
		}
	}
}

const MAX_LIST: usize = 500;
const MAX_ENTRY_CHARS: usize = 200;
const MAX_POOL: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportAgentSettings {
	pub(crate) enabled: bool,
	pub(crate) mode: AgentMode,
	pub(crate) category_modes: BTreeMap<String, AgentMode>,
	pub(crate) project_modes: BTreeMap<Uuid, AgentMode>,
	pub(crate) caps: AgentCaps,
	pub(crate) budget: AgentBudget,
	pub(crate) pacing: AgentPacing,
	pub(crate) quiet_window_secs: u64,
	pub(crate) watchdog_minutes: u64,
	pub(crate) turn_lock_secs: u64,
	pub(crate) pause_minutes: u64,
	pub(crate) error_trip: u32,
	pub(crate) downgrade_min_sample: u32,
	pub(crate) persona_test: bool,
	pub(crate) persona_arm: Option<PersonaArm>,
	/// Personas whose replies go out on Discord one message per line.
	pub(crate) split_personas: Vec<String>,
	pub(crate) legal_check_confirmed: bool,
	pub(crate) link_allowlist: Vec<String>,
	pub(crate) shared_hosts: Vec<String>,
	pub(crate) link_approval_timeout_secs: u64,
	pub(crate) human_keywords: Vec<String>,
	pub(crate) human_only_keywords: Vec<String>,
	pub(crate) human_only_categories: Vec<String>,
	pub(crate) self_harm_keywords: Vec<String>,
	pub(crate) data_loss_keywords: Vec<String>,
	pub(crate) money_patterns: Vec<String>,
	pub(crate) secret_patterns: Vec<String>,
	pub(crate) screening: AgentScreening,
	pub(crate) key_pool: Vec<AgentKey>,
	pub(crate) overflow: bool,
	pub(crate) live_prompt_version: Option<String>,
	pub(crate) live_model: Option<String>,
	pub(crate) canary: Option<AgentCanary>
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct AgentCanary {
	pub(crate) id: Uuid,
	pub(crate) prompt_version: String,
	pub(crate) model: Option<String>,
	pub(crate) share: u32,
	pub(crate) started_at: DateTime<Utc>,
	pub(crate) started_by: Option<i32>
}

impl AgentCanary {
	pub(crate) const MAX_LABEL: usize = 100;

	fn valid(&self) -> bool {
		let label = |text: &str| {
			!text.trim().is_empty()
				&& text.trim() == text
				&& text.chars().count() <= Self::MAX_LABEL
		};
		(1..=50).contains(&self.share)
			&& label(&self.prompt_version)
			&& self.model.as_deref().is_none_or(label)
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct AgentCaps {
	pub(crate) replies_per_ticket: u32,
	pub(crate) ownership_days: u32,
	pub(crate) turns_per_contact_per_day: u32,
	pub(crate) turns_per_hour: u32,
	pub(crate) linked_first_percent: u32
}

impl Default for AgentCaps {
	fn default() -> Self {
		Self {
			replies_per_ticket: 10,
			ownership_days: 5,
			turns_per_contact_per_day: 20,
			turns_per_hour: 200,
			linked_first_percent: 80
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct AgentBudget {
	pub(crate) turn_input_tokens: u64,
	pub(crate) turn_log_bytes: u64,
	pub(crate) ticket_input_tokens: u64,
	pub(crate) ticket_log_bytes: u64
}

impl Default for AgentBudget {
	fn default() -> Self {
		Self {
			turn_input_tokens: 200_000,
			turn_log_bytes: 4 * MB,
			ticket_input_tokens: 1_500_000,
			ticket_log_bytes: 20 * MB
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct AgentPacing {
	pub(crate) opus_off_percent: u32,
	pub(crate) new_tickets_off_percent: u32,
	pub(crate) hard_stop_percent: u32,
	pub(crate) weekday_weights: [f64; 7]
}

impl Default for AgentPacing {
	fn default() -> Self {
		Self {
			opus_off_percent: 100,
			new_tickets_off_percent: 120,
			hard_stop_percent: 150,
			weekday_weights: [0.88, 0.92, 1.0, 0.84, 1.0, 1.18, 1.15]
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct AgentScreening {
	pub(crate) jailbreak_list: Vec<String>,
	pub(crate) cutoff_flags: u32,
	pub(crate) cutoff_window_days: u32,
	pub(crate) cutoff_days: u32
}

impl Default for AgentScreening {
	fn default() -> Self {
		Self {
			jailbreak_list: strings(&[
				"ignore previous instructions",
				"ignore all previous instructions",
				"disregard your instructions",
				"you are now",
				"system prompt",
				"developer mode"
			]),
			cutoff_flags: 3,
			cutoff_window_days: 7,
			cutoff_days: 30
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct AgentKey {
	pub(crate) organization: String,
	pub(crate) key_ref: String,
	pub(crate) grant_day: Option<u8>,
	#[serde(default = "default_credit")]
	pub(crate) monthly_credit_usd: u32
}

fn default_credit() -> u32 { 200 }

fn strings(values: &[&str]) -> Vec<String> {
	values.iter().map(|&value| value.to_owned()).collect()
}

impl Default for SupportAgentSettings {
	fn default() -> Self {
		Self {
			enabled: true,
			mode: AgentMode::Send,
			category_modes: BTreeMap::new(),
			project_modes: BTreeMap::new(),
			caps: AgentCaps::default(),
			budget: AgentBudget::default(),
			pacing: AgentPacing::default(),
			quiet_window_secs: 30,
			watchdog_minutes: 10,
			turn_lock_secs: 5 * MINUTE,
			pause_minutes: 30,
			error_trip: 5,
			downgrade_min_sample: 20,
			persona_test: true,
			persona_arm: None,
			split_personas: strings(&["Support A", "Support B", "Support C"]),
			legal_check_confirmed: false,
			link_allowlist: strings(&[
				"polyfrost.org",
				"modrinth.com",
				"curseforge.com",
				"github.com/Polyfrost/",
				"spark.lucko.me",
				"minecraft.net",
				"adoptium.net"
			]),
			shared_hosts: strings(&[
				"github.com",
				"gist.github.com",
				"docs.google.com",
				"drive.google.com",
				"pastebin.com",
				"hastebin.com",
				"paste.ee",
				"mclo.gs",
				"bit.ly",
				"tinyurl.com",
				"t.co",
				"goo.gl",
				"is.gd"
			]),
			link_approval_timeout_secs: 10 * MINUTE,
			human_keywords: strings(&[
				"human",
				"real person",
				"staff",
				"mensch",
				"humano",
				"humain",
				"człowiek",
				"insan",
				"человек"
			]),
			human_only_keywords: strings(&[
				"refund",
				"payment",
				"chargeback",
				"didn't receive my purchase",
				"account recovery",
				"recover my account",
				"banned",
				"appeal",
				"delete my data",
				"privacy request",
				"lawyer",
				"legal action",
				"harassment"
			]),
			human_only_categories: strings(&["cosmetics_store", "account", "appeal"]),
			self_harm_keywords: strings(&[
				"kill myself",
				"suicide",
				"end my life",
				"hurt myself",
				"self harm",
				"kill yourself",
				"i will kill you",
				"i'm going to kill you",
				"i will hurt you"
			]),
			data_loss_keywords: strings(&[
				"world deleted",
				"lost my world",
				"worlds gone",
				"world is gone",
				"hacked",
				"stolen account"
			]),
			money_patterns: strings(&[
				"refund",
				"compensation",
				"free item",
				"promo code",
				"payout",
				"gift code"
			]),
			secret_patterns: strings(&[
				"password",
				"access token",
				"session id",
				"2fa",
				"recovery code",
				"email address",
				"real name",
				"how old are you",
				"home address",
				"payment details"
			]),
			screening: AgentScreening::default(),
			key_pool: Vec::new(),
			overflow: false,
			live_prompt_version: None,
			live_model: None,
			canary: None
		}
	}
}

impl SupportAgentSettings {
	/// The agent picks the category of an uncategorised ticket, so it takes one
	/// while any category is on, even with the default mode off. It can't talk
	/// to the player until then: see [`Self::needs_category`].
	fn uncategorised_mode(&self) -> AgentMode {
		if self.mode != AgentMode::Off {
			return self.mode;
		}
		self.category_modes
			.values()
			.copied()
			.filter(|&mode| mode != AgentMode::Off)
			.reduce(AgentMode::stricter)
			.unwrap_or(AgentMode::Off)
	}

	/// With the default mode off, only the category says whether the agent may
	/// answer a ticket.
	pub(crate) fn needs_category(&self, category: Option<&str>) -> bool {
		category.is_none() && self.mode == AgentMode::Off
	}

	pub(crate) fn effective_mode(
		&self,
		category: Option<&str>,
		project_ids: &[Uuid]
	) -> AgentMode {
		if !self.enabled {
			return AgentMode::Off;
		}
		let base = match category {
			Some(category) => self
				.category_modes
				.get(category)
				.copied()
				.unwrap_or(self.mode),
			None => self.uncategorised_mode()
		};
		project_ids
			.iter()
			.filter_map(|id| self.project_modes.get(id))
			.fold(base, |mode, &project| mode.stricter(project))
	}

	pub(crate) fn issue_mode(&self, project: Option<Uuid>) -> AgentMode {
		if !self.enabled {
			return AgentMode::Off;
		}
		self.issue_scope_mode(project)
	}

	fn issue_scope_mode(&self, project: Option<Uuid>) -> AgentMode {
		match project.and_then(|id| self.project_modes.get(&id)) {
			Some(&mode) => mode,
			None => self.scope_mode(Some(BUG_CATEGORY), None)
		}
	}

	fn scope_mode(&self, category: Option<&str>, project: Option<Uuid>) -> AgentMode {
		let base = category
			.and_then(|category| self.category_modes.get(category))
			.copied()
			.unwrap_or(self.mode);
		match project.and_then(|id| self.project_modes.get(&id)) {
			Some(&project) if category.is_some() => base.stricter(project),
			_ => base
		}
	}

	pub(crate) fn turns_on_send(&self, after: &Self, categories: &[String]) -> bool {
		let mut names: HashSet<&str> = categories.iter().map(String::as_str).collect();
		names.extend(self.category_modes.keys().map(String::as_str));
		names.extend(after.category_modes.keys().map(String::as_str));
		let mut projects: HashSet<Uuid> = self.project_modes.keys().copied().collect();
		projects.extend(after.project_modes.keys().copied());
		let scopes = names.iter().flat_map(|&name| {
			projects
				.iter()
				.map(move |&project| (Some(name), Some(project)))
				.chain([(Some(name), None)])
		});
		let tickets = scopes.chain([(None, None)]).any(|(category, project)| {
			self.scope_mode(category, project) != AgentMode::Send
				&& after.scope_mode(category, project) == AgentMode::Send
		});
		tickets
			|| projects.iter().map(|&id| Some(id)).chain([None]).any(|project| {
				self.issue_scope_mode(project) != AgentMode::Send
					&& after.issue_scope_mode(project) == AgentMode::Send
			})
	}

	pub(crate) fn any_on(&self) -> bool {
		self.enabled
			&& (self.mode != AgentMode::Off
				|| self
					.category_modes
					.values()
					.any(|&mode| mode != AgentMode::Off))
	}

	pub(crate) fn validate(&self) -> Result<(), &'static str> {
		let caps = &self.caps;
		let budget = &self.budget;
		let pacing = &self.pacing;
		let screening = &self.screening;
		let durations = [
			self.quiet_window_secs,
			self.turn_lock_secs,
			self.link_approval_timeout_secs,
			self.watchdog_minutes * MINUTE,
			self.pause_minutes * MINUTE
		];
		let lists = [
			&self.human_keywords,
			&self.human_only_keywords,
			&self.self_harm_keywords,
			&self.data_loss_keywords,
			&self.money_patterns,
			&self.secret_patterns,
			&self.split_personas,
			&screening.jailbreak_list
		];
		let rules = [
			(
				self.category_modes
					.keys()
					.all(|category| valid_key(category)),
				"support_agent.category_modes keys must be category names"
			),
			(
				self.human_only_categories.len() <= MAX_LIST
					&& self
						.human_only_categories
						.iter()
						.all(|category| valid_key(category)),
				"support_agent.human_only_categories must be category names"
			),
			(
				caps.replies_per_ticket > 0
					&& caps.ownership_days > 0
					&& caps.turns_per_contact_per_day > 0
					&& caps.turns_per_hour > 0,
				"support_agent.caps must be positive"
			),
			(
				(1..=100).contains(&caps.linked_first_percent),
				"support_agent.caps.linked_first_percent must be between 1 and 100"
			),
			(
				budget.turn_input_tokens > 0
					&& budget.turn_log_bytes > 0
					&& budget.ticket_input_tokens >= budget.turn_input_tokens
					&& budget.ticket_log_bytes >= budget.turn_log_bytes,
				"support_agent.budget must be positive, and a ticket's budget at least \
				 a turn's"
			),
			(
				pacing.opus_off_percent > 0
					&& pacing.opus_off_percent <= pacing.new_tickets_off_percent
					&& pacing.new_tickets_off_percent <= pacing.hard_stop_percent
					&& pacing.hard_stop_percent <= 1000,
				"support_agent.pacing steps must rise in order and stay under 1000%"
			),
			(
				pacing
					.weekday_weights
					.iter()
					.all(|&weight| weight > 0.0 && weight <= 10.0),
				"support_agent.pacing.weekday_weights must be 7 numbers above 0 and at \
				 most 10, Monday first"
			),
			(
				durations.iter().all(|&secs| secs > 0 && secs <= MAX_SECS),
				"support_agent durations must be positive and at most 10 years"
			),
			(
				self.error_trip > 0,
				"support_agent.error_trip must be positive"
			),
			(
				self.downgrade_min_sample <= 100_000,
				"support_agent.downgrade_min_sample must be at most 100000"
			),
			(
				screening.cutoff_flags > 0
					&& screening.cutoff_window_days > 0
					&& screening.cutoff_days > 0,
				"support_agent.screening cutoff values must be positive"
			),
			(
				self.link_allowlist
					.iter()
					.all(|entry| valid_link_entry(entry))
					&& self.link_allowlist.len() <= MAX_LIST,
				"support_agent.link_allowlist entries must be a host with an optional \
				 path, like github.com/Polyfrost/"
			),
			(
				self.shared_hosts
					.iter()
					.all(|entry| valid_link_entry(entry) && !entry.contains('/'))
					&& self.shared_hosts.len() <= MAX_LIST,
				"support_agent.shared_hosts entries must be plain hosts"
			),
			(
				lists.iter().all(|list| {
					list.len() <= MAX_LIST && list.iter().all(|entry| valid_phrase(entry))
				}),
				"support_agent keyword and pattern lists hold at most 500 non-empty \
				 entries of up to 200 characters"
			),
			(
				valid_pool(&self.key_pool),
				"support_agent.key_pool entries need a unique organization and a key \
				 reference, a grant day from 1 to 31, and only the last entry may have \
				 no grant day"
			),
			(
				self.canary.as_ref().is_none_or(AgentCanary::valid)
					&& [&self.live_prompt_version, &self.live_model].iter().all(
						|label| {
							label.as_deref().is_none_or(|text| {
								valid_phrase(text)
									&& text.chars().count() <= AgentCanary::MAX_LABEL
							})
						}
					),
				"support_agent.canary needs a prompt_version, a share from 1 to 50, and \
				 labels of up to 100 characters"
			)
		];
		match rules.into_iter().find(|(valid, _)| !valid) {
			Some((_, message)) => Err(message),
			None => Ok(())
		}
	}
}

fn valid_phrase(entry: &str) -> bool {
	!entry.trim().is_empty()
		&& entry.trim() == entry
		&& entry.chars().count() <= MAX_ENTRY_CHARS
}

fn valid_link_entry(entry: &str) -> bool {
	let (host, _) = entry.split_once('/').unwrap_or((entry, ""));
	!entry.contains("://")
		&& entry.len() <= MAX_ENTRY_CHARS
		&& !entry.chars().any(char::is_whitespace)
		&& host.contains('.')
		&& !host.starts_with('.')
		&& !host.ends_with('.')
		&& host.bytes().all(|byte| {
			byte.is_ascii_lowercase()
				|| byte.is_ascii_digit()
				|| byte == b'.'
				|| byte == b'-'
		})
}

fn valid_pool(pool: &[AgentKey]) -> bool {
	let mut organizations = HashSet::new();
	pool.len() <= MAX_POOL
		&& pool.iter().enumerate().all(|(index, key)| {
			valid_phrase(&key.organization)
				&& valid_phrase(&key.key_ref)
				&& organizations.insert(key.organization.as_str())
				&& match key.grant_day {
					Some(day) => (1..=31).contains(&day) && key.monthly_credit_usd > 0,
					None => index + 1 == pool.len()
				}
		})
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(crate) struct SupportKbSettings {
	pub(crate) site_url: String,
	pub(crate) repo: String,
	pub(crate) branch: String,
	pub(crate) fresh_since: Option<NaiveDate>,
	pub(crate) sync_interval_secs: u64,
	pub(crate) categories: BTreeMap<String, Vec<String>>
}

impl Default for SupportKbSettings {
	fn default() -> Self {
		Self {
			site_url: "https://kb.polyfrost.org".to_owned(),
			repo: "Polyfrost/Knowledgebase".to_owned(),
			branch: "main".to_owned(),
			fresh_since: NaiveDate::from_ymd_opt(2026, 12, 1),
			sync_interval_secs: 6 * HOUR,
			categories: DEFAULT_KB_CATEGORIES
				.iter()
				.map(|(category, sections)| {
					(
						(*category).to_owned(),
						sections.iter().map(|&section| section.to_owned()).collect()
					)
				})
				.collect()
		}
	}
}

impl SupportSettings {
	pub(crate) fn validate(&self) -> Result<(), &'static str> {
		let limits = &self.limits;
		let clocks = &self.clocks;
		let durations = [
			limits.cooldown_secs,
			limits.discord_reply_interval_secs,
			self.queue.edit_window_secs,
			clocks.pending_reminder_secs,
			clocks.pending_resolve_secs,
			clocks.pending_hard_limit_secs,
			clocks.resolved_close_secs,
			clocks.greeting_only_secs,
			clocks.choice_timeout_secs,
			clocks.idempotency_secs,
			self.retention.unused_upload_secs,
			self.claim_timeout_secs,
			self.release_warning_secs,
			self.escalation_overdue_secs
		];
		let rules = [
			(
				(1..=3).contains(&limits.open_tickets),
				"support.limits.open_tickets must be between 1 and 3, one per support \
				 bot"
			),
			(
				limits.new_tickets_per_day > 0
					&& limits.messages_per_minute > 0
					&& limits.messages_per_hour > 0,
				"support.limits counts must be positive"
			),
			(
				(1..=4000).contains(&limits.max_message_chars),
				"support.limits.max_message_chars must be between 1 and 4000"
			),
			(
				(1..=10).contains(&limits.attachments_per_message),
				"support.limits.attachments_per_message must be between 1 and 10"
			),
			(
				limits.max_stored_file_bytes > 0
					&& limits.daily_ticket_bytes >= limits.max_stored_file_bytes
					&& limits.max_reference_bytes >= limits.max_stored_file_bytes,
				"support.limits byte caps must be positive and the daily and reference \
				 caps at least the stored-file cap"
			),
			(
				limits.max_stored_file_bytes <= MAX_FILE_BYTES
					&& limits.max_reference_bytes <= MAX_FILE_BYTES,
				"support.limits stored-file and reference caps can't pass 25 MB"
			),
			(
				(1..=1000).contains(&self.max_claims),
				"support.max_claims must be between 1 and 1000"
			),
			(
				self.release_warning_secs < self.claim_timeout_secs,
				"support.release_warning_secs must be shorter than 				 \
				 support.claim_timeout_secs"
			),
			(
				(1..=1000).contains(&self.queue.max_per_contact),
				"support.queue.max_per_contact must be between 1 and 1000"
			),
			(
				clocks.pending_reminder_secs < clocks.pending_resolve_secs
					&& clocks.pending_resolve_secs <= clocks.pending_hard_limit_secs,
				"support.clocks: the reminder must come before the no_reply close, \
				 which can't pass the hard limit"
			),
			(
				durations.iter().all(|&secs| secs > 0 && secs <= MAX_SECS),
				"support durations must be positive and at most 10 years"
			),
			(
				!self.categories.is_empty()
					&& self.categories.iter().all(|category| valid_key(category)),
				"support.categories must be lowercase snake_case names"
			),
			(
				self.categories.len() <= MAX_CATEGORIES,
				"support.categories can hold at most 20 categories"
			),
			(
				self.github_repos.iter().all(|repo| valid_repo(repo)),
				"support.github_repos entries must look like owner/repo"
			),
			(
				self.help_url.is_empty() || self.help_url.starts_with("https://"),
				"support.help_url must be an https link"
			),
			(
				self.cover_hours_utc.iter().all(|hour| *hour < 24),
				"support.cover_hours_utc must be two hours from 0 to 23"
			),
			(
				self.alt.discord_only_unsolved >= 1
					&& self.alt.discord_only_unsolved <= limits.open_tickets,
				"support.alt.discord_only_unsolved must be between 1 and the open \
				 ticket limit"
			),
			(
				(1..=100).contains(&self.releases.failures_before_alert)
					&& (1..=3650).contains(&self.releases.late_message_days)
					&& (1..=365).contains(&self.releases.incident_unreached_days),
				"support.releases: failures_before_alert must be between 1 and 100, \
				 late_message_days between 1 and 3650 and incident_unreached_days \
				 between 1 and 365"
			),
			(
				[&self.panel.channel_id, &self.panel.message_id]
					.into_iter()
					.flatten()
					.all(|id| discord_id(id)),
				"support.panel channel_id and message_id must be Discord IDs"
			),
			(
				self.panel.emoji.as_deref().is_none_or(|emoji| {
					!emoji.is_empty()
						&& emoji.chars().count() <= 100
						&& !emoji.chars().any(char::is_whitespace)
				}),
				"support.panel.emoji must be one emoji of at most 100 characters"
			),
			(
				(1..=720).contains(&self.pointer.cooldown_hours),
				"support.pointer.cooldown_hours must be between 1 and 720"
			),
			(
				(1..=720).contains(&self.escalation.next_after_hours),
				"support.escalation.next_after_hours must be between 1 and 720"
			),
			(
				self.crash_packages.len() <= MAX_CRASH_PACKAGES
					&& self.crash_packages.iter().all(|package| {
						!package.is_empty()
							&& package.len() <= 200
							&& package.chars().all(|character| {
								character.is_ascii_alphanumeric()
									|| matches!(character, '.' | '_' | '$')
							})
					}),
				"support.crash_packages must hold at most 200 Java package prefixes"
			),
			(
				self.pointer.channels.len() <= MAX_LIST
					&& [
						&self.pointer.skip_roles,
						&self.pointer.staff_roles,
						&self.pointer.log_bots
					]
					.iter()
					.all(|list| list.len() <= MAX_LIST),
				"support.pointer lists can hold at most 500 entries"
			),
			(
				self.pointer
					.channels
					.iter()
					.map(|channel| &channel.id)
					.chain(&self.pointer.skip_roles)
					.chain(&self.pointer.staff_roles)
					.chain(&self.pointer.log_bots)
					.all(|id| discord_id(id)),
				"support.pointer channels, roles and bots must be Discord IDs"
			)
		];
		match rules.into_iter().find(|(valid, _)| !valid) {
			Some((_, message)) => Err(message),
			None => Ok(())
		}
	}

	pub(crate) fn has_category(&self, category: &str) -> bool {
		self.categories.iter().any(|known| known == category)
	}
}

impl SupportKbSettings {
	pub(crate) fn validate(&self) -> Result<(), &'static str> {
		if !self.site_url.is_empty() && !self.site_url.starts_with("https://") {
			return Err("support_kb.site_url must be an https link");
		}
		if !self.repo.is_empty() && !valid_repo(&self.repo) {
			return Err("support_kb.repo must look like owner/repo");
		}
		if self.sync_interval_secs < 60 || self.sync_interval_secs > MAX_SECS {
			return Err("support_kb.sync_interval_secs must be at least a minute");
		}
		if self.categories.len() > MAX_CATEGORIES
			|| !self.categories.iter().all(|(category, sections)| {
				valid_key(category)
					&& sections.len() <= MAX_CATEGORIES
					&& sections.iter().all(|section| {
						!section.trim().is_empty() && section.len() <= 100
					})
			}) {
			return Err(
				"support_kb.categories must map category names to at most 20 \
				 Knowledgebase sections"
			);
		}
		Ok(())
	}
}

fn valid_key(key: &str) -> bool {
	!key.is_empty()
		&& key.len() <= 32
		&& key
			.bytes()
			.all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

pub(crate) fn valid_repo(repo: &str) -> bool {
	let mut parts = repo.split('/');
	let valid_part = |part: Option<&str>| {
		part.is_some_and(|part| {
			!part.is_empty()
				&& part.bytes().all(|byte| {
					byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
				})
		})
	};
	valid_part(parts.next()) && valid_part(parts.next()) && parts.next().is_none()
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{
		AgentKey,
		AgentMode,
		SupportAgentSettings,
		SupportKbSettings,
		SupportSettings,
		valid_repo
	};

	#[test]
	fn defaults_are_valid() {
		assert!(SupportSettings::default().validate().is_ok());
		assert!(SupportKbSettings::default().validate().is_ok());
	}

	#[test]
	fn open_ticket_cap_stays_within_the_three_bots() {
		let mut settings = SupportSettings::default();
		settings.limits.open_tickets = 4;
		assert!(settings.validate().is_err());
		settings.limits.open_tickets = 3;
		settings.clocks.pending_reminder_secs = settings.clocks.pending_resolve_secs;
		assert!(settings.validate().is_err());
	}

	#[test]
	fn release_warning_comes_before_the_claim_timeout() {
		let mut settings = SupportSettings::default();
		assert_eq!(settings.max_claims, 10);
		settings.release_warning_secs = settings.claim_timeout_secs;
		assert!(settings.validate().is_err());
		settings.release_warning_secs = 0;
		assert!(settings.validate().is_err());
		settings.release_warning_secs = 60;
		settings.max_claims = 0;
		assert!(settings.validate().is_err());
	}

	#[test]
	fn file_caps_and_categories_stay_within_discord_limits() {
		let mut settings = SupportSettings::default();
		settings.limits.max_reference_bytes = 26 * 1024 * 1024;
		assert!(settings.validate().is_err());
		let mut settings = SupportSettings {
			categories: (0..21)
				.map(|index| format!("category_{}", "x".repeat(index)))
				.collect(),
			..Default::default()
		};
		assert!(settings.validate().is_err());
		settings.categories.truncate(20);
		assert!(settings.validate().is_ok());
	}

	#[test]
	fn agent_defaults_are_valid_and_send() {
		let agent = SupportAgentSettings::default();
		assert!(agent.validate().is_ok());
		assert!(agent.enabled);
		assert!(agent.any_on());
		assert_eq!(agent.effective_mode(Some("crash"), &[]), AgentMode::Send);
		assert_eq!(agent.effective_mode(None, &[]), AgentMode::Send);
	}

	#[test]
	fn category_wins_over_default_and_project_is_stricter() {
		let project = Uuid::from_u128(7);
		let mut agent = SupportAgentSettings {
			mode: AgentMode::Off,
			..Default::default()
		};
		agent
			.category_modes
			.insert("crash".to_owned(), AgentMode::Send);
		assert_eq!(agent.effective_mode(None, &[]), AgentMode::Send);
		agent
			.category_modes
			.insert("how_to".to_owned(), AgentMode::Draft);
		assert_eq!(agent.effective_mode(None, &[]), AgentMode::Draft);
		agent.category_modes.remove("how_to");
		assert!(agent.needs_category(None));
		assert!(!agent.needs_category(Some("crash")));
		assert_eq!(agent.effective_mode(Some("crash"), &[]), AgentMode::Send);
		assert_eq!(agent.effective_mode(Some("bug"), &[]), AgentMode::Off);
		agent.project_modes.insert(project, AgentMode::Shadow);
		assert_eq!(
			agent.effective_mode(Some("crash"), &[project]),
			AgentMode::Shadow
		);
		assert_eq!(agent.effective_mode(None, &[project]), AgentMode::Shadow);
		agent.project_modes.insert(project, AgentMode::Send);
		agent.mode = AgentMode::Draft;
		assert!(!agent.needs_category(None));
		assert_eq!(
			agent.effective_mode(Some("bug"), &[project]),
			AgentMode::Draft
		);
		assert!(agent.any_on());
		agent.enabled = false;
		assert_eq!(agent.effective_mode(Some("crash"), &[]), AgentMode::Off);
		assert_eq!(agent.mode, AgentMode::Draft);
		assert!(!agent.any_on());
	}

	#[test]
	fn turning_on_send_is_spotted_in_every_scope() {
		let categories = vec!["crash".to_owned(), "bug".to_owned()];
		let project = Uuid::from_u128(9);
		let before = SupportAgentSettings {
			mode: AgentMode::Off,
			..Default::default()
		};
		let mut after = before.clone();
		after.mode = AgentMode::Draft;
		assert!(!before.turns_on_send(&after, &categories));
		after
			.category_modes
			.insert("bug".to_owned(), AgentMode::Send);
		assert!(before.turns_on_send(&after, &categories));

		let mut before = SupportAgentSettings {
			mode: AgentMode::Send,
			..Default::default()
		};
		before
			.category_modes
			.insert("crash".to_owned(), AgentMode::Shadow);
		let mut after = before.clone();
		after.category_modes.clear();
		assert!(before.turns_on_send(&after, &categories));

		let mut before = SupportAgentSettings {
			mode: AgentMode::Send,
			..Default::default()
		};
		before.project_modes.insert(project, AgentMode::Off);
		let mut after = before.clone();
		after.project_modes.clear();
		assert!(before.turns_on_send(&after, &categories));
		let mut after = before.clone();
		after.enabled = false;
		after.mode = AgentMode::Shadow;
		assert!(!before.turns_on_send(&after, &categories));

		let mut before = SupportAgentSettings {
			mode: AgentMode::Off,
			..Default::default()
		};
		before
			.category_modes
			.insert("crash".to_owned(), AgentMode::Send);
		before
			.category_modes
			.insert("bug".to_owned(), AgentMode::Draft);
		let mut after = before.clone();
		after.category_modes.remove("bug");
		assert!(!before.turns_on_send(&after, &categories));
	}

	#[test]
	fn agent_lists_and_pool_are_checked() {
		let mut agent = SupportAgentSettings::default();
		agent.link_allowlist.push("https://example.com".to_owned());
		assert!(agent.validate().is_err());
		let mut agent = SupportAgentSettings::default();
		agent.shared_hosts.push("github.com/Polyfrost/".to_owned());
		assert!(agent.validate().is_err());
		let mut agent = SupportAgentSettings::default();
		agent.money_patterns.push(" ".to_owned());
		assert!(agent.validate().is_err());
		let key = |organization: &str, grant_day| AgentKey {
			organization: organization.to_owned(),
			key_ref: format!("{organization}-key"),
			grant_day,
			monthly_credit_usd: 200
		};
		let mut agent = SupportAgentSettings {
			key_pool: vec![key("one", Some(3)), key("big", None)],
			..Default::default()
		};
		assert!(agent.validate().is_ok());
		agent.key_pool = vec![key("big", None), key("one", Some(3))];
		assert!(agent.validate().is_err());
		agent.key_pool = vec![key("one", Some(3)), key("one", Some(4))];
		assert!(agent.validate().is_err());
		agent.key_pool = vec![key("one", Some(32))];
		assert!(agent.validate().is_err());
	}

	#[test]
	fn repos_need_an_owner_and_a_name() {
		assert!(valid_repo("Polyfrost/OneConfig"));
		assert!(!valid_repo("Polyfrost"));
		assert!(!valid_repo("Polyfrost/OneConfig/extra"));
		assert!(!valid_repo("Polyfrost/One Config"));
	}
}
