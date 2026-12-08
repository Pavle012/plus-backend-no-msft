use schemars::JsonSchema;
use sea_orm::prelude::DateTimeWithTimeZone;
use serde::{Deserialize, Serialize};

use super::{daily::DailyRewards, requirements::Requirement, rewards::Reward};

/// Every kind of event. A new kind is a variant here and a module that turns
/// its settings into [`Slot`]s; claiming, listing and validation are shared.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum EventKind {
	DailyRewards(DailyRewards),
}

/// When an event runs. A side left out follows the rewards: the first opening
/// or the last closing.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub(super) struct Schedule {
	#[serde(default)]
	pub(super) starts_at: Option<DateTimeWithTimeZone>,
	#[serde(default)]
	pub(super) ends_at: Option<DateTimeWithTimeZone>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub(super) struct EventConfig {
	#[serde(default)]
	pub(super) schedule: Schedule,
	#[serde(flatten)]
	pub(super) kind: EventKind,
}

/// One reward a player can claim once, while it is open.
pub(super) struct Slot<'a> {
	/// Stable across edits: claims are recorded against it.
	pub(super) key: String,
	pub(super) opens_at: DateTimeWithTimeZone,
	pub(super) closes_at: DateTimeWithTimeZone,
	pub(super) reward: &'a Reward,
	/// All of them must be met to claim.
	pub(super) requirements: &'a [Requirement],
}

impl EventKind {
	pub(super) fn slots(&self) -> Vec<Slot<'_>> {
		match self {
			Self::DailyRewards(daily) => daily.slots(),
		}
	}
}

impl EventConfig {
	/// The event's start and end, or `None` when it has no rewards.
	pub(super) fn window(&self) -> Option<(DateTimeWithTimeZone, DateTimeWithTimeZone)> {
		let slots = self.kind.slots();
		let opens_at = slots.iter().map(|slot| slot.opens_at).min()?;
		let closes_at = slots.iter().map(|slot| slot.closes_at).max()?;

		Some((
			self.schedule.starts_at.unwrap_or(opens_at),
			self.schedule.ends_at.unwrap_or(closes_at),
		))
	}
}

impl Slot<'_> {
	/// Cut down to the event's window. One entirely outside it never opens.
	pub(super) fn within(
		mut self,
		starts_at: DateTimeWithTimeZone,
		ends_at: DateTimeWithTimeZone,
	) -> Self {
		self.opens_at = self.opens_at.max(starts_at).min(ends_at);
		self.closes_at = self.closes_at.min(ends_at);
		self
	}

	pub(super) fn ever_opens(&self) -> bool {
		self.opens_at < self.closes_at
	}
}
