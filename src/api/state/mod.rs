//! Shared application state handed to every request handler.

mod analytics_rollup;
mod instrumentation;
mod perf_daily;
mod perf_regression;
mod persistence;
mod realtime;

use std::{
	collections::HashSet,
	fs,
	net::IpAddr,
	ops::Deref,
	sync::{Arc, atomic::AtomicU64},
	time::Duration,
};

use axum::body::Bytes;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use entities::prelude::*;
use migrations::{Migrator, MigratorTrait};
use moka::future::Cache;
use pasetors::{
	keys::{Generate, SymmetricKey},
	version4::V4,
};
use reqwest::{Client, ClientBuilder, redirect::Policy};
use s3::{Bucket, creds::Credentials};
use sea_orm::{ConnectOptions, Database, DatabaseConnection, EntityTrait};
use tokio::sync::Semaphore;
use tracing::{info, warn};

pub(in crate::api) use self::{
	analytics_rollup::{ANALYTICS_DAILY_JOB, SESSION_LENGTH_BUCKETS},
	instrumentation::Instrumentation,
	perf_daily::{ALL_VERSIONS, UNCAPPED},
	perf_regression::RETENTION_DAYS,
	persistence::{
		EquipmentPersistence, ParticleColorPersistence, PersistQueue, Supersession,
		holding_slot_rules,
	},
	realtime::{
		ActiveEmote, Activity, ActivityKind, ClientFeature, ConnectionCounts,
		ConnectionId, CustomStatus, EncounterTracker, EndedActivity, PairAccrual,
		PlayerLocks, PlayerRuntimeState, PlaytimeSession, PresenceView,
		RealtimeConnection, RealtimeState, effective_status, holds_game_connection,
		shows_badge, visible_custom_status,
	},
};
use uuid::Uuid;

use self::persistence::flush_playtime;
use crate::{
	api::{
		api_tokens::ApiTokens,
		eos::EosClient,
		impersonation::Impersonations,
		lockouts::LockoutLog,
		oauth::OauthConfig,
		rate_limit::{RateLimiter, RequestLimits},
		settings::SharedSettings,
		support::SupportRuntime,
		v0::{
			account::links::{self, DiscordOAuth},
			bonuses::{self, BonusCatalog},
			cosmetics::{CachedAssetInfo, Catalog, spawn_catalog_notifier},
			oidc::{self, AuthorizationCode, OidcSigningKey},
			players::seen::SeenPlayers,
			websocket::sessions_closed,
		},
		v1::SyncStorage,
		v1::party::PartyRuntime,
	},
	commands::{Secret, ServeArgs},
	paynow::PayNowClient,
	store::pricing::RegionCache,
	utils::{debounce::Debouncer, pending_codes::PendingCodes},
};

/// How long to wait for a free database connection before giving up.
const DATABASE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(3);
/// A new connection starts with no prepared statements, so keep them a while.
const DATABASE_IDLE_TIMEOUT: Duration = HOUR;
const DATABASE_MAX_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
/// Files kept back from websockets for requests, the database and object storage.
const RESERVED_FILES: usize = 2048;
/// How long a player must wait between global chat messages.
/// Filters are a closed set (type x sort_by x sort), so this never evicts.
const COSMETICS_LIST_ENTRIES: u64 = 256;
const COSMETICS_LIST_TTL: Duration = Duration::from_secs(60);

const GLOBAL_CHAT_COOLDOWN: Duration = Duration::from_secs(2);
/// The window one address's checkout attempts are counted over.
const CHECKOUT_COOLDOWN: Duration = Duration::from_secs(60);
const CHECKOUTS_PER_COOLDOWN: u32 = 5;
/// The window every address's requests are counted over.
const REQUEST_WINDOW: Duration = Duration::from_secs(60);
const REQUESTS_PER_WINDOW: u32 = 600;
/// Asset lookups are one cheap row read each, and a client loading a wardrobe
/// asks for a lot of them at once, so they are only limited to catch abuse.
const ASSET_REQUESTS_PER_WINDOW: u32 = 6000;
/// The window one player's chat messages are counted over.
const CHAT_WINDOW: Duration = Duration::from_secs(10);
const CHAT_MESSAGES_PER_WINDOW: u32 = 10;

const STATUS_WINDOW: Duration = Duration::from_secs(10);
const STATUS_CHANGES_PER_WINDOW: u32 = 5;
const PACKET_WINDOW: Duration = Duration::from_secs(10);
const PACKETS_PER_WINDOW: u32 = 150;
const FRIEND_REQUEST_WINDOW: Duration = Duration::from_secs(60);
const FRIEND_REQUESTS_PER_WINDOW: u32 = 10;
const PARTY_INVITE_WINDOW: Duration = Duration::from_secs(60);
const PARTY_INVITES_PER_WINDOW: u32 = 20;
const VOICE_WINDOW: Duration = Duration::from_secs(60);
const VOICE_REQUESTS_PER_WINDOW: u32 = 10;
const PARTY_STATE_WINDOW: Duration = Duration::from_secs(1);
const ACTIVITY_WINDOW: Duration = Duration::from_secs(60);
const ACTIVITY_CHANGES_PER_WINDOW: u32 = 20;
const PARTY_STATES_PER_WINDOW: u32 = 8;
const PLAY_TOGETHER_WINDOW: Duration = Duration::from_secs(60);
const PLAY_TOGETHERS_PER_WINDOW: u32 = 6;
const PLAY_RESPONSE_WINDOW: Duration = Duration::from_secs(60);
const PLAY_RESPONSES_PER_WINDOW: u32 = 30;
const HOSTED_JOIN_WINDOW: Duration = Duration::from_secs(60);
const HOSTED_JOINS_PER_WINDOW: u32 = 10;
const SOCIAL_SETTINGS_WINDOW: Duration = Duration::from_secs(60);
const SOCIAL_SETTINGS_PER_WINDOW: u32 = 30;
const GROUP_CHANGE_WINDOW: Duration = Duration::from_secs(60);
const GROUP_CHANGES_PER_WINDOW: u32 = 30;
const HOUR: Duration = Duration::from_secs(60 * 60);
const PROFILE_EDITS_PER_HOUR: u32 = 10;
const REPORTS_PER_HOUR: u32 = 3;
const PROFILE_VIEW_WINDOW: Duration = Duration::from_secs(60);
const PROFILE_VIEWS_PER_WINDOW: u32 = 120;
const GIFT_CODE_WINDOW: Duration = Duration::from_secs(15 * 60);
const GIFT_CODES_PER_WINDOW: u32 = 10;
const SHARED_EMOTE_WINDOW: Duration = Duration::from_secs(60);
const SHARED_EMOTES_PER_WINDOW: u32 = 20;
const PING_WINDOW: Duration = Duration::from_secs(4);
const PINGS_PER_WINDOW: u32 = 6;
const PING_CLEARS_PER_WINDOW: u32 = 10;
const PING_REPLIES_PER_WINDOW: u32 = 8;
const COLOR_WINDOW: Duration = Duration::from_secs(10);
const COLOR_CHANGES_PER_WINDOW: u32 = 10;
const PET_PREFERENCE_WINDOW: Duration = Duration::from_secs(10);
const PET_PREFERENCE_CHANGES_PER_WINDOW: u32 = 10;
const BONUS_PREVIEW_WINDOW: Duration = Duration::from_secs(60);
const BONUS_PREVIEWS_PER_WINDOW: u32 = 30;
const COLOR_SLOT_SCANS: u64 = 10_000;
const ASSET_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const HTTP_IDLE_PER_HOST: usize = 32;

const USER_AGENT: &str = "PolyPlus Backend";

#[derive(Debug, Clone)]
pub(super) struct ApiState(Arc<ApiStateInner>);

impl Deref for ApiState {
	type Target = ApiStateInner;

	fn deref(&self) -> &ApiStateInner {
		&self.0
	}
}

#[derive(Debug)]
pub(super) struct ApiStateInner {
	pub(super) paynow: PayNowApiState,
	pub(super) database: DatabaseConnection,
	pub(super) client: Client,
	pub(super) asset_client: Client,
	pub(super) paseto_key: SymmetricKey<V4>,
	pub(super) s3_bucket: Arc<Bucket>,
	pub(super) s3_public_url: Arc<str>,
	pub(super) asset_cache: Cache<i32, CachedAssetInfo>,
	pub(super) realtime: RealtimeState,
	pub(super) seen_players: SeenPlayers,
	/// Websockets that may be open at once, so files are left for the rest.
	pub(super) socket_slots: Arc<Semaphore>,
	/// Clients being set up at once, so a reconnect storm leaves database
	/// connections for everyone else.
	pub(super) connect_permits: Semaphore,
	pub(super) impersonations: Impersonations,
	pub(super) equipment_persist: PersistQueue<
		EquipmentPersistence,
		(Uuid, entities::sea_orm_active_enums::BodySlot),
	>,
	pub(super) particle_color_persist: PersistQueue<ParticleColorPersistence>,
	pub(super) link_hash_salt: String,
	pub(super) dashboard_origins: Vec<http::HeaderValue>,
	pub(super) global_chat_cooldown: Cache<i32, ()>,
	pub(super) checkout_limit: RateLimiter<IpAddr>,
	pub(super) dashboard_login_limit: RateLimiter<IpAddr>,
	pub(super) request_limits: RequestLimits,
	pub(super) api_tokens: ApiTokens,
	pub(super) chat_limit: RateLimiter<i32>,
	pub(super) status_limit: RateLimiter<i32>,
	pub(super) oidc_issuer: String,
	pub(super) oidc_signing_key: Arc<OidcSigningKey>,
	pub(super) oidc_codes: PendingCodes<AuthorizationCode>,
	pub(super) dashboard_discord_states: Cache<String, ()>,
	pub(super) dashboard_discord_redirect_uri: Option<String>,
	pub(super) oauth: OauthConfig,
	pub(super) special_chat_targets: Vec<Uuid>,
	pub(super) special_chat_auto_reply: Option<String>,
	pub(super) discord: Option<DiscordOAuth>,
	pub(super) link_states: PendingCodes<i32>,
	pub(super) support_runtime: SupportRuntime,
	pub(super) oneclient_sync: Option<SyncStorage>,
	pub(super) settings: SharedSettings,
	pub(super) instrumentation: Instrumentation,
	pub(super) eos: Option<EosClient>,
	pub(super) party: PartyRuntime,
	pub(super) packet_limit: RateLimiter<i32>,
	pub(super) friend_request_limit: RateLimiter<i32>,
	pub(super) party_invite_limit: RateLimiter<i32>,
	pub(super) party_state_limit: RateLimiter<ConnectionId>,
	pub(super) activity_limit: RateLimiter<ConnectionId>,
	pub(super) voice_token_limit: RateLimiter<i32>,
	pub(super) voice_pass_limit: RateLimiter<i32>,
	pub(super) play_together_limit: RateLimiter<i32>,
	pub(super) play_response_limit: RateLimiter<i32>,
	pub(super) hosted_join_limit: RateLimiter<i32>,
	pub(super) gift_code_limit: RateLimiter<i32>,
	pub(super) shared_emote_limit: RateLimiter<i32>,
	pub(super) ping_limit: RateLimiter<i32>,
	pub(super) ping_clear_limit: RateLimiter<i32>,
	pub(super) ping_reply_limit: RateLimiter<i32>,
	pub(super) catalog_updates: Debouncer,
	pub(super) color_limit: RateLimiter<i32>,
	pub(super) pet_preference_limit: RateLimiter<i32>,
	pub(super) bonus_catalog: BonusCatalog,
	pub(super) bonus_preview_limit: RateLimiter<i32>,
	pub(super) color_slot_scans: Cache<i32, Vec<String>>,
	/// `/cosmetics` results keyed by their filters. Dropped on catalog changes;
	/// the TTL picks up purchase counts for popularity sorting.
	pub(super) cosmetics_list: Cache<String, Bytes>,
	pub(super) cosmetics_catalog: Cache<u64, Arc<Catalog>>,
	/// Part of both keys, so that a load an edit overtook is never served.
	pub(super) catalog_generation: AtomicU64,
	pub(super) pricing_regions: RegionCache,
	pub(super) social_settings_limit: RateLimiter<i32>,
	pub(super) profile_edit_limit: RateLimiter<i32>,
	pub(super) profile_view_limit: RateLimiter<i32>,
	pub(super) report_limit: RateLimiter<i32>,
	pub(super) group_change_limit: RateLimiter<i32>,
}

#[derive(Clone)]
pub(super) struct PayNowApiState {
	pub(super) client: PayNowClient,
	pub(super) webhook_secret: Arc<str>,
	pub(super) return_url: String,
	pub(super) cancel_url: String,
}

// i love leaking secrets
impl std::fmt::Debug for PayNowApiState {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PayNowApiState").finish_non_exhaustive()
	}
}

impl ApiState {
	#[tracing::instrument(skip_all, name = "initialize_state", level = "debug")]
	pub(super) async fn new(args: &ServeArgs) -> Self {
		let database =
			connect_database(&args.database_url, args.database_max_connections).await;
		let s3_bucket = connect_s3_bucket(args);
		let asset_cache = build_asset_cache(&database, &s3_bucket).await;

		reap_open_play_sessions(&database).await;

		let realtime = RealtimeState::default();
		let bonus_catalog = bonuses::new_catalog_cache();
		let catalog_updates = spawn_catalog_notifier(realtime.clone());
		persistence::spawn_playtime_flush(database.clone(), realtime.playtime.clone());
		analytics_rollup::spawn_analytics_rollup(database.clone());
		perf_regression::spawn_perf_regression(
			database.clone(),
			args.perf_regression_webhook.clone(),
		);

		let instrumentation = Instrumentation::default();
		instrumentation::spawn_instrumentation_flush(
			database.clone(),
			instrumentation.clone(),
		);

		let oidc_signing_key = oidc::load_or_generate_signing_key(&database).await;
		let lockouts = LockoutLog::spawn(database.clone());
		let settings = SharedSettings::load(&args.settings_path)
			.expect("Unable to load the settings file");
		let oneclient_sync =
			SyncStorage::connect(args, &lockouts, &settings.get().cluster_sharing);
		if let Some(storage) = &oneclient_sync {
			perf_regression::spawn_profile_prune(database.clone(), storage.clone());
		}

		let sockets = max_sockets();
		info!(sockets, "Websockets allowed at once");

		let client = build_http_client();
		ApiState(Arc::new(ApiStateInner {
			paynow: PayNowApiState::new(args),
			seen_players: SeenPlayers::spawn(database.clone(), client.clone()),
			client,
			asset_client: build_asset_client(),
			paseto_key: token_key(&args.token_key),
			asset_cache,
			realtime,
			socket_slots: Arc::new(Semaphore::new(sockets)),
			connect_permits: Semaphore::new(
				usize::try_from(args.database_max_connections / 2).unwrap_or(1).max(1),
			),
			impersonations: Impersonations::default(),
			equipment_persist: persistence::spawn_equipment_queue(
				database.clone(),
				bonus_catalog.clone(),
			),
			particle_color_persist: persistence::spawn_particle_color_queue(
				database.clone(),
			),
			link_hash_salt: args.link_hash_salt.clone(),
			dashboard_origins: args.dashboard_origins.clone(),
			global_chat_cooldown: Cache::builder()
				.time_to_live(GLOBAL_CHAT_COOLDOWN)
				.build(),
			checkout_limit: lockouts.limiter(
				"checkout",
				CHECKOUTS_PER_COOLDOWN,
				CHECKOUT_COOLDOWN,
			),
			// Each sign-in costs two calls to Minecraft services.
			dashboard_login_limit: lockouts.limiter(
				"dashboard_login",
				10,
				Duration::from_secs(60),
			),
			request_limits: RequestLimits {
				default: lockouts.limiter(
					"requests",
					REQUESTS_PER_WINDOW,
					REQUEST_WINDOW,
				),
				assets: lockouts.limiter(
					"asset_requests",
					ASSET_REQUESTS_PER_WINDOW,
					REQUEST_WINDOW,
				),
			},
			api_tokens: ApiTokens::new(database.clone(), &lockouts),
			chat_limit: lockouts.limiter("chat", CHAT_MESSAGES_PER_WINDOW, CHAT_WINDOW),
			status_limit: lockouts.limiter(
				"status",
				STATUS_CHANGES_PER_WINDOW,
				STATUS_WINDOW,
			),
			oidc_issuer: args.oidc_issuer.clone(),
			oidc_signing_key: Arc::new(oidc_signing_key),
			oidc_codes: oidc::new_authorization_code_cache(),
			dashboard_discord_states: Cache::builder()
				.time_to_live(Duration::from_secs(10 * 60))
				.max_capacity(10_000)
				.build(),
			dashboard_discord_redirect_uri: (!args.dashboard_discord_redirect_uri.is_empty())
				.then(|| args.dashboard_discord_redirect_uri.clone()),
			oauth: OauthConfig::new(
				&args.mcp_consent_url,
				&args.mcp_redirect_allowlist,
				&args.dashboard_origins,
			),
			special_chat_targets: args.special_chat_targets.clone(),
			special_chat_auto_reply: args.special_chat_auto_reply.clone(),
			discord: DiscordOAuth::from_args(args),
			link_states: links::new_link_state_cache(),
			support_runtime: SupportRuntime::from_args(args)
				.expect("MESSAGE_ENCRYPTION_KEYS or MESSAGE_ENCRYPTION_KEY_ID is invalid"),
			oneclient_sync,
			settings,
			instrumentation,
			eos: EosClient::from_args(args),
			party: PartyRuntime::new(),
			packet_limit: lockouts.limiter(
				"websocket_packets",
				PACKETS_PER_WINDOW,
				PACKET_WINDOW,
			),
			friend_request_limit: lockouts.limiter(
				"friend_requests",
				FRIEND_REQUESTS_PER_WINDOW,
				FRIEND_REQUEST_WINDOW,
			),
			party_invite_limit: lockouts.limiter(
				"party_invites",
				PARTY_INVITES_PER_WINDOW,
				PARTY_INVITE_WINDOW,
			),
			party_state_limit: lockouts.limiter(
				"party_states",
				PARTY_STATES_PER_WINDOW,
				PARTY_STATE_WINDOW,
			),
			activity_limit: lockouts.limiter(
				"activity",
				ACTIVITY_CHANGES_PER_WINDOW,
				ACTIVITY_WINDOW,
			),
			voice_token_limit: lockouts.limiter(
				"voice_tokens",
				VOICE_REQUESTS_PER_WINDOW,
				VOICE_WINDOW,
			),
			voice_pass_limit: lockouts.limiter(
				"voice_passes",
				VOICE_REQUESTS_PER_WINDOW,
				VOICE_WINDOW,
			),
			play_together_limit: lockouts.limiter(
				"play_togethers",
				PLAY_TOGETHERS_PER_WINDOW,
				PLAY_TOGETHER_WINDOW,
			),
			play_response_limit: lockouts.limiter(
				"play_responses",
				PLAY_RESPONSES_PER_WINDOW,
				PLAY_RESPONSE_WINDOW,
			),
			hosted_join_limit: lockouts.limiter(
				"hosted_joins",
				HOSTED_JOINS_PER_WINDOW,
				HOSTED_JOIN_WINDOW,
			),
			gift_code_limit: lockouts.limiter(
				"gift_codes",
				GIFT_CODES_PER_WINDOW,
				GIFT_CODE_WINDOW,
			),
			shared_emote_limit: lockouts.limiter(
				"shared_emotes",
				SHARED_EMOTES_PER_WINDOW,
				SHARED_EMOTE_WINDOW,
			),
			ping_limit: lockouts.limiter("pings", PINGS_PER_WINDOW, PING_WINDOW),
			ping_clear_limit: lockouts.limiter(
				"ping_clears",
				PING_CLEARS_PER_WINDOW,
				PING_WINDOW,
			),
			ping_reply_limit: lockouts.limiter(
				"ping_replies",
				PING_REPLIES_PER_WINDOW,
				PING_WINDOW,
			),
			color_limit: lockouts.limiter(
				"cosmetic_colors",
				COLOR_CHANGES_PER_WINDOW,
				COLOR_WINDOW,
			),
			pet_preference_limit: lockouts.limiter(
				"pet_preferences",
				PET_PREFERENCE_CHANGES_PER_WINDOW,
				PET_PREFERENCE_WINDOW,
			),
			bonus_catalog,
			bonus_preview_limit: lockouts.limiter(
				"bonus_previews",
				BONUS_PREVIEWS_PER_WINDOW,
				BONUS_PREVIEW_WINDOW,
			),
			color_slot_scans: Cache::builder().max_capacity(COLOR_SLOT_SCANS).build(),
			cosmetics_list: Cache::builder()
				.max_capacity(COSMETICS_LIST_ENTRIES)
				.time_to_live(COSMETICS_LIST_TTL)
				.build(),
			cosmetics_catalog: Cache::builder().time_to_live(COSMETICS_LIST_TTL).build(),
			catalog_generation: AtomicU64::default(),
			pricing_regions: RegionCache::new(),
			social_settings_limit: lockouts.limiter(
				"social_settings",
				SOCIAL_SETTINGS_PER_WINDOW,
				SOCIAL_SETTINGS_WINDOW,
			),
			profile_edit_limit: lockouts.limiter(
				"profile_edits",
				PROFILE_EDITS_PER_HOUR,
				HOUR,
			),
			profile_view_limit: lockouts.limiter(
				"profile_views",
				PROFILE_VIEWS_PER_WINDOW,
				PROFILE_VIEW_WINDOW,
			),
			report_limit: lockouts.limiter("reports", REPORTS_PER_HOUR, HOUR),
			group_change_limit: lockouts.limiter(
				"group_changes",
				GROUP_CHANGES_PER_WINDOW,
				GROUP_CHANGE_WINDOW,
			),
			s3_public_url: args.s3_public_url.trim_end_matches('/').into(),
			s3_bucket,
			database,
			catalog_updates,
		}))
	}

	pub(super) async fn save_pending(&self) {
		tokio::join!(
			self.equipment_persist.flushed(|_| true),
			self.particle_color_persist.flushed(|_| true),
			flush_playtime(&self.database, &self.realtime.playtime),
			sessions_closed(),
		);
	}

	pub(super) async fn refresh_asset_cache(
		&self,
	) -> Result<AssetCacheRefresh, AssetCacheError> {
		Ok(
			refresh_asset_cache(&self.asset_cache, &self.database, &self.s3_bucket)
				.await?,
		)
	}

	pub(super) async fn refresh_asset(
		&self,
		id: i32,
	) -> Result<Option<CachedAssetInfo>, AssetCacheError> {
		let Some(asset) = Asset::find_by_id(id).one(&self.database).await? else {
			self.asset_cache.invalidate(&id).await;
			return Ok(None);
		};

		let info = CachedAssetInfo::from_db_model(&asset, self.s3_bucket.clone()).await?;
		self.asset_cache.insert(id, info.clone()).await;

		Ok(Some(info))
	}
}

impl PayNowApiState {
	fn new(args: &ServeArgs) -> Self {
		PayNowApiState {
			client: PayNowClient::new(
				&args.paynow_api_base,
				&args.paynow_store_id,
				&args.paynow_api_key,
			),
			webhook_secret: args.paynow_webhook_secret.as_str().into(),
			return_url: args.paynow_return_url.clone(),
			cancel_url: args.paynow_cancel_url.clone(),
		}
	}
}

/// Connects to the database and brings it up to the latest migration.
async fn connect_database(
	database_url: &str,
	max_connections: u32,
) -> DatabaseConnection {
	info!("Attempting to create database connection");
	let database = Database::connect({
		let mut opts = ConnectOptions::new(database_url);

		opts.acquire_timeout(DATABASE_ACQUIRE_TIMEOUT);
		opts.max_connections(max_connections);
		opts.min_connections(max_connections / 2);
		opts.idle_timeout(DATABASE_IDLE_TIMEOUT);
		opts.max_lifetime(DATABASE_MAX_LIFETIME);
		// sqlx already pings every connection as it returns to the pool.
		opts.test_before_acquire(false);
		opts.sqlx_logging(false);

		opts
	})
	.await
	.expect("Unable to connect to database");

	info!("Database connected, applying migrations");
	Migrator::up(&database, None)
		.await
		.expect("Failure migrating database");
	info!("Database successfully initialized");

	database
}

/// Closes sessions left open by a process that stopped, dating them to their
/// last heartbeat.
async fn reap_open_play_sessions(database: &DatabaseConnection) {
	use entities::{play_session, sea_orm_active_enums::SessionEndReason};
	use sea_orm::{ActiveEnum as _, ColumnTrait, QueryFilter, sea_query::Expr};

	let reaped = PlaySession::update_many()
		.col_expr(
			play_session::Column::EndedAt,
			Expr::col(play_session::Column::LastHeartbeatAt).into(),
		)
		.col_expr(
			play_session::Column::EndReason,
			SessionEndReason::Reaped.as_enum(),
		)
		.filter(play_session::Column::EndedAt.is_null())
		.exec(database)
		.await;

	match reaped {
		Ok(result) if result.rows_affected > 0 => {
			info!(
				sessions = result.rows_affected,
				"Closed play sessions left open by a previous run"
			);
		}
		Ok(_) => {}
		Err(error) => warn!("Unable to reap open play sessions: {error}"),
	}
}

fn connect_s3_bucket(args: &ServeArgs) -> Arc<Bucket> {
	Bucket::new(
		&args.s3_bucket_name,
		s3::Region::Custom {
			region: args.s3_bucket_region.clone(),
			endpoint: args.s3_bucket_endpoint.clone(),
		},
		Credentials::default()
			.expect("Unable to read s3 credentials (https://lib.rs/crates/aws-creds)"),
	)
	.expect("Unable to connect to s3 bucket")
	.with_path_style()
	.into()
}

/// Without a configured key every restart signs everyone out at once.
fn token_key(configured: &Secret) -> SymmetricKey<V4> {
	if configured.is_empty() {
		return SymmetricKey::generate().expect("Unable to generate paseto signing key");
	}
	STANDARD
		.decode(configured.expose())
		.ok()
		.and_then(|key| SymmetricKey::from(&key).ok())
		.expect("TOKEN_KEY must be 32 random bytes in base64")
}

fn max_sockets() -> usize {
	fs::read_to_string("/proc/self/limits")
		.ok()
		.and_then(|limits| open_file_limit(&limits))
		.map_or(Semaphore::MAX_PERMITS, |limit| {
			limit.saturating_sub(RESERVED_FILES).max(limit / 2)
		})
}

fn open_file_limit(limits: &str) -> Option<usize> {
	let (_, line) = limits.split_once("Max open files")?;
	line.split_whitespace().next()?.parse().ok()
}

fn build_http_client() -> Client {
	ClientBuilder::new()
		.https_only(true)
		.timeout(HTTP_TIMEOUT)
		.pool_max_idle_per_host(HTTP_IDLE_PER_HOST)
		.user_agent(USER_AGENT)
		.build()
		.expect("Unable to build reqwest client")
}

fn build_asset_client() -> Client {
	ClientBuilder::new()
		.https_only(true)
		.redirect(Policy::none())
		.timeout(ASSET_FETCH_TIMEOUT)
		.user_agent(USER_AGENT)
		.build()
		.expect("Unable to build reqwest client")
}

#[derive(thiserror::Error, Debug)]
pub enum AssetCacheError {
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
	#[error("Unable to read asset from object storage: {0}")]
	S3(#[from] s3::error::S3Error),
}

#[derive(Debug, Default)]
pub struct AssetCacheRefresh {
	/// Assets whose cached info was recomputed and stored.
	pub refreshed: usize,
	/// Assets whose info could not be resolved, leaving them out of the cache.
	pub failed: usize,
	/// Cached entries dropped because their asset no longer exists.
	pub evicted: usize,
}

/// Builds the asset cache, warming it with every asset currently in the database.
async fn build_asset_cache(
	database: &DatabaseConnection,
	s3_bucket: &Arc<Bucket>,
) -> Cache<i32, CachedAssetInfo> {
	let asset_cache = Cache::builder().build();

	let refresh = refresh_asset_cache(&asset_cache, database, s3_bucket)
		.await
		.expect("Unable to fetch assets from db");

	info!(
		refreshed = refresh.refreshed,
		failed = refresh.failed,
		"Warmed the asset cache"
	);

	asset_cache
}

async fn refresh_asset_cache(
	asset_cache: &Cache<i32, CachedAssetInfo>,
	database: &DatabaseConnection,
	s3_bucket: &Arc<Bucket>,
) -> Result<AssetCacheRefresh, sea_orm::DbErr> {
	let assets = Asset::find().all(database).await?;

	let mut known = HashSet::with_capacity(assets.len());
	let mut refresh = AssetCacheRefresh::default();

	for asset in assets {
		known.insert(asset.id);

		let Ok(info) = CachedAssetInfo::from_db_model(&asset, s3_bucket.clone()).await
		else {
			warn!(
				"Unable to fetch cached asset info for asset id {}",
				asset.id
			);
			refresh.failed += 1;
			continue;
		};

		asset_cache.insert(asset.id, info).await;
		refresh.refreshed += 1;
	}

	let stale: Vec<i32> = asset_cache
		.iter()
		.map(|(id, _)| *id)
		.filter(|id| !known.contains(id))
		.collect();

	for id in stale {
		asset_cache.invalidate(&id).await;
		refresh.evicted += 1;
	}

	Ok(refresh)
}

#[cfg(test)]
mod tests {
	use super::open_file_limit;

	#[test]
	fn the_soft_open_file_limit_is_read_from_proc() {
		let limits = "Max processes             63432  63432  processes\n\
		              Max open files            65536  524288 files\n";
		assert_eq!(open_file_limit(limits), Some(65536));
		assert_eq!(open_file_limit("Max open files  unlimited  unlimited files"), None);
	}
}
