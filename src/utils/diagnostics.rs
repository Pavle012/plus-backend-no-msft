#[cfg(all(tokio_unstable, target_os = "linux"))]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::{
	env, fs,
	time::{SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "linux")]
use jemalloc_pprof::PROF_CTL;
#[cfg(all(tokio_unstable, target_os = "linux"))]
use tokio::runtime::Handle;
use tokio::signal::unix::{SignalKind, signal};
#[cfg(target_os = "linux")]
use tokio::task::block_in_place;
#[cfg(target_os = "linux")]
use tracing::info;
use tracing::warn;

/// SIGUSR1 writes a task dump grouped by await point, SIGUSR2 a jemalloc heap
/// profile, both into the temp directory.
pub(crate) fn spawn_signal_dumps() {
	tokio::spawn(dump_on_signals());
}

async fn dump_on_signals() {
	let (Ok(mut tasks), Ok(mut heap)) = (
		signal(SignalKind::user_defined1()),
		signal(SignalKind::user_defined2()),
	) else {
		warn!("Unable to listen for diagnostic signals");
		return;
	};

	loop {
		tokio::select! {
			_ = tasks.recv() => write_task_dump().await,
			_ = heap.recv() => write_heap_profile().await,
		}
	}
}

#[cfg(target_os = "linux")]
fn write_report(name: &str, contents: &[u8]) {
	let stamp = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|elapsed| elapsed.as_secs())
		.unwrap_or_default();
	let path = env::temp_dir().join(format!("plus-{stamp}-{name}"));
	match fs::write(&path, contents) {
		Ok(()) => info!("Wrote {}", path.display()),
		Err(error) => warn!("Unable to write {}: {error}", path.display()),
	}
}

#[cfg(all(tokio_unstable, target_os = "linux"))]
async fn write_task_dump() {
	let dump = Handle::current().dump().await;
	let mut traces = HashMap::<String, usize>::new();
	for task in dump.tasks().iter() {
		*traces.entry(task.trace().to_string()).or_default() += 1;
	}

	let mut traces = traces.into_iter().collect::<Vec<_>>();
	traces.sort_unstable_by(|a, b| b.1.cmp(&a.1));
	let report = traces
		.iter()
		.map(|(trace, count)| format!("=== {count} tasks\n{trace}\n\n"))
		.collect::<String>();
	write_report("tasks.txt", report.as_bytes());
}

#[cfg(not(all(tokio_unstable, target_os = "linux")))]
async fn write_task_dump() {
	warn!("Task dumps need a Linux build with --cfg tokio_unstable");
}

#[cfg(target_os = "linux")]
async fn write_heap_profile() {
	let Some(ctl) = PROF_CTL.as_ref() else {
		warn!("jemalloc profiling is unavailable");
		return;
	};
	let mut ctl = ctl.lock().await;
	if !ctl.activated() {
		warn!("jemalloc profiling is off, start with MALLOC_CONF=prof:true,prof_active:true");
		return;
	}

	match block_in_place(|| ctl.dump_pprof()) {
		Ok(profile) => write_report("heap.pb.gz", &profile),
		Err(error) => warn!("Unable to dump heap profile: {error}"),
	}
}

#[cfg(not(target_os = "linux"))]
async fn write_heap_profile() {
	warn!("Heap profiles are only available on Linux");
}
