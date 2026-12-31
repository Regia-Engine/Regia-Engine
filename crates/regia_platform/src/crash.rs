// SPDX-License-Identifier: MPL-2.0
//! Crash reporting (`docs/specs/21-tooling-and-packaging.md` § 5): the panic hook writes a
//! self-contained crash report to `logs://crash-<timestamp>.txt`, and the pending reports are
//! listed/read/deleted by the reporter (`regia_crash`) and the agent protocol
//! (`diagnostics.crash_reports`).
//!
//! A crash report captures the panic message and backtrace, the build identity (version, git hash,
//! profile), OS/GPU/driver facts, the active level and frame count, and the last
//! [`CRASH_LOG_LINES`] log records from the ring buffer (`regia_core::log::ring`).
//!
//! Everything here is best-effort and panic-free: a crash reporter that panics would recurse into
//! itself. The hook chains to any previously installed hook — normally the `tracing` hook installed
//! by [`regia_core::log::init`], which also forwards to logcat on Android.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use regia_app::prelude::{Res, Resource, Time, bevy_ecs};
use regia_core::log::civil_date_time;

use crate::services::OsInfo;

/// Number of recent log lines captured into a crash report.
pub const CRASH_LOG_LINES: usize = 200;

/// File-name prefix of a crash report under `logs://`.
pub const CRASH_PREFIX: &str = "crash-";
/// File-name suffix of a crash report.
pub const CRASH_SUFFIX: &str = ".txt";

/// Build identity captured in every crash report (mirrors `build_info.json`, `specs/21` § 4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    /// The game's version.
    pub version: String,
    /// Short git hash.
    pub git_hash: String,
    /// Cargo profile (`dev`, `release` or `shipping`).
    pub profile: String,
    /// The engine version.
    pub engine: String,
}

impl BuildInfo {
    /// Compile-time build identity. Overridable through `REGIA_BUILD_VERSION`,
    /// `REGIA_GIT_HASH` and `REGIA_BUILD_PROFILE` (set in `.cargo/config.toml` or a build
    /// script, e.g. from the `git rev-parse` value `regia package` already records; `regia
    /// build-env` prints them).
    ///
    /// A field none of those set is taken from the game's [`GameBuild`] once
    /// [`register_game_build`] has run (`regia::build_info!()`): the game's own crate version
    /// instead of the engine's. Without one the version falls back to the engine version.
    pub fn detect() -> Self {
        Self::from_parts(
            EngineBuild {
                version: option_env!("REGIA_BUILD_VERSION"),
                git_hash: option_env!("REGIA_GIT_HASH"),
                profile: option_env!("REGIA_BUILD_PROFILE"),
            },
            GAME_BUILD.get(),
        )
    }

    /// The identity from the engine's compile-time values, each one the engine left unset filled
    /// from `game`.
    fn from_parts(engine: EngineBuild, game: Option<&GameBuild>) -> Self {
        let version = engine
            .version
            .or_else(|| game.map(|game| game.build_version.unwrap_or(game.crate_version)))
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        let git_hash = engine
            .git_hash
            .or_else(|| game.and_then(|game| game.git_hash))
            .unwrap_or("unknown");
        let profile = engine
            .profile
            .or_else(|| game.and_then(|game| game.profile))
            .unwrap_or(if cfg!(debug_assertions) { "dev" } else { "shipping" });
        Self {
            version: version.to_owned(),
            git_hash: git_hash.to_owned(),
            profile: profile.to_owned(),
            engine: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

/// The build-identity variables as the engine crate saw them at compile time (`None`: unset).
#[derive(Debug, Clone, Copy, Default)]
struct EngineBuild {
    version: Option<&'static str>,
    git_hash: Option<&'static str>,
    profile: Option<&'static str>,
}

/// The game crate's own build identity, read where `regia::build_info!()` expands: in the game
/// crate, so `crate_version` is the game's `CARGO_PKG_VERSION`, and a `cargo:rustc-env` line of
/// the game's build script reaches the `option_env!` fields too (such a line sets the variable for
/// the game crate only, never for the engine crates).
///
/// [`BuildInfo::detect`] uses it for every field the engine's compile-time variables leave unset.
/// `REGIA_GIT_HASH` still needs `regia build-env` (or `regia package`, or the game's build
/// script): no crate can read its own commit without one of them.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameBuild {
    /// The game crate's name (`CARGO_CRATE_NAME`).
    pub crate_name: &'static str,
    /// The game crate's version (`CARGO_PKG_VERSION`).
    pub crate_version: &'static str,
    /// `REGIA_BUILD_VERSION` in the game crate, when set.
    pub build_version: Option<&'static str>,
    /// `REGIA_GIT_HASH` in the game crate, when set.
    pub git_hash: Option<&'static str>,
    /// `REGIA_BUILD_PROFILE` in the game crate, when set.
    pub profile: Option<&'static str>,
}

static GAME_BUILD: OnceLock<GameBuild> = OnceLock::new();

/// Records the game's build identity for [`BuildInfo::detect`] and refreshes the crash context's
/// build identity when it is still the detected one (a host's own [`configure`] value stays).
/// The first registration wins; returns whether this one was recorded.
///
/// `regia::DefaultPlugins` calls this with the [`GameBuild`] resource a game inserted
/// (`app.insert_resource(regia::build_info!())`); a game may also call it from `main`.
pub fn register_game_build(game: GameBuild) -> bool {
    let before = BuildInfo::detect();
    if GAME_BUILD.set(game).is_err() {
        return GAME_BUILD.get() == Some(&game);
    }
    let mut ctx = context().lock().unwrap_or_else(PoisonError::into_inner);
    if ctx.build_info == before {
        ctx.build_info = BuildInfo::detect();
    }
    true
}

/// The [`GameBuild`] [`register_game_build`] recorded, if any.
pub fn game_build() -> Option<GameBuild> {
    GAME_BUILD.get().copied()
}

/// A pending crash report on disk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CrashFile {
    /// File name (no directory), e.g. `crash-2026-10-06_12-34-56.txt`.
    pub name: String,
    /// Full host path (for reading/deleting directly).
    pub path: PathBuf,
    /// Size in bytes.
    pub bytes: u64,
    /// Modification time, milliseconds since the Unix epoch (0 when unknown).
    pub modified_unix_ms: u64,
}

/// Whether a file name is a crash-report name (`crash-*.txt`).
pub fn is_crash_file_name(name: &str) -> bool {
    name.starts_with(CRASH_PREFIX) && name.ends_with(CRASH_SUFFIX)
}

/// Rejects names that are not a bare crash-report file name (path traversal guard).
fn valid_name(name: &str) -> bool {
    is_crash_file_name(name) && !name.contains('/') && !name.contains('\\') && !name.contains(':')
}

/// The process-global crash context, filled by [`configure`] and [`set_gpu_info`].
struct Context {
    logs_dir: Option<PathBuf>,
    build_info: BuildInfo,
    os_info: OsInfo,
    gpu_info: String,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            logs_dir: None,
            build_info: BuildInfo::detect(),
            os_info: OsInfo::unknown(),
            gpu_info: String::new(),
        }
    }
}

static CONTEXT: OnceLock<Mutex<Context>> = OnceLock::new();
static FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
static ACTIVE_LEVEL: OnceLock<Mutex<String>> = OnceLock::new();
static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

fn context() -> &'static Mutex<Context> {
    CONTEXT.get_or_init(|| Mutex::new(Context::default()))
}

fn active_level() -> &'static Mutex<String> {
    ACTIVE_LEVEL.get_or_init(|| Mutex::new(String::new()))
}

/// Configures crash reporting. Called once by [`crate::PlatformPlugin`] build; later calls update
/// the stored values.
pub fn configure(logs_dir: Option<PathBuf>, build_info: BuildInfo, os_info: OsInfo) {
    let mut ctx = context().lock().unwrap_or_else(PoisonError::into_inner);
    ctx.logs_dir = logs_dir;
    ctx.build_info = build_info;
    ctx.os_info = os_info;
}

/// Sets the GPU/driver description. The renderer (`regia_render`) calls this once it has chosen
/// an adapter, so real reports carry a `gpu:` line instead of the `(not reported)` placeholder.
pub fn set_gpu_info(info: impl Into<String>) {
    let mut ctx = context().lock().unwrap_or_else(PoisonError::into_inner);
    ctx.gpu_info = info.into();
}

/// The GPU/driver description last recorded by [`set_gpu_info`] (empty until the renderer reports
/// the chosen adapter).
pub fn gpu_info() -> String {
    context()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .gpu_info
        .clone()
}

/// Records the active level name. Call from the game when a level loads.
pub fn set_active_level(level: impl Into<String>) {
    *active_level().lock().unwrap_or_else(PoisonError::into_inner) = level.into();
}

/// Records the current frame count. Called once per frame by the platform plugin.
pub fn set_frame_count(frame: u64) {
    FRAME_COUNT.store(frame, Ordering::Relaxed);
}

/// `PostUpdate`: records the current frame count for crash reports.
pub(crate) fn update_frame_count(time: Res<Time>) {
    set_frame_count(time.frame_count());
}

/// The `logs://` directory crash reports are written to (`None` when not configured).
pub fn crash_dir() -> Option<PathBuf> {
    context()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .logs_dir
        .clone()
}

/// Where a panic report goes when no `logs://` folder was configured ([`configure`]): the settings
/// folder's `logs` (`regia_platform::paths::default_log_dir`: `<user dir>/logs`, or `<root>/logs`
/// under a data root). Always absolute, never the working directory; `None` where the OS names no
/// user folder (and on Android, where the folder needs the activity: `PlatformPlugin` configures it).
#[must_use]
pub fn default_crash_dir() -> Option<PathBuf> {
    #[cfg(not(target_os = "android"))]
    {
        crate::paths::default_log_dir().filter(|dir| dir.is_absolute())
    }
    #[cfg(target_os = "android")]
    {
        None
    }
}

/// Installs the crash-report panic hook, chaining to any previously installed hook. Idempotent.
pub fn install_panic_hook() {
    if HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    // Read the account names now: a report written from the hook then reads no environment.
    let _ = regia_core::privacy::account_names();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        write_crash_report(info);
        previous(info);
    }));
}

/// Writes a crash report for `info` to `logs://crash-<timestamp>.txt`, best-effort. Returns the
/// written path. Never panics; on failure (no directory configured, IO error) returns `None`.
pub fn write_crash_report(info: &std::panic::PanicHookInfo<'_>) -> Option<PathBuf> {
    let message = payload_message(info.payload());
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown>".to_owned());
    let backtrace = regia_core::memory::capturing_backtrace(std::backtrace::Backtrace::force_capture);

    let (logs_dir, build, os, gpu, frame, level) = snapshot();
    // A tool or test that never configured `logs://` still logs its panic in the settings
    // folder, never the working directory (ADR-16006).
    let logs_dir = logs_dir.or_else(default_crash_dir)?;

    let recent = regia_core::log::ring::recent(&regia_core::log::ring::LogQuery {
        limit: Some(CRASH_LOG_LINES),
        ..Default::default()
    })
    .0;

    let backtrace_text = regia_core::memory::capturing_backtrace(|| backtrace.to_string());
    let sections = sections_text();
    let text = format_report(&ReportParts {
        unix_ms: unix_ms_now(),
        headline: "panic",
        message,
        location: &location,
        backtrace: &backtrace_text,
        build: &build,
        os: &os,
        gpu: &gpu,
        frame,
        active_level: &level,
        recent: &recent,
        sections: &sections,
    });
    write_to_dir(&logs_dir, &text)
}

/// Writes a crash report for a lost GPU device or window surface (no panic) to
/// `logs://crash-<timestamp>.txt`, so the next launch's reporter (`regia_crash`) uploads it like a
/// panic report (ADR-2307). `kind` is `device_lost` or `surface_unavailable` and heads the report
/// (`<kind>: <reason>: <message>` where a panic report has `panic: ...`); the registered sections
/// ([`add_report_section`]: the renderer's `gpu breadcrumbs:` block names the passes the GPU was
/// most likely inside) follow the runtime block. `exit_code` is the code the process exits with.
/// Best-effort and panic-free; `None` when no directory is configured or the write fails.
pub fn write_device_lost_report(kind: &str, reason: &str, message: &str, exit_code: u8) -> Option<PathBuf> {
    let (logs_dir, build, os, gpu, frame, level) = snapshot();
    let logs_dir = logs_dir.or_else(default_crash_dir)?;
    let recent = regia_core::log::ring::recent(&regia_core::log::ring::LogQuery {
        limit: Some(CRASH_LOG_LINES),
        ..Default::default()
    })
    .0;
    let headline_message = format!("{reason}: {message}");
    let backtrace =
        format!("no backtrace: {kind}; the game stopped rendering and exits with code {exit_code}");
    let sections = sections_text();
    let text = format_report(&ReportParts {
        unix_ms: unix_ms_now(),
        headline: kind,
        message: &headline_message,
        location: "regia_render::gpu_health (device-lost callback)",
        backtrace: &backtrace,
        build: &build,
        os: &os,
        gpu: &gpu,
        frame,
        active_level: &level,
        recent: &recent,
        sections: &sections,
    });
    write_to_dir(&logs_dir, &text)
}

/// The engine's allocators (`regia_core::memory::TaggingAllocator`, or this header-free one for a
/// shipped game) run the allocation-failure hook that [`install_alloc_failure_report`] sets
/// (ADR-11031).
pub use regia_core::memory::ReportingAllocator;

/// [`write_alloc_failure_report`]'s headline: an allocation the global allocator refused.
pub const OUT_OF_MEMORY: &str = "out_of_memory";

/// Guards concurrent `out_of_memory` report writes without permanently locking out a later
/// aborting OOM if an earlier unwrapped `try_reserve` failed and the process survived (ADR-11760).
static ALLOC_REPORT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static ALLOC_REPORT_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Writes an `out_of_memory` crash report for a failed allocation of `layout` to
/// `logs://crash-<timestamp>.txt`, so an out-of-memory abort leaves the same report and
/// next-launch upload offer as a panic (ADR-11031). Runs inside the global allocator (from the
/// hook [`install_alloc_failure_report`] sets, or from a host's own hook): it takes no lock it
/// cannot `try_lock` (a failure while this thread holds the crash context or the log ring skips
/// that part), and allocates only the report text. Best-effort and panic-free; `None` when no
/// directory is configured or the write fails.
pub fn write_alloc_failure_report(layout: std::alloc::Layout) -> Option<PathBuf> {
    let (logs_dir, build, os, gpu, frame, level) = try_snapshot();
    let logs_dir = logs_dir?;
    let mut recent = Vec::new();
    let _ = regia_core::log::ring::try_for_each_recent(CRASH_LOG_LINES, |r| recent.push(r.clone()));
    let stats = regia_core::memory::alloc_failures();
    let message = format!(
        "memory allocation of {} bytes (align {}) failed; {} failed allocation(s) so far, {} handled \
         by their caller, largest {} bytes",
        layout.size(),
        layout.align(),
        stats.failures,
        stats.handled,
        stats.largest_size,
    );
    let backtrace = alloc_failure_backtrace();
    let sections = sections_text();
    let text = format_report(&ReportParts {
        unix_ms: unix_ms_now(),
        headline: OUT_OF_MEMORY,
        message: &message,
        location: "regia_core::memory (allocation-failure hook)",
        backtrace: &backtrace,
        build: &build,
        os: &os,
        gpu: &gpu,
        frame,
        active_level: &level,
        recent: &recent,
        sections: &sections,
    });
    write_to_dir(&logs_dir, &text)
}

/// The hook [`install_alloc_failure_report`] sets: writes an `out_of_memory` report on an
/// allocation refusal, replacing any earlier report from this surviving process so an unwrapped
/// fallible attempt (`try_reserve` outside `regia_core::memory::fallible`) never blocks a later
/// aborting out-of-memory failure from leaving its own report (ADR-11760). Concurrent refusals
/// skip while a write is already in flight, and the latest written path stays in
/// [`alloc_failure_report_path`].
fn report_alloc_failure_once(layout: std::alloc::Layout) {
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            ALLOC_REPORT_IN_FLIGHT.store(false, Ordering::Release);
        }
    }
    if ALLOC_REPORT_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // Another thread is writing the report: the abort that follows this refusal would cut
        // it short, so wait for it (bounded, in case that writer is stuck).
        wait_while_set(&ALLOC_REPORT_IN_FLIGHT, ALLOC_WAIT_STEPS);
        return;
    }
    let _release = Release;
    let Some(path) = write_alloc_failure_report(layout) else {
        return;
    };
    if let Ok(mut slot) = ALLOC_REPORT_PATH.try_lock()
        && let Some(previous) = slot.replace(path.clone())
        && previous != path
    {
        let _ = std::fs::remove_file(previous);
    }
}

/// Sets the allocation-failure hook to write one `out_of_memory` report per process
/// ([`write_alloc_failure_report`]), unless the host already set a hook of its own (that one
/// stays; it can call [`write_alloc_failure_report`] itself). [`crate::PlatformPlugin`] calls this
/// with [`install_panic_hook`]. Returns whether the engine's hook was set. Only has an effect when
/// a `TaggingAllocator` or [`ReportingAllocator`] is the global allocator.
pub fn install_alloc_failure_report() -> bool {
    // Read the account names now: the hook runs inside the allocator and must not read the
    // environment.
    let _ = regia_core::privacy::account_names();
    regia_core::memory::set_alloc_failure_hook_if_unset(report_alloc_failure_once)
}

/// The report the engine's allocation-failure hook wrote (`None` until one was written).
#[must_use]
pub fn alloc_failure_report_path() -> Option<PathBuf> {
    ALLOC_REPORT_PATH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Steps of [`wait_while_set`] and [`try_lock_for`] in the allocation-failure path, 1 ms each.
const ALLOC_WAIT_STEPS: u32 = 2_000;

/// Waits while `flag` is set, sleeping 1 ms per step, for at most `steps` steps.
fn wait_while_set(flag: &AtomicBool, steps: u32) {
    for _ in 0..steps {
        if !flag.load(Ordering::Acquire) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// `try_lock` repeated for up to `steps` steps of 1 ms: another thread holding the lock briefly
/// (`crash_dir`, `set_gpu_info`) releases it, while one held by this thread never blocks.
fn try_lock_for<T>(mutex: &Mutex<T>, steps: u32) -> std::sync::TryLockResult<std::sync::MutexGuard<'_, T>> {
    let mut result = mutex.try_lock();
    for _ in 0..steps {
        if !matches!(result, Err(std::sync::TryLockError::WouldBlock)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        result = mutex.try_lock();
    }
    result
}

/// The allocation-failure report's backtrace. Skipped when this thread may hold std's backtrace
/// lock (the failed allocation came from inside a capture): capturing again would wait on it.
fn alloc_failure_backtrace() -> String {
    if regia_core::memory::capturing_backtrace_now() {
        return "not captured: the allocation failed while this thread was capturing a backtrace".to_owned();
    }
    regia_core::memory::capturing_backtrace(|| std::backtrace::Backtrace::force_capture().to_string())
}

/// [`snapshot`] without blocking for long: the crash context is retried for a short while (a
/// thread holding it briefly lets go; one that holds it while its own allocation failed gives up
/// after the retries), and the active level is read with one `try_lock`.
fn try_snapshot() -> (Option<PathBuf>, BuildInfo, OsInfo, String, u64, String) {
    let (logs_dir, build, os, gpu) = match try_lock_for(context(), ALLOC_WAIT_STEPS) {
        Ok(ctx) => (
            ctx.logs_dir.clone(),
            ctx.build_info.clone(),
            ctx.os_info.clone(),
            ctx.gpu_info.clone(),
        ),
        Err(std::sync::TryLockError::Poisoned(p)) => {
            let ctx = p.into_inner();
            (
                ctx.logs_dir.clone(),
                ctx.build_info.clone(),
                ctx.os_info.clone(),
                ctx.gpu_info.clone(),
            )
        }
        Err(std::sync::TryLockError::WouldBlock) => {
            return (
                None,
                BuildInfo::detect(),
                OsInfo::unknown(),
                String::new(),
                0,
                String::new(),
            );
        }
    };
    let frame = FRAME_COUNT.load(Ordering::Relaxed);
    let level = match active_level().try_lock() {
        Ok(level) => level.clone(),
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().clone(),
        Err(std::sync::TryLockError::WouldBlock) => String::new(),
    };
    (logs_dir, build, os, gpu, frame, level)
}

/// Text of one crash-report section, produced when a report is written. It must be quick,
/// must not block for long and must not panic (it may run inside the panic hook).
pub type ReportSection = fn() -> String;

static SECTIONS: Mutex<Vec<(&'static str, ReportSection)>> = Mutex::new(Vec::new());

/// Registers `section` under `name` (replacing a section of the same name). Every crash report
/// written afterwards (panic or device loss) carries its text, when not empty, after the runtime
/// block. The renderer registers `gpu_breadcrumbs` (ADR-2307).
pub fn add_report_section(name: &'static str, section: ReportSection) {
    let mut sections = SECTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    sections.retain(|(n, _)| *n != name);
    sections.push((name, section));
}

/// The registered section names, in registration order.
#[must_use]
pub fn report_sections() -> Vec<&'static str> {
    SECTIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(n, _)| *n)
        .collect()
}

/// The registered sections' text. The list is read with `try_lock` only (a panic while this
/// thread registers a section must not deadlock the hook).
fn sections_text() -> String {
    let list: Vec<ReportSection> = match SECTIONS.try_lock() {
        Ok(s) => s.iter().map(|(_, f)| *f).collect(),
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().iter().map(|(_, f)| *f).collect(),
        Err(std::sync::TryLockError::WouldBlock) => return String::new(),
    };
    let mut out = String::new();
    for section in list {
        let text = section();
        if !text.trim().is_empty() {
            out.push_str(text.trim_end());
            out.push('\n');
        }
    }
    out
}

/// Reads the globals needed for a report (cheap copies; never blocks on anything but the two small
/// mutexes, and recovers from poisoning).
fn snapshot() -> (Option<PathBuf>, BuildInfo, OsInfo, String, u64, String) {
    let ctx = context().lock().unwrap_or_else(PoisonError::into_inner);
    let logs_dir = ctx.logs_dir.clone();
    let build = ctx.build_info.clone();
    let os = ctx.os_info.clone();
    let gpu = ctx.gpu_info.clone();
    drop(ctx);
    let frame = FRAME_COUNT.load(Ordering::Relaxed);
    let level = active_level()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    (logs_dir, build, os, gpu, frame, level)
}

/// The panic payload as text, handling the common `&str` / `String` cases.
fn payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(non-string panic payload)")
}

/// The inputs of a report, split out so the formatting is unit-testable.
struct ReportParts<'a> {
    unix_ms: u64,
    /// `panic` for the panic hook; `device_lost` or `surface_unavailable` for
    /// [`write_device_lost_report`].
    headline: &'a str,
    message: &'a str,
    location: &'a str,
    backtrace: &'a str,
    build: &'a BuildInfo,
    os: &'a OsInfo,
    gpu: &'a str,
    frame: u64,
    active_level: &'a str,
    recent: &'a [regia_core::log::ring::LogRecord],
    /// The registered sections' text ([`add_report_section`]), already formatted.
    sections: &'a str,
}

/// What a crash report keeps of one field: the text through `regia_core::privacy::scrub_crash`
/// (secrets the game registered with `add_secret` and long hex keys to `[redacted]`, home folder
/// to `~`, `password=` values to `[redacted]`, email addresses to `[email]`, the account name as a
/// folder to `[user]`). Every field of a report goes through the same scrub, so a panic message, a
/// source path in the location or a backtrace frame, a GPU string or a registered section can no
/// more carry a user name or a token than a log line can (ADR-3285, ADR-14441). Waits at most
/// 50 ms for the secret registry, then fails closed (every word of twelve or more characters with
/// a digit hidden). A field never gains the `[registry busy]` line: that line belongs once at the
/// end of a whole report, and a field may be a file name or an upload header.
pub fn scrub_field(text: &str) -> String {
    regia_core::privacy::crash_snapshot().scrub(text)
}

/// Renders the report body, every field through one snapshot of the secret registry (one bounded
/// wait per report, not per field). When the registry stayed locked the fields are scrubbed
/// fail-closed and the report ends with a `[registry busy]` line. Never panics.
fn format_report(parts: &ReportParts<'_>) -> String {
    let snapshot = regia_core::privacy::crash_snapshot();
    let mut text = format_report_with(parts, &|field| snapshot.scrub(field));
    if !snapshot.is_complete() {
        let _ = writeln!(text, "{}", regia_core::privacy::REGISTRY_BUSY);
    }
    text
}

/// [`format_report`] with the field scrubber injected (tests plant a home folder of their own).
fn format_report_with(parts: &ReportParts<'_>, scrub: &dyn Fn(&str) -> String) -> String {
    let message = scrub(parts.message);
    let location = scrub(parts.location);
    let version = scrub(&parts.build.version);
    let git_hash = scrub(&parts.build.git_hash);
    let profile = scrub(&parts.build.profile);
    let engine = scrub(&parts.build.engine);
    let os = scrub(&parts.os.os);
    let os_version = scrub(&parts.os.version);
    let device_model = scrub(&parts.os.device_model);
    let gpu = scrub(parts.gpu);
    let active_level = scrub(parts.active_level);
    let sections = scrub(parts.sections);
    let backtrace = scrub(parts.backtrace);
    let headline = scrub(parts.headline);
    let mut text = String::with_capacity(8192);
    let _ = writeln!(text, "Regia Engine crash report");
    let _ = writeln!(text, "====================");
    let _ = writeln!(text, "unix_ms: {}", parts.unix_ms);
    let _ = writeln!(text);
    let _ = writeln!(text, "{headline}: {message}");
    let _ = writeln!(text, "location: {location}");
    let _ = writeln!(text);
    let _ = writeln!(text, "build:");
    let _ = writeln!(text, "  version: {version}");
    let _ = writeln!(text, "  git: {git_hash}");
    let _ = writeln!(text, "  profile: {profile}");
    let _ = writeln!(text, "  engine: {engine}");
    let _ = writeln!(text);
    let _ = writeln!(text, "system:");
    let _ = writeln!(text, "  os: {os} ({os_version})");
    let _ = writeln!(text, "  device: {device_model}");
    let _ = writeln!(text, "  ram_bytes: {}", parts.os.total_ram_bytes);
    let _ = writeln!(text, "  cpus: {}", parts.os.cpu_count);
    let _ = writeln!(
        text,
        "  gpu: {}",
        if gpu.is_empty() {
            "(not reported)"
        } else {
            gpu.as_str()
        }
    );
    let _ = writeln!(text);
    let _ = writeln!(text, "runtime:");
    let _ = writeln!(text, "  frame: {}", parts.frame);
    let _ = writeln!(
        text,
        "  active_level: {}",
        if active_level.is_empty() {
            "(none)"
        } else {
            active_level.as_str()
        }
    );
    let _ = writeln!(text);
    if !sections.is_empty() {
        let _ = writeln!(text, "{}", sections.trim_end());
        let _ = writeln!(text);
    }
    let _ = writeln!(text, "backtrace:\n{backtrace}");
    let _ = writeln!(text);
    let _ = writeln!(text, "recent logs (last {}):", CRASH_LOG_LINES);
    if parts.recent.is_empty() {
        let _ = writeln!(text, "  (log ring empty — logging was not initialized)");
    }
    for record in parts.recent {
        let _ = writeln!(
            text,
            "  {} {} @{}ms {}",
            scrub(&record.level),
            scrub(&record.target),
            record.unix_ms,
            scrub(&record.message)
        );
    }
    text
}

/// Writes `text` to `dir/crash-<timestamp>.txt`, uniquifying the name on collision. Never panics.
fn write_to_dir(dir: &Path, text: &str) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil_date_time(secs);
    let stem = format!("{CRASH_PREFIX}{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}");
    let mut path = dir.join(format!("{stem}{CRASH_SUFFIX}"));
    let mut n = 1u32;
    // `create_new` claims the name atomically, so two panics in the same second cannot both win it.
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                // The file closes at the end of this block, before any remove below (a block, not
                // `drop`: on wasm32 `File` has no `Drop` impl and clippy's `drop_non_drop` rejects the call,
                // ADR-11334).
                let written = {
                    use std::io::Write;
                    let mut file = file;
                    file.write_all(text.as_bytes()).is_ok()
                };
                if !written {
                    // A partial report (a full disk mid-backtrace) would be listed and uploaded
                    // as a whole one next launch: remove it (audit 11-03 crash L4, ADR-2396).
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                prune_dir(dir, &path, MAX_CRASH_FILES, MAX_CRASH_BYTES);
                return Some(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                path = dir.join(format!("{stem}_{n}{CRASH_SUFFIX}"));
                n = n.checked_add(1)?;
            }
            Err(_) => return None,
        }
    }
}

/// Most crash-report files (pending and `.rejected`) kept in the crash directory.
const MAX_CRASH_FILES: usize = 32;
/// Most total bytes of crash-report files kept in the crash directory.
const MAX_CRASH_BYTES: u64 = 64 * 1024 * 1024;

/// Deletes the oldest crash-report files (`crash-*.txt` and quarantined `crash-*.txt.rejected`)
/// until at most `max_files` files and `max_bytes` bytes remain. `keep` (the report just written)
/// is never deleted. Only names the engine writes (`written_stamp`) are counted or deleted, so
/// another `crash-*.txt` file in the folder stays. Names dated more than a day in the future go
/// first: a wrong clock wrote them, and they must not push out the real latest reports. Never
/// panics.
fn prune_dir(dir: &Path, keep: &Path, max_files: usize, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(String, PathBuf, u64)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            let stem = name.strip_suffix(".rejected").unwrap_or(&name);
            written_stamp(stem)?;
            let meta = e.metadata().ok()?;
            meta.is_file().then(|| (name, e.path(), meta.len()))
        })
        .collect();
    let future = future_stamp();
    // The timestamped names sort oldest first, after the future-dated ones.
    files.sort_by_cached_key(|f| {
        let plausible = written_stamp(&f.0).is_some_and(|stamp| stamp <= future.as_str());
        (plausible, order_key(&f.0))
    });
    let mut count = files.len();
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    for (_, path, len) in &files {
        if count <= max_files && total <= max_bytes {
            break;
        }
        if path == keep {
            continue;
        }
        if std::fs::remove_file(path).is_ok() {
            count -= 1;
            total = total.saturating_sub(*len);
        }
    }
}

/// The newest `YYYY-MM-DD_HH-MM-SS` stamp that still counts as written by a correct clock: one
/// day from now, so a small clock correction does not reorder recent files.
pub(crate) fn future_stamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (y, mo, d, h, mi, s) = civil_date_time(now.saturating_add(86_400));
    format!("{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}")
}

/// The `YYYY-MM-DD_HH-MM-SS` part of a report name the engine writes: `crash-<stamp>[_<n>].txt`
/// or `crash-<stamp>[_<n>]-native.txt`, with or without `.rejected`. `None` for any other name.
fn written_stamp(name: &str) -> Option<&str> {
    const STAMP: &[u8; 19] = b"dddd-dd-dd_dd-dd-dd";
    let name = name.strip_suffix(".rejected").unwrap_or(name);
    let stem = name.strip_prefix(CRASH_PREFIX)?.strip_suffix(CRASH_SUFFIX)?;
    let (stamp, rest) = stem.split_at_checked(STAMP.len())?;
    let stamp_ok = stamp.bytes().zip(STAMP).all(|(b, &want)| {
        if want == b'd' {
            b.is_ascii_digit()
        } else {
            b == want
        }
    });
    let rest = rest.strip_suffix("-native").unwrap_or(rest);
    let rest_ok = rest.is_empty()
        || rest
            .strip_prefix('_')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    (stamp_ok && rest_ok).then_some(stamp)
}

/// Lists pending crash reports in the crash directory, oldest first.
pub fn pending() -> Vec<CrashFile> {
    let Some(dir) = crash_dir() else {
        return Vec::new();
    };
    list_dir(&dir)
}

/// Reads one crash report by its file name (see [`CrashFile::name`]).
pub fn read(name: &str) -> Option<String> {
    if !valid_name(name) {
        return None;
    }
    read_from(&crash_dir()?, name)
}

/// Deletes one crash report by its file name.
pub fn remove(name: &str) -> std::io::Result<()> {
    if !valid_name(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a crash-report file name",
        ));
    }
    let Some(dir) = crash_dir() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "crash directory not configured",
        ));
    };
    remove_from(&dir, name)
}

fn list_dir(dir: &Path) -> Vec<CrashFile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<CrashFile> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(valid_name))
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            let meta = std::fs::metadata(&path).ok()?;
            Some(CrashFile {
                name,
                modified_unix_ms: meta.modified().ok().and_then(modified_unix_ms).unwrap_or(0),
                bytes: meta.len(),
                path,
            })
        })
        .collect();
    files.sort_by_cached_key(|f| order_key(&f.name));
    files
}

/// Oldest-first sort key of a crash file name: the timestamp stem, then the numeric collision suffix
/// (`_2` before `_10`; the unsuffixed name first).
fn order_key(name: &str) -> (String, u32) {
    let base = name.strip_suffix(CRASH_SUFFIX).unwrap_or(name);
    match base.rsplit_once('_') {
        Some((stem, n)) if stem.contains('_') => match n.parse::<u32>() {
            Ok(n) => (stem.to_owned(), n),
            Err(_) => (base.to_owned(), 0),
        },
        _ => (base.to_owned(), 0),
    }
}

fn read_from(dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(name)).ok()
}

fn remove_from(dir: &Path, name: &str) -> std::io::Result<()> {
    std::fs::remove_file(dir.join(name))
}

fn unix_ms_now() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        crate::platform::unix_millis()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

fn modified_unix_ms(modified: SystemTime) -> Option<u64> {
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

/// Saves a nonfatal hang report with already captured thread stacks.
/// The whole report passes through the standard privacy scrubber and appears in
/// [`pending`], so `diagnostics.crash_reports` can list/read it. No capture runs in
/// the panic hook. `None` means no configured logs directory or a write failure.
pub fn write_hang_report(reason: &str, stacks: &str) -> Option<PathBuf> {
    let (logs_dir, build, os, gpu, frame, level) = snapshot();
    let logs_dir = logs_dir.or_else(default_crash_dir)?;
    let recent = regia_core::log::ring::recent(&regia_core::log::ring::LogQuery {
        limit: Some(CRASH_LOG_LINES),
        ..Default::default()
    })
    .0;
    let text = format_report(&ReportParts {
        unix_ms: unix_ms_now(),
        headline: "hang",
        message: reason,
        location: "watchdog thread snapshot",
        backtrace: stacks,
        build: &build,
        os: &os,
        gpu: &gpu,
        frame,
        active_level: &level,
        recent: &recent,
        sections: "",
    });
    write_hang_to_dir(&logs_dir, &text)
}

/// Publish a complete hang report atomically without replacing an existing name.
/// A hard link from a hidden, fully written staging file is an atomic no-replace
/// publication on the same filesystem. Readers never see a partial report.
fn write_hang_to_dir(dir: &Path, text: &str) -> Option<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir).ok()?;
    let mut staging;
    // The file closes at the end of this block, before the rename or remove below (a block, not
    // `drop`: on wasm32 `File` has no `Drop` impl and clippy's `drop_non_drop` rejects the call, ADR-11334).
    let written = {
        let mut file = loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            staging = dir.join(format!(".hang-{}-{n}.tmp", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staging)
            {
                Ok(file) => break file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        };
        file.write_all(text.as_bytes()).is_ok()
    };
    let result = if written {
        let secs = unix_ms_now() / 1000;
        let (y, mo, d, h, mi, s) = civil_date_time(secs);
        let stem = format!("{CRASH_PREFIX}{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}");
        let mut suffix = 0u64;
        loop {
            let name = if suffix == 0 {
                format!("{stem}{CRASH_SUFFIX}")
            } else {
                format!("{stem}_{suffix}{CRASH_SUFFIX}")
            };
            let path = dir.join(name);
            match std::fs::hard_link(&staging, &path) {
                Ok(()) => break Some(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let Some(next) = suffix.checked_add(1) else {
                        break None;
                    };
                    suffix = next;
                }
                Err(_) => break None,
            }
        }
    } else {
        None
    };
    let _ = std::fs::remove_file(&staging);
    if let Some(path) = &result {
        prune_dir(dir, path, MAX_CRASH_FILES, MAX_CRASH_BYTES);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::log::ring::LogRecord;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("regia-crash-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn build_info_detects_without_env() {
        let info = BuildInfo::detect();
        assert!(!info.version.is_empty());
        assert!(!info.engine.is_empty());
        assert!(["dev", "shipping", "release"].contains(&info.profile.as_str()));
        assert_eq!(info.git_hash, "unknown");
    }

    fn game(crate_version: &'static str) -> GameBuild {
        GameBuild {
            crate_name: "partner_game",
            crate_version,
            build_version: None,
            git_hash: None,
            profile: None,
        }
    }

    #[test]
    fn game_build_fills_the_version_the_engine_left_unset() {
        let build = BuildInfo::from_parts(EngineBuild::default(), Some(&game("4.2.0")));
        assert_eq!(build.version, "4.2.0");
        assert_eq!(build.git_hash, "unknown");
        assert_eq!(build.engine, env!("CARGO_PKG_VERSION"));
        let os = OsInfo::unknown();
        let text = format_report(&ReportParts {
            headline: "panic",
            sections: "",
            unix_ms: 1,
            message: "boom",
            location: "src/main.rs:1:1",
            backtrace: "",
            build: &build,
            os: &os,
            gpu: "",
            frame: 0,
            active_level: "",
            recent: &[],
        });
        assert!(text.contains("  version: 4.2.0\n"), "{text}");
        assert!(!text.contains("  version: unknown"), "{text}");
    }

    #[test]
    fn game_build_env_values_fill_and_engine_values_win() {
        let mut from_game = game("4.2.0");
        from_game.build_version = Some("4.2.0-rc1");
        from_game.git_hash = Some("abc1234");
        from_game.profile = Some("shipping");
        let filled = BuildInfo::from_parts(EngineBuild::default(), Some(&from_game));
        assert_eq!(filled.version, "4.2.0-rc1");
        assert_eq!(filled.git_hash, "abc1234");
        assert_eq!(filled.profile, "shipping");
        let engine = EngineBuild {
            version: Some("9.9.9"),
            git_hash: Some("fedcba9"),
            profile: Some("release"),
        };
        let kept = BuildInfo::from_parts(engine, Some(&from_game));
        assert_eq!(kept.version, "9.9.9");
        assert_eq!(kept.git_hash, "fedcba9");
        assert_eq!(kept.profile, "release");
        let none = BuildInfo::from_parts(EngineBuild::default(), None);
        assert_eq!(none.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn collision_suffixes_sort_numerically() {
        let mut names = [
            "crash-2026-10-06_12-34-56_10.txt",
            "crash-2026-10-06_12-34-56_2.txt",
            "crash-2026-10-06_12-34-56.txt",
            "crash-2026-10-06_12-34-57.txt",
        ];
        names.sort_by_cached_key(|n| order_key(n));
        assert_eq!(
            names,
            [
                "crash-2026-10-06_12-34-56.txt",
                "crash-2026-10-06_12-34-56_2.txt",
                "crash-2026-10-06_12-34-56_10.txt",
                "crash-2026-10-06_12-34-57.txt",
            ]
        );
    }

    #[test]
    fn crash_file_name_predicate() {
        assert!(is_crash_file_name("crash-2026-10-06_12-34-56.txt"));
        assert!(is_crash_file_name("crash-2026-10-06_12-34-56_1.txt"));
        assert!(!is_crash_file_name("2026-10-06_12-34-56.log"));
        assert!(!is_crash_file_name("crash-2026-10-06_12-34-56")); // no suffix
        assert!(!is_crash_file_name("session.log"));
        // Path traversal is never a valid name for read/remove.
        assert!(!valid_name("../crash-x.txt"));
        assert!(!valid_name("crash-x.txt/.."));
        assert!(!valid_name("a/crash-x.txt"));
        assert!(!valid_name("crash-..\\x.txt"));
        assert!(!valid_name("crash-2026-10-06_12-34-56.txt/"));
        assert!(valid_name("crash-2026-10-06_12-34-56.txt"));
    }

    #[test]
    fn report_body_has_every_section() {
        let build = BuildInfo {
            version: "1.2.3".into(),
            git_hash: "abc1234".into(),
            profile: "shipping".into(),
            engine: "0.1.0".into(),
        };
        let os = OsInfo {
            os: "linux".into(),
            version: "Arch Linux".into(),
            device_model: "box".into(),
            total_ram_bytes: 1024,
            cpu_count: 8,
            cpu_model: "test cpu".into(),
        };
        let recent = vec![LogRecord {
            seq: 0,
            unix_ms: 42,
            level: "ERROR".into(),
            target: "test".into(),
            message: "something broke".into(),
            context: regia_core::log::ring::LogContext::default(),
            completeness: None,
        }];
        let text = format_report(&ReportParts {
            headline: "panic",
            sections: "",
            unix_ms: 1,
            message: "panicked at boom",
            location: "src/lib.rs:1:1",
            backtrace: " 0: frame",
            build: &build,
            os: &os,
            gpu: "NVIDIA RTX 5080",
            frame: 99,
            active_level: "levels/main",
            recent: &recent,
        });
        for needle in [
            "Regia Engine crash report",
            "panic: panicked at boom",
            "location: src/lib.rs:1:1",
            "version: 1.2.3",
            "git: abc1234",
            "profile: shipping",
            "os: linux (Arch Linux)",
            "gpu: NVIDIA RTX 5080",
            "frame: 99",
            "active_level: levels/main",
            "backtrace:",
            "recent logs (last 200):",
            "ERROR test @42ms something broke",
        ] {
            assert!(text.contains(needle), "missing `{needle}` in:\n{text}");
        }
    }

    /// ADR-14441: a value the game registered as a secret never reaches the written report, in the
    /// panic message, a section or a recent log line.
    #[test]
    fn a_registered_secret_is_redacted_in_a_written_crash_report() {
        const SECRET: &str = "hunter2-session-abc123";
        regia_core::privacy::add_secret(SECRET);
        let build = BuildInfo {
            version: "1.2.3".into(),
            git_hash: "abc1234".into(),
            profile: "shipping".into(),
            engine: "0.1.0".into(),
        };
        let os = OsInfo {
            os: "linux".into(),
            version: "Arch Linux".into(),
            device_model: "box".into(),
            total_ram_bytes: 1024,
            cpu_count: 8,
            cpu_model: "test cpu".into(),
        };
        let recent = vec![LogRecord {
            seq: 0,
            unix_ms: 42,
            level: "WARN".into(),
            target: "partner-game::session".into(),
            message: format!("rejoin with {SECRET} failed"),
            context: regia_core::log::ring::LogContext::default(),
            completeness: None,
        }];
        let message = format!("session {SECRET} expired");
        let sections = format!("session:\n  id {SECRET}\n");
        let text = format_report(&ReportParts {
            headline: "panic",
            sections: &sections,
            unix_ms: 1,
            message: &message,
            location: "src/lib.rs:1:1",
            backtrace: " 0: frame",
            build: &build,
            os: &os,
            gpu: "",
            frame: 1,
            active_level: "",
            recent: &recent,
        });
        let dir = tmp("registered-secret");
        let path = write_to_dir(&dir, &text).expect("report written");
        let written = std::fs::read_to_string(&path).expect("report read");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!written.contains(SECRET), "{written}");
        assert!(written.contains("panic: session [redacted] expired"), "{written}");
        assert!(written.contains("rejoin with [redacted] failed"), "{written}");
        assert!(written.contains("id [redacted]"), "{written}");
        assert_eq!(scrub_field(&format!("x {SECRET}")), "x [redacted]");
    }

    /// ADR-3285: the panic message, the location, the backtrace and every other field go through
    /// the scrubber before they reach the file (and the uploader), not only the log lines. A home
    /// folder, a token and an email are planted in every field.
    #[test]
    fn every_report_field_is_scrubbed_of_a_home_a_token_and_an_email() {
        let homes = regia_core::privacy::home_spellings("/home/ann");
        let scrub = |text: &str| regia_core::privacy::scrub_report_with(text, &homes);
        let plant = |field: &str| format!("{field} /home/ann/x token=tok-{field} ann.{field}@example.com");
        let build = BuildInfo {
            version: plant("version"),
            git_hash: plant("git"),
            profile: plant("profile"),
            engine: plant("engine"),
        };
        let os = OsInfo {
            os: plant("os"),
            version: plant("osversion"),
            device_model: plant("device"),
            total_ram_bytes: 1,
            cpu_count: 1,
            cpu_model: plant("cpu"),
        };
        let recent = vec![LogRecord {
            seq: 0,
            unix_ms: 1,
            level: plant("level"),
            target: plant("target"),
            message: plant("logline"),
            context: regia_core::log::ring::LogContext::default(),
            completeness: None,
        }];
        let (headline, message, location, backtrace, gpu, level, sections) = (
            plant("headline"),
            plant("message"),
            format!("/home/ann/src/main.rs:1:1 {}", plant("location")),
            format!(
                "  0: game::main\n      at /home/ann/.cargo/registry/x.rs:9\n{}",
                plant("backtrace")
            ),
            plant("gpu"),
            plant("activelevel"),
            plant("section"),
        );
        let text = format_report_with(
            &ReportParts {
                unix_ms: 1,
                headline: &headline,
                message: &message,
                location: &location,
                backtrace: &backtrace,
                build: &build,
                os: &os,
                gpu: &gpu,
                frame: 1,
                active_level: &level,
                recent: &recent,
                sections: &sections,
            },
            &scrub,
        );
        assert!(!text.contains("/home/ann"), "{text}");
        assert!(!text.contains("tok-"), "{text}");
        assert!(!text.contains("@example.com"), "{text}");
        // Every field is still there, scrubbed.
        assert!(text.contains("location: ~/src/main.rs:1:1"), "{text}");
        assert!(text.contains("at ~/.cargo/registry/x.rs:9"), "{text}");
        assert!(text.contains("gpu: gpu ~/x token=[redacted] [email]"), "{text}");
    }

    #[test]
    fn gpu_info_round_trips_and_is_not_a_placeholder() {
        assert_eq!(gpu_info(), "", "empty until the renderer reports the adapter");

        set_gpu_info("NVIDIA RTX 5080 (Vulkan, DiscreteGpu, driver 555.0 555.42.06)");
        assert_eq!(
            gpu_info(),
            "NVIDIA RTX 5080 (Vulkan, DiscreteGpu, driver 555.0 555.42.06)"
        );

        // A recorded GPU string renders as a real `gpu:` line, never the `(not reported)` placeholder.
        let build = BuildInfo::detect();
        let os = OsInfo::unknown();
        let text = format_report(&ReportParts {
            headline: "panic",
            sections: "",
            unix_ms: 1,
            message: "boom",
            location: "src/lib.rs:1:1",
            backtrace: " 0: frame",
            build: &build,
            os: &os,
            gpu: &gpu_info(),
            frame: 0,
            active_level: "",
            recent: &[],
        });
        assert!(text.contains("gpu: NVIDIA RTX 5080"), "{text}");
        assert!(!text.contains("gpu: (not reported)"), "{text}");

        // Reset so later tests in this process still see an unset GPU.
        set_gpu_info("");
    }

    #[test]
    fn list_read_remove_round_trip() {
        let dir = tmp("roundtrip");
        // Two crash files and one unrelated file.
        std::fs::write(dir.join("crash-2026-10-06_00-00-01.txt"), "one").expect("write");
        std::fs::write(dir.join("crash-2026-10-06_00-00-02.txt"), "two").expect("write");
        std::fs::write(dir.join("session.log"), "nope").expect("write");

        let files = list_dir(&dir);
        assert_eq!(files.len(), 2, "{files:?}");
        assert_eq!(files[0].name, "crash-2026-10-06_00-00-01.txt");
        assert_eq!(files[0].bytes, 3);
        assert_eq!(files[1].name, "crash-2026-10-06_00-00-02.txt");

        // The public read/remove gate on `valid_name`, which only accepts a bare crash-report name.
        assert!(valid_name("crash-2026-10-06_00-00-01.txt"));
        assert!(!valid_name("session.log"));
        assert!(!valid_name("../etc/passwd"));

        assert_eq!(
            read_from(&dir, "crash-2026-10-06_00-00-01.txt").as_deref(),
            Some("one")
        );
        remove_from(&dir, "crash-2026-10-06_00-00-01.txt").expect("remove");
        assert_eq!(list_dir(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_dir_hides_names_remove_would_refuse() {
        let dir = tmp("unremovable");
        std::fs::write(dir.join("crash-ok.txt"), "x").expect("write");
        // `:` is a legal file name on Unix but `remove` rejects it, so it must not be listed.
        #[cfg(unix)]
        std::fs::write(dir.join("crash-12:34:56.txt"), "x").expect("write");
        let names: Vec<String> = list_dir(&dir).into_iter().map(|f| f.name).collect();
        assert_eq!(names, vec!["crash-ok.txt".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_dir_drops_the_oldest_by_count_and_bytes() {
        let dir = tmp("prune");
        for i in 1..=5 {
            std::fs::write(dir.join(format!("crash-2026-10-06_00-00-0{i}.txt")), "xxxx").expect("seed");
        }
        std::fs::write(dir.join("crash-2026-10-06_00-00-00.txt.rejected"), "xxxx").expect("seed");
        std::fs::write(dir.join("notes.txt"), "keep me").expect("seed");
        let newest = dir.join("crash-2026-10-06_00-00-05.txt");

        // Count cap: 6 crash files -> 3 remain; the oldest (the .rejected one) go first.
        prune_dir(&dir, &newest, 3, u64::MAX);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .expect("dir")
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "crash-2026-10-06_00-00-03.txt",
                "crash-2026-10-06_00-00-04.txt",
                "crash-2026-10-06_00-00-05.txt",
                "notes.txt"
            ]
        );

        // Byte cap: 4 bytes each; a 5-byte cap leaves only the protected newest file.
        prune_dir(&dir, &newest, usize::MAX, 5);
        assert!(newest.exists());
        assert!(!dir.join("crash-2026-10-06_00-00-03.txt").exists());
        assert!(dir.join("notes.txt").exists(), "non-crash files are never pruned");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_dir_drops_future_dates_first_and_leaves_other_files() {
        let dir = tmp("prune_future");
        for name in [
            "crash-9998-01-01_00-00-00.txt",
            "crash-9998-01-01_00-00-00_1-native.txt",
            "crash-9998-01-02_00-00-00.txt.rejected",
            "crash-2020-01-01_00-00-00.txt",
            "crash-2020-01-02_00-00-00.txt",
            "crash-photos.txt",
        ] {
            std::fs::write(dir.join(name), "x").expect("seed");
        }
        let newest = dir.join("crash-2020-01-02_00-00-00.txt");
        prune_dir(&dir, &newest, 2, u64::MAX);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .expect("dir")
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "crash-2020-01-01_00-00-00.txt",
                "crash-2020-01-02_00-00-00.txt",
                "crash-photos.txt"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_dir_orders_collision_suffixes_numerically() {
        let dir = tmp("prune_numeric");
        let stem = "crash-2026-10-06_00-00-00";
        for suffix in ["", "_2", "_10"] {
            std::fs::write(dir.join(format!("{stem}{suffix}.txt")), "x").expect("seed");
        }
        let newest = dir.join(format!("{stem}_10.txt"));
        prune_dir(&dir, &newest, 2, u64::MAX);
        assert!(!dir.join(format!("{stem}.txt")).exists(), "the oldest goes first");
        assert!(
            dir.join(format!("{stem}_2.txt")).exists(),
            "_2 is older than _10 and survives"
        );
        assert!(newest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_to_dir_uniquifies_names() {
        let dir = tmp("uniquify");
        let first = write_to_dir(&dir, "a").expect("first");
        let second = write_to_dir(&dir, "b").expect("second");
        assert_ne!(first, second, "two writes in the same second do not collide");
        assert_eq!(list_dir(&dir).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_to_dir_never_overwrites_an_existing_report() {
        let dir = tmp("no-overwrite");
        let paths: Vec<_> = (0..5)
            .map(|i| write_to_dir(&dir, &format!("report {i}")).expect("write"))
            .collect();
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(
                std::fs::read_to_string(path).expect("read"),
                format!("report {i}")
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod alloc_failure_wait_tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::{try_lock_for, wait_while_set};

    /// A second allocation refusal waits for the report another thread is writing: the abort
    /// that follows its return would otherwise cut that report short.
    #[test]
    fn a_refusal_waits_for_the_report_in_flight() {
        let in_flight = Arc::new(AtomicBool::new(true));
        let entered = Arc::new(AtomicBool::new(false));
        let written = Arc::new(AtomicBool::new(false));
        let writer = {
            let (in_flight, entered, written) = (in_flight.clone(), entered.clone(), written.clone());
            std::thread::spawn(move || {
                while !entered.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                written.store(true, Ordering::SeqCst);
                in_flight.store(false, Ordering::SeqCst);
            })
        };
        entered.store(true, Ordering::SeqCst);
        wait_while_set(&in_flight, u32::MAX);
        assert!(
            written.load(Ordering::SeqCst),
            "returned before the report was written"
        );
        writer.join().expect("writer");
    }

    /// The crash context held briefly by another thread is waited for, not skipped (a skipped
    /// context has no logs directory, so no report is written before the abort).
    #[test]
    fn a_briefly_held_lock_is_taken_after_its_release() {
        let lock = Arc::new(Mutex::new(7));
        let held = Arc::new(AtomicBool::new(false));
        let go = Arc::new(AtomicBool::new(false));
        let holder = {
            let (lock, held, go) = (lock.clone(), held.clone(), go.clone());
            std::thread::spawn(move || {
                let guard = lock.lock().expect("lock");
                held.store(true, Ordering::SeqCst);
                while !go.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                drop(guard);
            })
        };
        while !held.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        assert!(matches!(
            try_lock_for(&lock, 0),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        go.store(true, Ordering::SeqCst);
        assert_eq!(try_lock_for(&lock, u32::MAX).map(|g| *g).ok(), Some(7));
        holder.join().expect("holder");
    }
}

#[cfg(test)]
mod hang_tests {
    use super::*;
    #[test]
    fn concurrent_hang_writers_publish_complete_distinct_reports() {
        let dir = regia_test_utils::TempDir::new("hang-publish");
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|n| {
                    let path = dir.path();
                    scope.spawn(move || {
                        let text = format!("{n}\n{}", "frame\n".repeat(4096));
                        let report = write_hang_to_dir(path, &text).expect("test fixture");
                        assert_eq!(std::fs::read_to_string(&report).expect("test fixture"), text);
                        report
                    })
                })
                .collect();
            let mut paths: Vec<_> = handles
                .into_iter()
                .map(|handle| handle.join().expect("test fixture"))
                .collect();
            paths.sort();
            paths.dedup();
            assert_eq!(paths.len(), 8);
        });
        assert_eq!(std::fs::read_dir(dir.path()).expect("test fixture").count(), 8);
        assert_eq!(list_dir(dir.path()).len(), 8);
    }
}
