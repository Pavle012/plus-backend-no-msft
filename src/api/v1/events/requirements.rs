use std::collections::HashMap;

use chrono::TimeDelta;
use entities::{
	friend_referral, game_sessions, group_messages, linked_account, play_session, prelude::*, relationships,
	sea_orm_active_enums::LinkProvider,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
	QuerySelect,
	prelude::DateTimeWithTimeZone,
};
use serde::{Deserialize, Serialize};

use crate::api::v0::social::invite_count;

/// Something a player has to do before claiming: reach `target` of what
/// `type` measures. Activity counts from when the reward opens.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub(super) struct Requirement {
	#[serde(flatten)]
	measure: Measure,
	target: u32,
}

/// Where the measured activity starts and ends.
type Window = (DateTimeWithTimeZone, DateTimeWithTimeZone);

/// What was already measured for a request's player. Lifetime measures have no
/// window.
pub(super) type Measured = HashMap<(Measure, Option<Window>), u32>;

/// What a requirement counts. New kinds of requirement are new variants.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Measure {
	/// Seconds in game; the launcher does not count.
	Playtime,
	/// Messages sent in DMs, groups or parties.
	ChatMessages,
	/// Friends the player has, best friends included, however long ago they
	/// were added.
	Friends,
	/// Players who used the player's referral code.
	Referrals,
	/// The same, however long ago they used it.
	TotalReferrals,
	/// Seconds spent hosting a world.
	HostWorld,
	/// 1 once an account on `provider` is linked, so its target is 1.
	LinkedAccount { provider: LinkProvider },
}

impl Measure {
	fn lifetime(&self) -> bool {
		match self {
			Self::Friends | Self::TotalReferrals | Self::LinkedAccount { .. } => true,
			Self::Playtime | Self::ChatMessages | Self::Referrals | Self::HostWorld => false,
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Progress {
	#[serde(flatten)]
	requirement: Requirement,
	/// Where the player is, in the same unit as `target`. Null for activity
	/// counted since the reward opened, unless it is open and unclaimed.
	current: Option<u32>,
	pub(super) met: bool,
}

impl Requirement {
	pub(super) fn validate(&self) -> Result<(), &'static str> {
		match self.measure {
			Measure::LinkedAccount { .. } if self.target != 1 => {
				Err("A linked account requirement's target is 1")
			}
			_ if self.target == 0 => Err("A requirement needs a target above zero"),
			_ => Ok(()),
		}
	}

	async fn current(
		&self,
		db: &impl ConnectionTrait,
		player_id: i32,
		window: Option<Window>,
	) -> Result<Option<u32>, DbErr> {
		let current = match (&self.measure, window) {
			(Measure::Playtime, Some((from, to))) => {
				let sessions = PlaySession::find()
					.filter(play_session::Column::PlayerId.eq(player_id))
					.filter(play_session::Column::StartedAt.lt(to))
					.filter(
						Condition::any()
							.add(play_session::Column::EndedAt.gt(from))
							.add(play_session::Column::LastHeartbeatAt.gt(from)),
					)
					.select_only()
					.column(play_session::Column::StartedAt)
					.column(play_session::Column::EndedAt)
					.column(play_session::Column::LastHeartbeatAt)
					.into_tuple::<(
						DateTimeWithTimeZone,
						Option<DateTimeWithTimeZone>,
						DateTimeWithTimeZone,
					)>()
					.all(db)
					.await?;
				seconds(
					sessions
						.into_iter()
						.map(|(started_at, ended_at, last_heartbeat_at)| {
							(started_at, ended_at.unwrap_or(last_heartbeat_at))
						})
						.collect(),
					from,
					to,
				)
			}
			(Measure::HostWorld, Some((from, to))) => {
				let sessions = GameSessions::find()
					.filter(game_sessions::Column::HostId.eq(player_id))
					.filter(game_sessions::Column::CreatedAt.lt(to))
					.filter(game_sessions::Column::ExpiresAt.gt(from))
					.all(db)
					.await?;
				seconds(
					sessions
						.into_iter()
						.map(|session| (session.created_at, session.expires_at))
						.collect(),
					from,
					to,
				)
			}
			(Measure::ChatMessages, Some((from, to))) => count(
				GroupMessages::find()
					.filter(group_messages::Column::SenderId.eq(player_id))
					.filter(group_messages::Column::SentAt.gte(from))
					.filter(group_messages::Column::SentAt.lt(to))
					.filter(group_messages::Column::DeletedAt.is_null())
					.filter(group_messages::Column::SentById.is_null())
					.count(db)
					.await?,
			),
			(Measure::Friends, _) => count(
				Relationships::find()
					.filter(
						Condition::any()
							.add(relationships::Column::UserAId.eq(player_id))
							.add(relationships::Column::UserBId.eq(player_id)),
					)
					.count(db)
					.await?,
			),
			(Measure::Referrals, Some((from, to))) => count(
				FriendReferral::find()
					.filter(friend_referral::Column::ReferrerId.eq(player_id))
					.filter(friend_referral::Column::CreatedAt.gte(from))
					.filter(friend_referral::Column::CreatedAt.lt(to))
					.count(db)
					.await?,
			),
			(Measure::TotalReferrals, _) => count(invite_count(db, player_id).await?),
			(Measure::LinkedAccount { provider }, _) => count(
				LinkedAccount::find()
					.filter(linked_account::Column::UserId.eq(player_id))
					.filter(linked_account::Column::Provider.eq(provider.clone()))
					.count(db)
					.await?,
			),
			(_, None) => return Ok(None),
		};

		Ok(Some(current))
	}
}

/// Each requirement with the player's progress. Activity since the reward
/// opened is measured between `from` and `to`, so only when a window is given.
pub(super) async fn progress(
	db: &impl ConnectionTrait,
	player_id: i32,
	requirements: &[Requirement],
	window: Option<Window>,
	measured: &mut Measured,
) -> Result<Vec<Progress>, DbErr> {
	let mut progress = Vec::with_capacity(requirements.len());
	for requirement in requirements {
		let key = (
			requirement.measure.clone(),
			window.filter(|_| !requirement.measure.lifetime()),
		);
		let current = match measured.get(&key) {
			Some(&current) => Some(current),
			None => {
				let current = requirement.current(db, player_id, window).await?;
				if let Some(current) = current {
					measured.insert(key, current);
				}
				current
			}
		};
		progress.push(Progress {
			requirement: requirement.clone(),
			current,
			met: current.is_some_and(|current| current >= requirement.target),
		});
	}

	Ok(progress)
}

fn count(rows: u64) -> u32 {
	u32::try_from(rows).unwrap_or(u32::MAX)
}

/// Seconds inside `from..to` that any span covers, overlaps counted once.
fn seconds(
	mut spans: Vec<(DateTimeWithTimeZone, DateTimeWithTimeZone)>,
	from: DateTimeWithTimeZone,
	to: DateTimeWithTimeZone,
) -> u32 {
	spans.sort_unstable();

	let mut covered = TimeDelta::zero();
	let mut reached = from;
	for (start, end) in spans {
		let start = start.max(reached);
		let end = end.min(to);
		if end > start {
			covered += end - start;
			reached = end;
		}
	}

	u32::try_from(covered.num_seconds()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
	use chrono::{NaiveDate, TimeDelta};

	use super::seconds;
	use crate::utils::time::start_of_day;

	#[test]
	fn overlapping_spans_count_once_and_are_clipped_to_the_window() {
		let from = start_of_day(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());
		let at = |minute| from + TimeDelta::minutes(minute);

		assert_eq!(seconds(vec![], from, at(60)), 0);
		assert_eq!(seconds(vec![(at(-30), at(10))], from, at(60)), 600, "started before");
		assert_eq!(seconds(vec![(at(50), at(90))], from, at(60)), 600, "still going");
		assert_eq!(
			seconds(vec![(at(20), at(40)), (at(0), at(30)), (at(25), at(26))], from, at(60)),
			2400,
			"overlaps",
		);
		assert_eq!(seconds(vec![(at(0), at(5)), (at(10), at(15))], from, at(60)), 600, "gaps");
	}
}
