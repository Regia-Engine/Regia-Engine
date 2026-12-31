// SPDX-License-Identifier: MPL-2.0
//! Logging (`docs/specs/10-core.md` § 1.3): `tracing` with an env filter, console output, an optional
//! file sink keeping the last N session logs, logcat on Android, and a panic hook that logs and flushes.
//!
//! Records from crates that use the `log` facade (wgpu, android-activity) are forwarded into `tracing`.
//!
//! Logging never blocks the frame thread on the console: when stderr is not a terminal (a pipe a
//! launcher may never read), console lines go through [`console::NonBlockingConsole`], a bounded
//! lossy queue with its own writer thread.

pub mod async_file;
pub mod console;
pub mod devenv;
pub mod export;
mod file;
#[cfg(target_os = "android")]
mod logcat;
mod platform;
pub mod retention;
pub mod ring;
pub mod session;
mod tick;

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::Registry;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt};

pub use async_file::{AsyncFileOptions, AsyncFileSink, AsyncFileStats};
pub use console::NonBlockingConsole;
pub use file::{FileSink, civil_date_time};
#[cfg(target_arch = "wasm32")]
mod browser;

pub use tick::{TickFormat, set_tick, tick};

use crate::profiling::FrameProfiler;

/// Environment variable that overrides [`LogConfig::filter`].
pub const FILTER_ENV: &str = "REGIA_LOG";

/// Environment variable naming a JSON-lines log file. Empty means no JSON log. Honored by
/// `regia::run` before the subscriber is installed (ADR-3968).
pub const JSON_LOG_ENV: &str = "REGIA_JSON_LOG";

/// An extra `tracing` layer installed on the root registry, before the filter and the other sinks.
pub type ExtraLogLayer = Box<dyn Layer<Registry> + Send + Sync>;

/// Boxes `layer` as an [`ExtraLogLayer`].
#[must_use]
pub fn box_extra_layer<L>(layer: L) -> ExtraLogLayer
where
    L: Layer<Registry> + Send + Sync + 'static,
{
    Box::new(layer)
}

/// Default filter: engine at `info`, chatty GPU crates at `warn`, the font database at `error`
/// (v0.5.1: its per-file "malformed font" warnings name a user's font paths; `regia_ui` counts
/// them into one `debug` line per launch instead), winit's UIKit event-loop state machine at
/// `error` (ADR-10753: winit 0.30.13 warns on every frame on iOS, because it sends `AboutToWait`
/// after its own redraw pass, which floods the log ring and the log file), and calloop's
/// `loop_logic` at `error` (ADR-16334: under KDE Wayland, calloop 0.13 in winit's event loop warns
/// "Received an event for non-existence source" when a source it removed within its own callback
/// still has an event queued, 27 to 80 harmless lines per session).
pub const DEFAULT_FILTER: &str = "info,wgpu_core=warn,wgpu_hal=warn,naga=warn,fontdb=error,winit::platform_impl::ios::app_state=error,calloop::loop_logic=error";

/// Whether the process subscriber keeps a callsite (ADR-4933).
///
/// `bevy_ecs` opens helper spans on every run: `schedule` and `multithreaded executor` per schedule
/// run, `check_conditions` per system per run on the single-threaded executor (with the system's
/// name copied into a new `String`), and a `par_for_each` span per new `QueryState` (with the query's
/// type names). [`FrameProfiler`] ignores them and the console and file layers would only format
/// their fields, so they cost a registry slot, an allocation and a field format each while nothing
/// reads them. On a phone that was 8 % of the main thread. They are dropped for every layer; the
/// per-system `system` span and `system_commands` (created once per system, timed by the profiler,
/// the context of every log line a system writes) are kept, as are all events and every other
/// crate's spans. With the `tracy` feature nothing is dropped, so Tracy still shows schedules.
#[must_use]
pub fn keeps_callsite(metadata: &tracing::Metadata<'_>) -> bool {
    if cfg!(feature = "tracy") || !metadata.is_span() {
        return true;
    }
    let target = metadata.target();
    let bevy_ecs = target == "bevy_ecs" || target.starts_with("bevy_ecs::");
    !bevy_ecs || matches!(metadata.name(), "system" | "system_commands")
}

/// Logging configuration.
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// `tracing` filter directives, e.g. `info,regia_render=debug`. Overridden by `REGIA_LOG`.
    pub filter: String,
    /// Directory for session log files (`user://logs` once the VFS is up). `None` disables the file sink.
    pub file_dir: Option<PathBuf>,
    /// How many session log files to keep in `file_dir`.
    pub max_files: usize,
    /// Install the panic hook that logs the panic with a backtrace and flushes the sinks.
    pub panic_hook: bool,
    /// Frame profiler to install as a layer, so every span is timed (`docs/specs/10-core.md` § 1.3).
    /// Keep a clone to read the results.
    pub profiler: Option<FrameProfiler>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            // Windows logs `audio_thread_priority` at info when MMCSS registration is off.
            // `DEFAULT_FILTER` stays the cross-platform string; only this Windows default
            // appends a directive that drops that target.
            filter: default_filter(),
            file_dir: None,
            max_files: 10,
            panic_hook: true,
            profiler: None,
        }
    }
}

/// The filter [`LogConfig::default`] installs. On Windows it also drops the
/// `audio_thread_priority` target.
#[must_use]
pub fn default_filter() -> String {
    #[cfg(windows)]
    {
        let mut filter = String::from(DEFAULT_FILTER);
        filter.push_str(",audio_thread_priority=off");
        filter
    }
    #[cfg(not(windows))]
    {
        String::from(DEFAULT_FILTER)
    }
}

/// Errors from [`init`].
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    /// The filter string could not be parsed.
    #[error("invalid log filter {filter:?}: {source}")]
    Filter {
        /// The rejected filter.
        filter: String,
        /// Parser error.
        source: tracing_subscriber::filter::ParseError,
    },
    /// The log directory or file could not be created.
    #[error("cannot open log file in {dir}: {source}")]
    File {
        /// Directory that was used.
        dir: PathBuf,
        /// IO error.
        source: std::io::Error,
    },
}

/// Longest [`LogGuard::flush`] waits for queued console lines to reach stderr (a stuck pipe must
/// not hang the exit or the panic hook).
pub const CONSOLE_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

/// Keeps the file sink alive; flushes it when dropped. Hold it for the lifetime of the app.
#[derive(Debug, Clone)]
pub struct LogGuard {
    file: Option<AsyncFileSink>,
    console: Option<NonBlockingConsole>,
}

impl LogGuard {
    /// Flushes buffered log output to disk, and waits (at most [`CONSOLE_FLUSH_TIMEOUT`]) for
    /// queued console lines to be written.
    pub fn flush(&self) {
        if let Some(console) = &self.console {
            console.flush_timeout(CONSOLE_FLUSH_TIMEOUT);
        }
        if let Some(file) = &self.file {
            file.flush();
        }
    }

    /// [`Self::flush`] for a process exit: waits at most `timeout` for the queued console lines
    /// and at most `timeout` for the file, so a stuck pipe or disk cannot hold the exit. `true`
    /// when both sinks are drained.
    pub fn flush_within(&self, timeout: Duration) -> bool {
        let console = self.console.as_ref().is_none_or(|c| c.flush_timeout(timeout));
        let file = self.file.as_ref().is_none_or(|f| f.flush_within(timeout));
        console && file
    }

    /// Console lines dropped because stderr was not being read (always 0 when stderr is a
    /// terminal or on Android).
    #[must_use]
    pub fn console_dropped(&self) -> u64 {
        self.console.as_ref().map_or(0, NonBlockingConsole::dropped)
    }

    /// Path of this session's log file, if the file sink is enabled.
    pub fn file_path(&self) -> Option<&std::path::Path> {
        self.file.as_ref().map(AsyncFileSink::path)
    }
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        self.flush();
    }
}

static INSTALLED: OnceLock<LogGuard> = OnceLock::new();

/// Current standard file-worker counters, or `None` before logging or when files are disabled.
/// Does not read the disk. Exposed through the existing `logs.read` agent result.
#[must_use]
pub fn file_stats() -> Option<AsyncFileStats> {
    INSTALLED
        .get()
        .and_then(|guard| guard.file.as_ref().map(AsyncFileSink::stats))
}

/// Longest [`flush`] waits for each sink: the process exits after it, so it may wait longer than
/// the panic hook's [`CONSOLE_FLUSH_TIMEOUT`], but a blocked stderr pipe or disk must not hold
/// the exit.
pub const EXIT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Flushes the logging [`init`] installed in this process (the console queue and the session
/// file, each bounded by [`EXIT_FLUSH_TIMEOUT`]). No destructor runs on `std::process::exit`, so the
/// guard's drop never flushes there: [`init`] registers this as a C-runtime exit hook (covering
/// `process::exit` on Linux, Android, macOS and iOS) and on Windows also registers a PE TLS
/// `DLL_PROCESS_DETACH` callback that drains queued session-file records during `ExitProcess`
/// without waiting on terminated worker threads. A Windows host that also needs piped console
/// stderr drained before `process::exit` calls this first. The engine's own immediate exits (the
/// fast exit, the exit watchdog, a deliberate exit) call it. Returns `true` when both sinks are
/// drained, or when logging was never installed.
///
/// Session-file and piped-console lines are queued. This call drains earlier accepted events;
/// a process killed without a flush may lose queued events.
pub fn flush() -> bool {
    flush_within(EXIT_FLUSH_TIMEOUT)
}

/// The process exit hook [`init`] registers: drains the installed sinks (bounded by
/// [`EXIT_FLUSH_TIMEOUT`] each) while the file worker thread still runs. Never unwinds into the C
/// runtime.
extern "C" fn flush_at_exit() {
    let _ = std::panic::catch_unwind(flush);
}

/// Windows `DLL_PROCESS_DETACH` drain: writes queued session-file records directly to the
/// duplicated OS file handle without waiting on background threads `ExitProcess` has already
/// terminated.
#[cfg(windows)]
fn drain_on_process_detach() {
    if let Some(guard) = INSTALLED.get()
        && let Some(file) = &guard.file
    {
        file.emergency_drain();
    }
}

/// [`flush`] with another bound per sink (the exit watchdog, which runs because something is
/// already stuck, waits less).
pub fn flush_within(timeout: Duration) -> bool {
    INSTALLED.get().is_none_or(|guard| guard.flush_within(timeout))
}

/// The first line of a session log whose process already had another global `tracing`
/// subscriber when [`init`] ran: engine events go to that subscriber, not to this file.
pub const FOREIGN_SUBSCRIBER_NOTE: &str = "regia: another tracing subscriber was installed before \
regia_core::log::init, so engine log lines go to it and not to this file or the engine console \
(remove the host's own subscriber, or add the engine's frame profiler to it as a layer)";

/// Serialises `init` so two overlapping first calls cannot both prune logs and install the panic hook.
static INIT_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Initialises logging once per process. Later calls (Android may run `android_main` again after an
/// activity restart) return the guard from the first call.
pub fn init(config: LogConfig) -> Result<LogGuard, LogError> {
    init_with_layer(config, None)
}

/// [`init`] plus an optional extra layer on the root registry (a JSON log, for example).
///
/// The extra layer is attached before the filter and the console and file sinks. A later call in
/// the same process returns the first guard and does not install `extra`.
pub fn init_with_layer(config: LogConfig, extra: Option<ExtraLogLayer>) -> Result<LogGuard, LogError> {
    init_configured(config, extra, AsyncFileOptions::default())
}

/// Initializes standard logging with custom worker bounds, optional JSONL and archival.
/// The first logging initialization in the process wins, as with [`init`].
/// File options apply only when `config.file_dir` is present. Keep the returned guard until exit.
pub fn init_with_file_options(config: LogConfig, options: AsyncFileOptions) -> Result<LogGuard, LogError> {
    init_configured(config, None, options)
}

fn init_configured(
    config: LogConfig,
    extra: Option<ExtraLogLayer>,
    options: AsyncFileOptions,
) -> Result<LogGuard, LogError> {
    if let Some(guard) = INSTALLED.get() {
        return Ok(guard.clone());
    }
    let _init = INIT_LOCK.lock();
    if let Some(guard) = INSTALLED.get() {
        return Ok(guard.clone());
    }
    let filter_text = crate::brand::env_var(FILTER_ENV).unwrap_or_else(|_| config.filter.clone());
    // Directives naming engine crates by their names from before the rename keep matching
    // (ADR-1429).
    let filter_text = crate::brand::current_log_filter(&filter_text).into_owned();
    let filter = EnvFilter::builder()
        .parse(&filter_text)
        .map_err(|source| LogError::Filter {
            filter: filter_text.clone(),
            source,
        })?;

    let file = match &config.file_dir {
        Some(dir) => Some(
            AsyncFileSink::create(dir, config.max_files, options).map_err(|source| LogError::File {
                dir: dir.clone(),
                source,
            })?,
        ),
        None => None,
    };

    let file_layer = file.clone().map(|sink| {
        fmt::layer()
            .with_ansi(false)
            .event_format(TickFormat(fmt::format().with_ansi(false)))
            .with_writer(sink)
            .boxed()
    });
    #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
    let stderr_is_terminal = std::io::IsTerminal::is_terminal(&std::io::stderr());
    // Not a terminal: possibly a pipe nobody drains. Never let a full pipe block the frame.
    #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
    let console = if stderr_is_terminal {
        None
    } else {
        NonBlockingConsole::spawn(std::io::stderr(), console::CONSOLE_QUEUE_LINES).ok()
    };
    #[cfg(any(target_os = "android", target_arch = "wasm32"))]
    let console: Option<NonBlockingConsole> = None;
    #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
    let console_layer = match &console {
        Some(writer) => fmt::layer()
            .with_ansi(false)
            .event_format(TickFormat(fmt::format().with_ansi(false)))
            .with_writer(writer.clone())
            .boxed(),
        None => fmt::layer()
            .with_ansi(stderr_is_terminal)
            .event_format(TickFormat(fmt::format().with_ansi(stderr_is_terminal)))
            .with_writer(std::io::stderr)
            .boxed(),
    };
    #[cfg(target_os = "android")]
    let console_layer = fmt::layer()
        .with_ansi(false)
        .event_format(TickFormat(
            fmt::format()
                .with_ansi(false)
                .without_time()
                .with_level(false)
                .with_target(false),
        ))
        .with_writer(logcat::Logcat)
        .boxed();

    #[cfg(target_arch = "wasm32")]
    let console_layer = fmt::layer()
        .with_ansi(false)
        .event_format(TickFormat(fmt::format().without_time().with_ansi(false)))
        .with_writer(browser::BrowserConsole)
        .boxed();

    #[cfg(feature = "tracy")]
    let tracy_layer = Some(tracing_tracy::TracyLayer::default());
    #[cfg(not(feature = "tracy"))]
    let tracy_layer: Option<tracing_subscriber::layer::Identity> = None;

    // A host (or a test harness) that set its own global subscriber first keeps it: engine events
    // go there. The session file then gets one line saying so instead of staying empty
    // (v08-po-windows-log-flush: vfx_lab's `fmt::init()` left a 0-byte log on the N150).
    let foreign = tracing::dispatcher::has_been_set();
    if foreign && let Some(sink) = &file {
        use std::io::Write as _;
        use tracing_subscriber::fmt::MakeWriter as _;
        let _ = writeln!(sink.make_writer(), "{FOREIGN_SUBSCRIBER_NOTE}");
    }
    // `try_init` also installs the `log` -> `tracing` bridge. It fails only if another subscriber is
    // already set (for example by a test harness); logging then goes there, which is fine.
    let _ = tracing_subscriber::registry()
        .with(extra)
        .with(filter)
        .with(tracing_subscriber::filter::filter_fn(keeps_callsite))
        .with(ring::RingLayer)
        .with(console_layer)
        .with(file_layer)
        .with(config.profiler.clone())
        .with(tracy_layer)
        .try_init();

    let guard = LogGuard { file, console };
    if config.panic_hook {
        install_panic_hook(guard.clone());
    }
    let guard = INSTALLED.get_or_init(|| guard).clone();
    // The session file and a piped console are queues: `std::process::exit` runs no destructor, so
    // without this the queued tail of the log is lost (no-op where the guard already drained them).
    #[cfg(windows)]
    let _ = crate::platform::windows::register_process_detach(drain_on_process_detach);
    if !crate::platform::at_exit(flush_at_exit) {
        tracing::warn!(target: "regia_core", "no exit hook: call regia_core::log::flush() before process::exit");
    }
    tracing::info!(target: "regia_core", "logging started (filter: {filter_text})");
    Ok(guard)
}

/// Flushes the log guard [`init`] installed in this process (nothing before the first `init`).
/// For an exit path that never returns to the guard's owner: on iOS `run_app` never returns, so
/// the runner ends the process itself (ADR-10753).
pub fn flush_installed() {
    if let Some(guard) = INSTALLED.get() {
        guard.flush();
    }
}

static PANIC_CALLBACK: OnceLock<fn()> = OnceLock::new();

/// Registers a function the panic hook calls after it logged the panic and before it flushes
/// (telemetry writes `summary.json` with it). Once per process; returns `false` when one is
/// already set. The function runs inside the panic hook: it must not panic or block for long.
pub fn set_panic_callback(callback: fn()) -> bool {
    PANIC_CALLBACK.set(callback).is_ok()
}

fn install_panic_hook(guard: LogGuard) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crate::telemetry::add(crate::telemetry::Counter::Panics, 1);
        crate::memory::capturing_backtrace(|| {
            let backtrace = std::backtrace::Backtrace::force_capture();
            tracing::error!(target: "panic", "{info}\nbacktrace:\n{backtrace}");
        });
        if let Some(callback) = PANIC_CALLBACK.get() {
            callback();
        }
        guard.flush();
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names of the spans a layer behind [`keeps_callsite`] sees created.
    #[derive(Clone, Default)]
    struct SeenSpans(std::sync::Arc<parking_lot::Mutex<Vec<&'static str>>>);

    impl<S: tracing::Subscriber> Layer<S> for SeenSpans {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0.lock().push(attrs.metadata().name());
        }
    }

    #[test]
    fn per_run_bevy_ecs_helper_spans_are_dropped_and_the_rest_kept() {
        let seen = SeenSpans::default();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(tracing_subscriber::filter::filter_fn(keeps_callsite))
                .with(seen.clone()),
        );
        let built = std::cell::Cell::new(0);
        tracing::dispatcher::with_default(&dispatch, || {
            let _a = tracing::info_span!(target: "bevy_ecs::schedule::executor::single_threaded", "check_conditions",
                name = { built.set(built.get() + 1); "x".to_string() })
            .entered();
            let _b = tracing::info_span!(target: "bevy_ecs::schedule::schedule", "schedule").entered();
            let _c = tracing::info_span!(target: "bevy_ecs::query::state", "par_for_each").entered();
            let _d = tracing::info_span!(target: "bevy_ecs::system::function_system", "system", name = "s")
                .entered();
            let _e =
                tracing::info_span!(target: "bevy_ecs::system::function_system", "system_commands").entered();
            let _f = tracing::info_span!(target: "bevy_ecsx", "schedule").entered();
            let _g = tracing::info_span!(target: "regia_ai", "state_tree_tick").entered();
        });
        let seen = seen.0.lock().clone();
        if cfg!(feature = "tracy") {
            assert_eq!(seen.len(), 7, "{seen:?}");
        } else {
            assert_eq!(seen, ["system", "system_commands", "schedule", "state_tree_tick"]);
            // A dropped callsite is disabled before its fields are evaluated: no `String` is built.
            assert_eq!(built.get(), 0);
        }
    }

    fn noop_callback() {}

    #[test]
    fn panic_callback_registers_once_per_process() {
        // No other test in this crate registers one; the callback is harmless if a panic test runs it.
        assert!(
            set_panic_callback(noop_callback),
            "the first registration is accepted"
        );
        assert!(
            !set_panic_callback(noop_callback),
            "later registrations are refused"
        );
        assert!(PANIC_CALLBACK.get().is_some());
    }

    #[test]
    fn default_filter_parses() {
        assert!(EnvFilter::builder().parse(DEFAULT_FILTER).is_ok());
    }

    /// ADR-10753: the iOS exit path may flush before or without `init`; that is a no-op.
    #[test]
    fn flush_installed_is_safe_in_any_state() {
        flush_installed();
        flush_installed();
    }

    /// ADR-10753: winit's per-frame UIKit state-machine warning is dropped; its errors and the
    /// rest of winit at `warn` are kept.
    #[test]
    fn default_filter_drops_the_winit_ios_frame_warning() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing_subscriber::layer::SubscriberExt;
        #[derive(Clone, Default)]
        struct Count(std::sync::Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> Layer<S> for Count {
            fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = Count::default();
        let filter = EnvFilter::builder()
            .parse(DEFAULT_FILTER)
            .expect("default filter");
        let subscriber = tracing_subscriber::registry().with(count.clone().with_filter(filter));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "winit::platform_impl::ios::app_state", "processing non `RedrawRequested` event");
            tracing::info!(target: "winit::platform_impl::ios::app_state", "processing `RedrawRequested`");
        });
        assert_eq!(
            count.0.load(Ordering::Relaxed),
            0,
            "the per-frame warning is dropped"
        );
        let filter = EnvFilter::builder()
            .parse(DEFAULT_FILTER)
            .expect("default filter");
        let subscriber = tracing_subscriber::registry().with(count.clone().with_filter(filter));
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: "winit::platform_impl::ios::app_state", "kept");
            tracing::warn!(target: "winit::platform_impl::ios::window", "kept");
        });
        assert_eq!(
            count.0.load(Ordering::Relaxed),
            2,
            "errors and other winit warnings are kept"
        );
    }

    /// ADR-16334: calloop's Wayland loop logs a harmless "non-existence source" warning on KDE
    /// (a source removed within its own callback still has a stale poll event); the default
    /// filter drops that warning and keeps calloop errors and everything else at `info`.
    #[test]
    fn default_filter_drops_the_calloop_non_existence_warning() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing_subscriber::layer::SubscriberExt;
        #[derive(Clone, Default)]
        struct Count(std::sync::Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> Layer<S> for Count {
            fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = Count::default();
        let filter = EnvFilter::builder()
            .parse(DEFAULT_FILTER)
            .expect("default filter");
        let subscriber = tracing_subscriber::registry().with(count.clone().with_filter(filter));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                target: "calloop::loop_logic",
                "[calloop] Received an event for non-existence source: TokenInner {{ .. }}"
            );
            tracing::info!(target: "calloop::loop_logic", "dispatching");
        });
        assert_eq!(
            count.0.load(Ordering::Relaxed),
            0,
            "the non-existence warning and info are dropped"
        );
        let filter = EnvFilter::builder()
            .parse(DEFAULT_FILTER)
            .expect("default filter");
        let subscriber = tracing_subscriber::registry().with(count.clone().with_filter(filter));
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: "calloop::loop_logic", "kept");
            tracing::info!(target: "regia_core", "kept");
        });
        assert_eq!(
            count.0.load(Ordering::Relaxed),
            2,
            "calloop errors and engine info are kept"
        );
    }

    /// v0.5.1: the default filter drops the font database's warnings and keeps its errors and
    /// everything else at `info`.
    #[test]
    fn default_filter_keeps_fontdb_errors_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing_subscriber::layer::SubscriberExt;
        #[derive(Clone, Default)]
        struct Count(std::sync::Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> Layer<S> for Count {
            fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = Count::default();
        let filter = EnvFilter::builder()
            .parse(DEFAULT_FILTER)
            .expect("default filter");
        let subscriber = tracing_subscriber::registry().with(count.clone().with_filter(filter));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "fontdb", "malformed font");
            tracing::info!(target: "fontdb", "loaded");
        });
        assert_eq!(
            count.0.load(Ordering::Relaxed),
            0,
            "fontdb warn and info are dropped"
        );
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(
                count.clone().with_filter(
                    EnvFilter::builder()
                        .parse(DEFAULT_FILTER)
                        .expect("default filter"),
                ),
            ),
            || {
                tracing::error!(target: "fontdb", "kept");
                tracing::info!(target: "regia_ui", "kept");
            },
        );
        assert_eq!(
            count.0.load(Ordering::Relaxed),
            2,
            "fontdb errors and engine info are kept"
        );
    }

    #[test]
    fn bad_filter_is_an_error() {
        let config = LogConfig {
            filter: "info,[".into(),
            ..LogConfig::default()
        };
        // Only meaningful when nothing initialised logging earlier in this test process.
        if INSTALLED.get().is_none() && crate::brand::env_var(FILTER_ENV).is_err() {
            assert!(matches!(init(config), Err(LogError::Filter { .. })));
        }
    }

    /// The Windows default drops `audio_thread_priority`. The shared constant does not change,
    /// so a non-Windows default stays equal to it.
    #[test]
    fn the_windows_default_filter_drops_audio_thread_priority() {
        let windows = format!("{DEFAULT_FILTER},audio_thread_priority=off");
        assert!(
            EnvFilter::builder().parse(&windows).is_ok(),
            "the Windows filter string parses"
        );
        if cfg!(windows) {
            assert_eq!(default_filter(), windows);
            assert_eq!(LogConfig::default().filter, windows);
        } else {
            assert_eq!(default_filter(), DEFAULT_FILTER);
            assert_eq!(LogConfig::default().filter, DEFAULT_FILTER);
            assert!(
                !default_filter().contains("audio_thread_priority"),
                "non-Windows defaults do not name that target"
            );
        }
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing_subscriber::layer::SubscriberExt;
        #[derive(Clone, Default)]
        struct Count(std::sync::Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> Layer<S> for Count {
            fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = Count::default();
        let filter = EnvFilter::builder().parse(&windows).expect("windows filter");
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(count.clone().with_filter(filter)),
            || {
                tracing::info!(target: "audio_thread_priority", "MMCSS registration failed");
                tracing::warn!(target: "audio_thread_priority", "still dropped");
                tracing::info!(target: "regia_audio", "kept");
            },
        );
        assert_eq!(
            count.0.load(Ordering::Relaxed),
            1,
            "audio_thread_priority is off; other info remains"
        );
    }
}
