pub(crate) mod backfill_orders;
pub(crate) mod provision;

use std::{net::SocketAddr, path::PathBuf, str::FromStr};

use axum_client_ip::ClientIpSource;
use bpaf::Bpaf;
use http::{HeaderValue, header::InvalidHeaderValue};

#[derive(Clone, Debug, Bpaf)]
#[bpaf(options, version)]
pub(crate) struct BackendArgs {
	#[bpaf(external(self::subcommand))]
	pub(crate) command: Subcommand,
}

#[derive(Clone, Debug, Bpaf)]
#[expect(
	clippy::large_enum_variant,
	reason = "this is only used in one place, after which the variant value is moved"
)]
pub(crate) enum Subcommand {
	#[bpaf(command("serve"))]
	Serve(#[bpaf(external(serve_args))] ServeArgs),
	#[bpaf(command("provision-paynow"))]
	ProvisionPaynow(#[bpaf(external(provision_paynow_args))] ProvisionPaynowArgs),
	/// Re-read every PayNow order to fill in billing, tax and timestamp details
	/// recorded before they were stored.
	#[bpaf(command("backfill-orders"))]
	BackfillOrders(#[bpaf(external(backfill_orders_args))] BackfillOrdersArgs),
}

#[derive(Clone, Debug, Bpaf)]
pub(crate) struct BackfillOrdersArgs {
	#[bpaf(long("database-url"), env("DATABASE_URL"), argument("URL"))]
	pub(crate) database_url: String,
	#[bpaf(long("paynow-api-key"), env("PAYNOW_API_KEY"), argument("KEY"))]
	pub(crate) paynow_api_key: String,
	#[bpaf(long("paynow-store-id"), env("PAYNOW_STORE_ID"), argument("ID"))]
	pub(crate) paynow_store_id: String,
	#[bpaf(
		long("paynow-api-base"),
		env("PAYNOW_API_BASE"),
		argument("URL"),
		fallback(crate::paynow::DEFAULT_API_BASE.to_string())
	)]
	pub(crate) paynow_api_base: String,
	/// Also re-read orders that already have their details.
	#[bpaf(long("all"), switch)]
	pub(crate) all: bool,
}

#[derive(Clone, Debug, Bpaf)]
pub(crate) struct ProvisionPaynowArgs {
	#[bpaf(long("database-url"), env("DATABASE_URL"), argument("URL"))]
	pub(crate) database_url: String,
	#[bpaf(long("paynow-api-key"), env("PAYNOW_API_KEY"), argument("KEY"))]
	pub(crate) paynow_api_key: String,
	#[bpaf(long("paynow-store-id"), env("PAYNOW_STORE_ID"), argument("ID"))]
	pub(crate) paynow_store_id: String,
	#[bpaf(
		long("paynow-api-base"),
		env("PAYNOW_API_BASE"),
		argument("URL"),
		fallback(crate::paynow::DEFAULT_API_BASE.to_string())
	)]
	pub(crate) paynow_api_base: String,
	/// Report what would be created without writing anything.
	#[bpaf(long("dry-run"), switch)]
	pub(crate) dry_run: bool,
	/// Also push the current price of every already provisioned product,
	/// repairing drift left behind by a failed price update.
	#[bpaf(long("sync-prices"), switch)]
	pub(crate) sync_prices: bool,
	/// Mirror every tag onto the storefront and push each product's tag set,
	/// so a sale there can be scoped to a tag instead of to every product.
	#[bpaf(long("sync-tags"), switch)]
	pub(crate) sync_tags: bool,
	/// Push every product's sale window, gifting and coupon settings.
	#[bpaf(long("sync-settings"), switch)]
	pub(crate) sync_settings: bool,
	/// Push every sale and coupon, creating any PayNow has not seen.
	#[bpaf(long("sync-discounts"), switch)]
	pub(crate) sync_discounts: bool,
	/// Pull PayNow's pricing regions, push each to the store, and push every
	/// product's regional prices.
	#[bpaf(long("sync-regions"), switch)]
	pub(crate) sync_regions: bool,
}

#[derive(Clone, Debug, Bpaf)]
pub(crate) struct ServeArgs {
	/// The socket addresses to bind the HTTP server to, comma seperated.
	/// If specified on the command line, multiple flags can be provided instead
	/// of passing a comma-delimited value.
	#[bpaf(
		long("bind-addr"),
		long("bind-address"),
		env("BIND_ADDR"),
		argument::<String>("ADDR"),
		parse(parse_bind_addrs),
		fallback_with(default_bind_addrs)
	)]
	pub(crate) bind_addr: Vec<SocketAddr>,
	/// The PayNow management API key used to create checkouts and products
	#[bpaf(long("paynow-api-key"), env("PAYNOW_API_KEY"))]
	pub(crate) paynow_api_key: String,
	/// The id of the PayNow store to sell from
	#[bpaf(long("paynow-store-id"), env("PAYNOW_STORE_ID"))]
	pub(crate) paynow_store_id: String,
	/// The PayNow webhook signing secret used to validate webhook signatures
	#[bpaf(long("paynow-webhook-secret"), env("PAYNOW_WEBHOOK_SECRET"))]
	pub(crate) paynow_webhook_secret: String,
	/// The URL PayNow redirects the buyer to after a successful checkout
	#[bpaf(long("paynow-return-url"), env("PAYNOW_RETURN_URL"))]
	pub(crate) paynow_return_url: String,
	/// The URL PayNow redirects the buyer to if they cancel checkout
	#[bpaf(long("paynow-cancel-url"), env("PAYNOW_CANCEL_URL"))]
	pub(crate) paynow_cancel_url: String,
	/// The base URL of the PayNow API, overridable to point at a local stub
	#[bpaf(
		long("paynow-api-base"),
		env("PAYNOW_API_BASE"),
		fallback(crate::paynow::DEFAULT_API_BASE.to_string())
	)]
	pub(crate) paynow_api_base: String,
	/// The URL to use for connecting to the database
	#[bpaf(long("database-url"), env("DATABASE_URL"))]
	pub(crate) database_url: String,
	/// Where to source client IPs from. By default, parsed IPs will simply be
	/// the connecting remote IP address. However, other options like
	/// RightmostXForwardedFor can be passed to change this behavior. When set
	/// to anything except ConnectInfo, make sure that the API is run behind a
	/// TRUSTED reverse proxy, and is not exposed to the internet otherwise.
	/// See https://docs.rs/axum-client-ip/latest/axum_client_ip/enum.ClientIpSource.html for availible choices.
	#[bpaf(
		long("client-ip-source"),
		env("CLIENT_IP_SOURCE"),
		fallback(ClientIpSource::ConnectInfo)
	)]
	pub(crate) client_ip_source: ClientIpSource,
	/// The name of the s3 bucket to use
	#[bpaf(long("s3-bucket-name"), env("S3_BUCKET_NAME"))]
	pub(crate) s3_bucket_name: String,
	/// The region of the s3 bucket to use
	#[bpaf(long("s3-bucket-region"), env("S3_BUCKET_REGION"))]
	pub(crate) s3_bucket_region: String,
	/// The endpoint of the s3 bucket to use
	#[bpaf(long("s3-bucket-endpoint"), env("S3_BUCKET_ENDPOINT"))]
	pub(crate) s3_bucket_endpoint: String,
	/// The public base url assets are served from
	#[bpaf(long("s3-public-url"), env("S3_PUBLIC_URL"))]
	pub(crate) s3_public_url: String,
	/// Secret salt for hashing tracked-link visitors. Falls back to the old
	/// `ADMIN_PASSWORD` so existing unique-visitor counts carry on.
	#[bpaf(long("link-hash-salt"), env("LINK_HASH_SALT"), env("ADMIN_PASSWORD"))]
	pub(crate) link_hash_salt: String,
	/// The origins allowed to make cross-origin requests to the API, comma
	/// seperated.
	#[bpaf(
		long("cors-origins"),
		env("CORS_ORIGINS"),
		argument::<String>("ORIGINS"),
		parse(parse_cors_origins),
		fallback_with(default_cors_origins)
	)]
	pub(crate) cors_origins: Vec<HeaderValue>,
	/// Origins of the admin dashboard, the only pages whose requests may
	/// authenticate with the session cookie. Comma seperated.
	#[bpaf(
		long("dashboard-origins"),
		env("DASHBOARD_ORIGINS"),
		argument::<String>("ORIGINS"),
		parse(parse_cors_origins),
		fallback_with(default_dashboard_origins)
	)]
	pub(crate) dashboard_origins: Vec<HeaderValue>,
	#[bpaf(
		long("oidc-issuer"),
		env("OIDC_ISSUER"),
		fallback("https://plus.polyfrost.org".to_string())
	)]
	pub(crate) oidc_issuer: String,
	#[bpaf(
		long("special-chat-target"),
		env("SPECIAL_CHAT_TARGETS"),
		argument::<String>("UUIDS"),
		parse(parse_special_chat_targets),
		fallback(Vec::new())
	)]
	pub(crate) special_chat_targets: Vec<uuid::Uuid>,
	#[bpaf(
		long("special-chat-auto-reply"),
		env("SPECIAL_CHAT_AUTO_REPLY"),
		argument::<String>("MESSAGE"),
		optional
	)]
	pub(crate) special_chat_auto_reply: Option<String>,
	/// Minecraft UUID of the shared Support account; support chats are disabled when unset
	#[bpaf(long("support-account-uuid"), env("SUPPORT_ACCOUNT_UUID"), argument::<uuid::Uuid>("UUID"), optional)]
	pub(crate) support_account_uuid: Option<uuid::Uuid>,
	/// Shared secret the support bridge authenticates `/v1/support` with
	#[bpaf(long("support-bridge-token"), env("SUPPORT_BRIDGE_TOKEN"), argument::<String>("TOKEN"), optional)]
	pub(crate) support_bridge_token: Option<String>,
	/// OAuth2 application used to link Discord accounts; linking is disabled when unset
	#[bpaf(long("discord-client-id"), env("DISCORD_CLIENT_ID"), fallback(String::new()))]
	pub(crate) discord_client_id: String,
	#[bpaf(
		long("discord-client-secret"),
		env("DISCORD_CLIENT_SECRET"),
		fallback(String::new())
	)]
	pub(crate) discord_client_secret: String,
	/// Must point at `/account/links/discord/callback` and be registered with Discord
	#[bpaf(
		long("discord-redirect-uri"),
		env("DISCORD_REDIRECT_URI"),
		fallback(String::new())
	)]
	pub(crate) discord_redirect_uri: String,
	/// Must point at `/api/v1/dashboard/discord/callback` and be registered with Discord
	#[bpaf(
		long("dashboard-discord-redirect-uri"),
		env("DASHBOARD_DISCORD_REDIRECT_URI"),
		fallback(String::new())
	)]
	pub(crate) dashboard_discord_redirect_uri: String,
	#[bpaf(
		long("oneclient-sync-bucket"),
		env("ONECLIENT_SYNC_BUCKET"),
		argument::<String>("BUCKET"),
		optional
	)]
	pub(crate) oneclient_sync_bucket: Option<String>,
	#[bpaf(
		long("perf-regression-webhook"),
		env("PERF_REGRESSION_WEBHOOK_URL"),
		argument::<String>("URL"),
		optional
	)]
	pub(crate) perf_regression_webhook: Option<String>,
	/// The settings staff change from the dashboard, created when first changed
	#[bpaf(
		long("settings-path"),
		env("SETTINGS_PATH"),
		fallback(PathBuf::from("settings.json"))
	)]
	pub(crate) settings_path: PathBuf,
	#[bpaf(
		long("eos-trusted-client-id"),
		env("EOS_TRUSTED_CLIENT_ID"),
		fallback(String::new())
	)]
	pub(crate) eos_trusted_client_id: String,
	#[bpaf(
		long("eos-trusted-client-secret"),
		env("EOS_TRUSTED_CLIENT_SECRET"),
		argument::<String>("SECRET"),
		map(Secret),
		fallback(Secret::default())
	)]
	pub(crate) eos_trusted_client_secret: Secret,
	#[bpaf(
		long("eos-deployment-id"),
		env("EOS_DEPLOYMENT_ID"),
		fallback(String::new())
	)]
	pub(crate) eos_deployment_id: String,
}

#[derive(Clone, Default)]
pub(crate) struct Secret(String);

impl Secret {
	pub(crate) fn expose(&self) -> &str {
		&self.0
	}

	pub(crate) fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
}

impl std::fmt::Debug for Secret {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(if self.0.is_empty() {
			"\"\""
		} else {
			"\"<redacted>\""
		})
	}
}

fn parse_bind_addrs(value: String) -> Result<Vec<SocketAddr>, std::net::AddrParseError> {
	value
		.split(',')
		.map(str::trim)
		.filter(|addr| !addr.is_empty())
		.map(SocketAddr::from_str)
		.collect()
}

fn default_bind_addrs() -> Result<Vec<SocketAddr>, std::net::AddrParseError> {
	parse_bind_addrs("[::]:8080,0.0.0.0:8080".to_owned())
}

fn parse_cors_origins(value: String) -> Result<Vec<HeaderValue>, InvalidHeaderValue> {
	value
		.split(',')
		.map(str::trim)
		.filter(|origin| !origin.is_empty())
		.map(HeaderValue::from_str)
		.collect()
}

fn default_cors_origins() -> Result<Vec<HeaderValue>, InvalidHeaderValue> {
	parse_cors_origins(
		"https://plus-admin.polyfrost.org,http://localhost:3000".to_owned(),
	)
}

fn default_dashboard_origins() -> Result<Vec<HeaderValue>, InvalidHeaderValue> {
	// Only production: a staging or local dashboard is the same site as its
	// backend, so trusting it from production would hand it the prod cookie.
	parse_cors_origins("https://plus-admin.polyfrost.org".to_owned())
}

fn parse_special_chat_targets(value: String) -> Result<Vec<uuid::Uuid>, uuid::Error> {
	let mut targets = Vec::new();
	for uuid in value
		.split(',')
		.map(str::trim)
		.filter(|uuid| !uuid.is_empty())
	{
		let uuid = uuid::Uuid::parse_str(uuid)?;
		if !targets.contains(&uuid) {
			targets.push(uuid);
		}
	}
	Ok(targets)
}

#[cfg(test)]
mod tests {
	use super::parse_special_chat_targets;

	#[test]
	fn special_chat_targets_are_deduplicated() {
		let a = "a5331404-0e77-440e-8bef-24c071dac1ae";
		let b = "b5331404-0e77-440e-8bef-24c071dac1ae";
		let parsed = parse_special_chat_targets(format!("{a}, {b} ,{a},"))
			.expect("the sample targets are valid uuids");
		assert_eq!(
			parsed,
			vec![
				uuid::Uuid::parse_str(a).expect("'a' is a valid uuid"),
				uuid::Uuid::parse_str(b).expect("'b' is a valid uuid")
			]
		);
		assert!(parse_special_chat_targets("not-a-uuid".to_owned()).is_err());
	}
}
