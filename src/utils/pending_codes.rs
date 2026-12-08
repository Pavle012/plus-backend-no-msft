use std::{collections::VecDeque, future::ready, time::Duration};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use moka::{Entry, future::Cache, ops::compute::Op};
use rand::RngCore;

const MAX_PENDING: u64 = 100_000;

/// Single-use codes, at most `per_user` outstanding per user: issuing past
/// that revokes the oldest.
#[derive(Debug, Clone)]
pub(crate) struct PendingCodes<V: Clone + Send + Sync + 'static> {
	codes: Cache<String, V>,
	/// Each user's codes, oldest first.
	by_owner: Cache<i32, VecDeque<String>>,
	per_user: usize,
}

impl<V: Clone + Send + Sync + 'static> PendingCodes<V> {
	pub(crate) fn new(ttl: Duration, per_user: usize) -> Self {
		Self {
			codes: Cache::builder()
				.time_to_live(ttl)
				.max_capacity(MAX_PENDING)
				.build(),
			by_owner: Cache::builder()
				.time_to_live(ttl)
				.max_capacity(MAX_PENDING)
				.build(),
			per_user,
		}
	}

	pub(crate) async fn issue(&self, owner: i32, value: V) -> String {
		let mut bytes = [0u8; 32];
		rand::rng().fill_bytes(&mut bytes);
		let code = URL_SAFE_NO_PAD.encode(bytes);

		// Inserted before the update so a concurrent issue can always revoke it.
		self.codes.insert(code.clone(), value).await;

		let mut revoked = Vec::new();
		self.by_owner
			.entry(owner)
			.and_compute_with(|old| {
				let mut owned = old.map(Entry::into_value).unwrap_or_default();
				owned.push_back(code.clone());
				let excess = owned.len().saturating_sub(self.per_user);
				revoked.extend(owned.drain(..excess));
				ready(Op::Put(owned))
			})
			.await;
		for code in revoked {
			self.codes.invalidate(&code).await;
		}

		code
	}

	pub(crate) async fn redeem(&self, code: &str) -> Option<V> {
		self.codes.remove(code).await
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::PendingCodes;

	const TTL: Duration = Duration::from_secs(60);

	#[tokio::test]
	async fn issuing_again_revokes_the_previous_code() {
		let pending = PendingCodes::new(TTL, 1);
		let first = pending.issue(1, "first").await;
		let second = pending.issue(1, "second").await;

		assert_eq!(pending.redeem(&first).await, None);
		assert_eq!(pending.redeem(&second).await, Some("second"));
		assert_eq!(pending.redeem(&second).await, None);
	}

	#[tokio::test]
	async fn issuing_past_the_limit_revokes_the_oldest_code() {
		let pending = PendingCodes::new(TTL, 3);
		let other = pending.issue(2, 0).await;
		let mut codes = Vec::new();
		for value in 1..=4 {
			codes.push(pending.issue(1, value).await);
		}

		assert_eq!(pending.redeem(&codes[0]).await, None);
		for (code, value) in codes[1..].iter().zip(2..) {
			assert_eq!(pending.redeem(code).await, Some(value));
		}
		assert_eq!(pending.redeem(&other).await, Some(0));
	}
}
