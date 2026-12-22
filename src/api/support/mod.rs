pub(in crate::api) mod copy;
pub(in crate::api) mod error;
pub(in crate::api) mod settings;

mod agent;
mod alerts;
mod attachments;
mod away;
mod bridge;
mod cards;
mod choices;
mod contacts;
mod count_comment;
pub(in crate::api) mod crashes;
mod deliveries;
mod discord;
mod encrypted;
mod escalation;
mod events;
mod feed;
mod github;
mod guardrails;
mod held;
pub(in crate::api) mod history;
mod incidents;
mod intake;
mod issue_edits;
mod issue_sync;
mod kb;
mod known;
mod language;
mod limits;
mod link;
mod localized;
mod logs;
mod macros;
mod mclogs;
mod messages;
mod outage;
mod outcomes;
mod ownership;
mod panel;
mod persona;
mod player;
pub(in crate::api) mod pointer;
mod press;
mod projects;
pub(in crate::api) mod push;
mod queue;
pub(in crate::api) mod read_log;
mod realtime;
mod redaction;
mod releases;
mod requests;
mod reviews;
mod rules;
mod screening;
mod snooze;
mod solve_check;
mod staff;
mod stream;
mod sweepers;
mod switcher;
mod test_builds;
mod tickets;
pub(in crate::api) mod tracker;
mod versions;
mod wait;
mod webhooks;

use std::{fmt, sync::Arc, time::Duration};

use aide::axum::ApiRouter;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use moka::future::Cache;
use reqwest::{Client, ClientBuilder, redirect::Policy};
use sha2::Sha256;

pub(crate) use self::encrypted::COLUMNS as ENCRYPTED_COLUMNS;
pub(in crate::api) use self::{
	alerts::{raise_admin_alert, spawn_alert_watcher},
	attachments::spawn_upload_sweeper,
	error::{SupportError, SupportResult},
	feed::spawn_feed_worker,
	incidents::spawn_incident_worker,
	issue_sync::spawn_issue_sync,
	kb::spawn_kb_sync,
	outcomes::spawn_outcome_asker,
	queue::spawn_queue_sweeper,
	realtime::{
		OpenedConnection,
		SupportPacketMessage,
		SupportPacketNotice,
		SupportPacketRequest,
		SupportPacketTestBuild,
		on_connection_closed,
		on_connection_opened
	},
	releases::spawn_release_checks,
	stream::{Ack as SupportBridgeAck, ServiceEvent as SupportBridgeEvent},
	sweepers::spawn_support_sweepers,
	test_builds::spawn_test_build_sender,
	tracker::spawn_tracker,
	wait::spawn_wait_estimator
};
use crate::{
	api::ApiState,
	commands::ServeArgs,
	utils::encryption::{CipherConfigError, MessageCipher}
};

pub(in crate::api) const CLIENT_HEADER: &str = "x-support-client";
const DISCORD_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const NOTICE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone)]
pub(in crate::api) struct SupportRuntime {
	inner: Arc<RuntimeInner>
}

struct RuntimeInner {
	cipher: Option<MessageCipher>,
	public_url: String,
	microsoft_client_id: String,
	bot_user_id: Option<String>,
	token_key: Vec<u8>,
	links: link::LinkSessions,
	discord_fetch: Client,
	stream: stream::StreamHub,
	staff_events: staff::events::StaffEvents,
	agent_events: agent::events::AgentEvents,
	github: github::GitHubApp,
	push: push::WebPush,
	screener: screening::classifier::Screener,
	usage_puller: agent::org_usage::UsagePuller,
	backend_version: Option<String>,
	replies: Cache<String, DateTime<Utc>>,
	notices: Cache<String, ()>,
	tracker: tracker::TrackerRuntime
}

impl fmt::Debug for SupportRuntime {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("SupportRuntime")
			.field("encryption", &self.inner.cipher.is_some())
			.field("public_url", &self.inner.public_url)
			.finish_non_exhaustive()
	}
}

impl SupportRuntime {
	pub(in crate::api) fn from_args(args: &ServeArgs) -> Result<Self, CipherConfigError> {
		let cipher = MessageCipher::from_config(
			args.message_encryption_keys.expose(),
			&args.message_encryption_key_id
		)?;
		if let Err(problem) = redaction::check_rules() {
			tracing::error!(problem, "the support redaction rules are invalid");
		}
		if cipher.is_none() {
			tracing::warn!(
				"MESSAGE_ENCRYPTION_KEYS is unset, so support tickets are switched off"
			);
		}
		let bot_user_id = Some(args.support_bot_user_id.trim())
			.filter(|id| !id.is_empty())
			.map(str::to_owned);
		let mut mac = Hmac::<Sha256>::new_from_slice(args.link_hash_salt.as_bytes())
			.expect("hmac accepts keys of any length");
		mac.update(b"polyfrost-support-tokens");
		let agent_events = agent::events::AgentEvents::new();
		Ok(Self {
			inner: Arc::new(RuntimeInner {
				cipher,
				public_url: args.support_public_url.trim_end_matches('/').to_owned(),
				microsoft_client_id: args.support_microsoft_client_id.clone(),
				bot_user_id,
				token_key: mac.finalize().into_bytes().to_vec(),
				links: link::LinkSessions::new(),
				discord_fetch: ClientBuilder::new()
					.https_only(true)
					.redirect(Policy::none())
					.no_gzip()
					.no_deflate()
					.no_brotli()
					.no_zstd()
					.timeout(DISCORD_FETCH_TIMEOUT)
					.build()
					.expect("Unable to build the Discord fetch client"),
				stream: stream::StreamHub::new(),
				staff_events: staff::events::StaffEvents::new(agent_events.clone()),
				agent_events,
				github: github::GitHubApp::from_args(args),
				push: push::WebPush::from_args(args),
				screener: screening::classifier::Screener::from_args(args),
				usage_puller: agent::org_usage::UsagePuller::from_args(args),
				backend_version: Some(args.support_backend_version.trim())
					.filter(|version| !version.is_empty())
					.map(str::to_owned),
				replies: Cache::builder()
					.time_to_live(Duration::from_secs(60 * 60))
					.build(),
				notices: Cache::builder().time_to_live(NOTICE_TTL).build(),
				tracker: tracker::TrackerRuntime::from_args(args)
			})
		})
	}

	pub(in crate::api) fn cipher(&self) -> SupportResult<&MessageCipher> {
		self.inner.cipher.as_ref().ok_or(SupportError::Unavailable)
	}

	pub(in crate::api) fn public_url(&self) -> &str { &self.inner.public_url }

	pub(in crate::api) fn microsoft_client_id(&self) -> &str {
		&self.inner.microsoft_client_id
	}

	pub(in crate::api) fn bot_user_id(&self) -> Option<&str> {
		self.inner.bot_user_id.as_deref()
	}

	pub(in crate::api) fn token_key(&self) -> &[u8] { &self.inner.token_key }

	pub(in crate::api) fn links(&self) -> &link::LinkSessions { &self.inner.links }

	pub(in crate::api) fn discord_fetch(&self) -> &Client { &self.inner.discord_fetch }

	pub(in crate::api) fn stream(&self) -> &stream::StreamHub { &self.inner.stream }

	pub(in crate::api) fn staff_events(&self) -> &staff::events::StaffEvents {
		&self.inner.staff_events
	}

	pub(in crate::api) fn screener(&self) -> &screening::classifier::Screener {
		&self.inner.screener
	}

	pub(in crate::api) fn usage_puller(&self) -> &agent::org_usage::UsagePuller {
		&self.inner.usage_puller
	}

	pub(in crate::api) fn agent_events(&self) -> &agent::events::AgentEvents {
		&self.inner.agent_events
	}

	pub(in crate::api) fn github(&self) -> &github::GitHubApp { &self.inner.github }

	pub(in crate::api) fn push(&self) -> &push::WebPush { &self.inner.push }

	pub(in crate::api) fn backend_version(&self) -> Option<&str> {
		self.inner.backend_version.as_deref()
	}

	pub(in crate::api) fn replies(&self) -> &Cache<String, DateTime<Utc>> {
		&self.inner.replies
	}

	pub(in crate::api) fn notices(&self) -> &Cache<String, ()> { &self.inner.notices }

	pub(in crate::api) fn tracker(&self) -> &tracker::TrackerRuntime { &self.inner.tracker }
}

pub(in crate::api) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.merge(player::router())
		.merge(kb::router())
		.merge(link::router())
		.merge(attachments::router())
		.merge(redaction::router())
		.merge(bridge::router())
		.merge(press::router())
		.merge(pointer::router())
		.merge(staff::router())
		.merge(agent::router())
		.merge(incidents::router())
		.merge(requests::router())
		.merge(test_builds::router())
		.merge(outcomes::router())
		.merge(known::router())
		.merge(wait::router())
		.merge(tracker::router())
}

pub(in crate::api) fn public_router() -> ApiRouter<ApiState> {
	link::public_router()
		.merge(test_builds::public_router())
		.merge(webhooks::public_router())
		.merge(tracker::public_router())
}

pub(in crate::api) use self::link::{
	DiscordIdentity,
	DiscordLinkSource,
	after_discord_unlink,
	link_discord
};
