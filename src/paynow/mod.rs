pub(crate) mod catalog;
pub(crate) mod checkouts;
mod client;
pub(crate) mod promotions;
mod customers;
pub(crate) mod models;
mod orders;
mod products;
mod regions;
mod subscriptions;
mod tags;
pub(crate) mod webhook;

use chrono::{DateTime, FixedOffset, SecondsFormat};

pub(crate) use client::{Customer, DEFAULT_API_BASE, PayNowClient, PayNowError};

/// PayNow answers a 500 to any offset but `Z`.
pub(crate) fn timestamp(at: DateTime<FixedOffset>) -> String {
	at.to_utc().to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

#[cfg(test)]
mod tests {
	use chrono::DateTime;

	use super::timestamp;

	#[test]
	fn timestamps_end_in_z() {
		let at = DateTime::parse_from_rfc3339("2027-01-01T10:02:08.651205+01:00").unwrap();
		assert_eq!(timestamp(at), "2027-01-01T09:02:08.651205Z");
	}
}
