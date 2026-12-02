use reqwest::Method;

use super::{
	PayNowClient, PayNowError,
	client::Retry,
	models::{CancelSubscription, CreatePortalSession, PortalFlow, PortalSession},
};

impl PayNowClient {
	pub(crate) async fn cancel_subscription(
		&self,
		subscription_id: &str,
		at_period_end: bool,
	) -> Result<(), PayNowError> {
		self.send_empty(
			Method::POST,
			&format!("/subscriptions/{subscription_id}/cancel"),
			&CancelSubscription {
				cancel_at_period_end: at_period_end,
			},
		)
		.await
	}

	/// A hosted page where the customer cancels or changes the card.
	pub(crate) async fn create_portal_session(
		&self,
		customer_id: &str,
		flow: PortalFlow<'_>,
		return_url: &str,
	) -> Result<PortalSession, PayNowError> {
		self.post(
			&format!("/customers/{customer_id}/portal-sessions"),
			&CreatePortalSession { flow, return_url },
			Retry::ConnectOnly,
		)
		.await
	}
}
