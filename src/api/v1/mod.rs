mod admin_players;
mod analytics;
mod audit;
mod dashboard;
mod discounts;
mod events;
mod grants;
mod hello;
mod impact;
mod impersonate;
mod listings;
mod moderation;
mod oneclient;
pub(super) mod party;
mod paynow;
mod player_cosmetics;
mod pricing;
mod profiles;
mod referrals;
mod reports;
mod roles;
mod settings;
mod special_chat;
mod staff_access;
mod store;
mod subscriptions;
mod tokens;

pub(super) use oneclient::{MAX_UNCOMPRESSED_BYTES, SyncStorage, spawn_sync_sweeper};
pub(super) use events::{
	GIFT_CODES_SKIPPED_HEADER, resume_gift_code_generation, spawn_gift_code_revoke_sweeper,
};
pub(super) use audit::index_actions;
pub(super) use impact::{Impact, assess};
pub(super) use paynow::spawn_expiry_sweeper;
pub(crate) use profiles::ProfileSettings;

use aide::axum::ApiRouter;

use crate::api::{
	ApiState, client_features,
	v0::{groups, social},
};

pub(super) async fn setup_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.nest("/checkout", paynow::checkout_router().await)
		.nest("/paynow", paynow::webhook_router().await)
		.nest("/oneclient", oneclient::router())
		.nest("/social", social::v1_router())
		.merge(social::settings::account_router())
		.merge(social::custom_status::router())
		.nest("/groups", groups::v1_router())
		.merge(discounts::router())
		.merge(events::router())
		.merge(grants::router())
		.merge(listings::router())
		.merge(moderation::router())
		.merge(party::router())
		.merge(referrals::router())
		.merge(reports::router())
		.merge(roles::router())
		.merge(settings::router())
		.merge(dashboard::router())
		.merge(special_chat::router())
		.merge(staff_access::router())
		.merge(client_features::router())
		.merge(store::router())
		.merge(subscriptions::router())
		.merge(player_cosmetics::router())
		.merge(pricing::router())
		.merge(profiles::router())
		.merge(admin_players::router())
		.merge(impersonate::router())
		.merge(hello::router())
		.merge(tokens::router())
		.merge(audit::router())
		.merge(impact::router())
		.merge(analytics::setup_router().await)
}
