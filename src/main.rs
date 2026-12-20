#![forbid(clippy::unwrap_used, unsafe_code)]
use std::io::{IsTerminal as _, stdout};

#[cfg(target_os = "linux")]
use tikv_jemallocator::Jemalloc;
use tracing_subscriber::{
	EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt as _,
};

use crate::{commands::backend_args, utils::diagnostics::spawn_signal_dumps};

mod api;
mod commands;
mod database;
mod paynow;
mod store;
mod utils;

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

#[tokio::main]
async fn main() {
	// Setup logging
	tracing_subscriber::registry()
		.with(fmt::layer().with_ansi(stdout().is_terminal()))
		.with(
			EnvFilter::try_from_default_env()
				.unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn")),
		)
		.init();

	// Setup TLS
	rustls::crypto::ring::default_provider()
		.install_default()
		.expect("Failed to install rustls crypto provider");

	let args = backend_args().run();

	match args.command {
		commands::Subcommand::Serve(args) => {
			spawn_signal_dumps();
			api::start(args).await;
		}
		commands::Subcommand::ProvisionPaynow(args) => {
			commands::provision::run(args).await;
		}
		commands::Subcommand::BackfillOrders(args) => {
			commands::backfill_orders::run(args).await;
		}
		commands::Subcommand::Reencrypt(args) => {
			commands::reencrypt::run(args).await;
		}
		commands::Subcommand::SupportGroups(args) => {
			commands::support_groups::run(args).await;
		}
	}
}
