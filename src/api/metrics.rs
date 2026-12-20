//! Prometheus metrics on their own listener (`METRICS_ADDR`), so they stay off
//! the public port and still answer when the API itself is saturated.

use std::{
	fmt::Write as _,
	fs,
	net::SocketAddr,
	sync::atomic::{AtomicI64, Ordering},
};

use axum::{
	Router, extract::Request, extract::State, middleware::Next, response::Response,
	routing::get,
};
use tokio::{net::TcpListener, runtime::Handle};

use super::state::ApiState;

static IN_FLIGHT: AtomicI64 = AtomicI64::new(0);

/// Counts requests between arrival and response (or cancellation).
pub(super) async fn track_in_flight(request: Request, next: Next) -> Response {
	struct Guard;
	impl Drop for Guard {
		fn drop(&mut self) {
			IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
		}
	}

	IN_FLIGHT.fetch_add(1, Ordering::Relaxed);
	let _guard = Guard;
	next.run(request).await
}

pub(super) fn spawn(addr: SocketAddr, state: ApiState) {
	tokio::spawn(async move {
		let listener = match TcpListener::bind(addr).await {
			Ok(listener) => listener,
			Err(error) => {
				tracing::warn!(%addr, %error, "Unable to bind metrics listener");
				return;
			}
		};
		tracing::info!(%addr, "serving metrics");
		let app = Router::new()
			.route("/metrics", get(render))
			.with_state(state);
		if let Err(error) = axum::serve(listener, app).await {
			tracing::warn!(%error, "Metrics listener stopped");
		}
	});
}

async fn render(State(state): State<ApiState>) -> String {
	let mut out = String::new();
	let mut gauge = |name: &str, help: &str, value: f64| {
		let _ = writeln!(
			out,
			"# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}"
		);
	};

	gauge(
		"plus_http_requests_in_flight",
		"Requests being handled right now, including ones waiting on the database.",
		IN_FLIGHT.load(Ordering::Relaxed) as f64,
	);

	let pool = state.database.get_postgres_connection_pool();
	gauge(
		"plus_db_pool_connections",
		"Open database connections.",
		f64::from(pool.size()),
	);
	gauge(
		"plus_db_pool_idle",
		"Open database connections not checked out.",
		pool.num_idle() as f64,
	);

	let runtime = Handle::current().metrics();
	gauge(
		"plus_tokio_workers",
		"Tokio worker threads.",
		runtime.num_workers() as f64,
	);
	gauge(
		"plus_tokio_alive_tasks",
		"Tasks spawned and not yet finished.",
		runtime.num_alive_tasks() as f64,
	);
	gauge(
		"plus_tokio_global_queue_depth",
		"Tasks waiting in the runtime's shared queue for a worker.",
		runtime.global_queue_depth() as f64,
	);

	// try_read: a scrape must never queue behind the realtime locks. A missing
	// sample means the lock was held at scrape time.
	if let Ok(connections) = state.realtime.connections.try_read() {
		gauge(
			"plus_websocket_connections",
			"Registered websocket connections.",
			connections.len() as f64,
		);
	}

	// Linux 6.2 and later report the count as the size; older kernels report 0.
	let fds = fs::metadata("/proc/self/fd")
		.map(|fds| fds.len() as f64)
		.ok()
		.filter(|&count| count > 0.0)
		.or_else(|| Some(fs::read_dir("/proc/self/fd").ok()?.count() as f64));
	if let Some(fds) = fds {
		gauge("process_open_fds", "Open file descriptors.", fds);
	}
	// ponytail: assumes 4 KiB pages, true on the x86_64 hosts we run on
	if let Some(pages) = fs::read_to_string("/proc/self/statm")
		.ok()
		.and_then(|statm| statm.split_whitespace().nth(1)?.parse::<f64>().ok())
	{
		gauge(
			"process_resident_memory_bytes",
			"Resident memory.",
			pages * 4096.0,
		);
	}

	out
}
