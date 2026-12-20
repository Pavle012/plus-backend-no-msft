use std::time::Duration;

use entities::prelude::*;
use moka::future::Cache;
use reqwest::Client;
use sea_orm::DatabaseConnection;
use tokio::{
	sync::mpsc::{Receiver, Sender, channel},
	time::{MissedTickBehavior, interval, sleep},
};
use tracing::warn;
use uuid::Uuid;

use super::mojang::is_account;
use crate::database::DatabaseUserExt;

/// Mojang allows about 200 lookups per address every 2 minutes.
const ASK_EVERY: Duration = Duration::from_millis(700);
const BACK_OFF: Duration = Duration::from_secs(60);
const MAX_WAITING: usize = 50_000;
/// Servers make up uuids for their NPCs, so the answer is kept either way.
const ANSWER_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_ANSWERS: u64 = 200_000;

/// Players met in lobbies. Clients could send any uuid, so only those Mojang
/// has an account for become users, ones who never logged in.
#[derive(Debug)]
pub(in crate::api) struct SeenPlayers {
	waiting: Sender<Uuid>,
	asked: Cache<Uuid, ()>,
}

impl SeenPlayers {
	pub(in crate::api) fn spawn(database: DatabaseConnection, client: Client) -> Self {
		let (seen, waiting) = Self::new(MAX_WAITING);
		tokio::spawn(save_accounts(database, client, waiting, seen.asked.clone()));
		seen
	}

	fn new(max_waiting: usize) -> (Self, Receiver<Uuid>) {
		let (tx, rx) = channel(max_waiting);
		let asked = Cache::builder()
			.max_capacity(MAX_ANSWERS)
			.time_to_live(ANSWER_TTL)
			.build();
		(Self { waiting: tx, asked }, rx)
	}

	/// Skipped while the queue is full, as whoever is around gets seen again.
	pub(in crate::api) async fn add(&self, player: Uuid) {
		if !self.asked.contains_key(&player) && self.waiting.try_send(player).is_ok() {
			self.asked.insert(player, ()).await;
		}
	}
}

async fn save_accounts(
	database: DatabaseConnection,
	client: Client,
	mut waiting: Receiver<Uuid>,
	asked: Cache<Uuid, ()>,
) {
	let mut turns = interval(ASK_EVERY);
	turns.set_missed_tick_behavior(MissedTickBehavior::Delay);
	while let Some(player) = waiting.recv().await {
		turns.tick().await;
		match is_account(&client, player).await {
			Ok(true) => {
				if let Err(error) = User::get_or_create(&database, player).await {
					warn!("Unable to save a player seen in a lobby: {error}");
					asked.invalidate(&player).await;
				}
			}
			Ok(false) => {}
			Err(error) => {
				warn!("Unable to check a uuid with Mojang: {error}");
				asked.invalidate(&player).await;
				sleep(BACK_OFF).await;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::SeenPlayers;

	#[tokio::test]
	async fn a_player_waits_once_and_is_taken_later_if_the_queue_was_full() {
		let (seen, mut waiting) = SeenPlayers::new(1);
		let [first, second] = [1, 2].map(Uuid::from_u128);
		seen.add(first).await;
		seen.add(second).await;
		assert_eq!(waiting.try_recv(), Ok(first));

		seen.add(first).await;
		assert!(waiting.try_recv().is_err());
		seen.add(second).await;
		assert_eq!(waiting.try_recv(), Ok(second));
	}
}
