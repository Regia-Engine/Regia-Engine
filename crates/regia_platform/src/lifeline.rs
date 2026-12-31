// SPDX-License-Identifier: MPL-2.0
//! Opt-in live hang detection (ADR-11292). A watchdog watches frame progress; a separate
//! bounded diagnostic worker captures stacks and writes the standard scrubbed crash reports
//! through [`crate::crash`]. Neither worker needs the ECS world.
//!
//! Custom hosts call [`Handle::heartbeat`] at progress boundaries and [`Handle::set_paused`]
//! during intentional suspension. Signal handlers may set [`Handle::quit_flag`] only; normal
//! thread code performs quit work. Dropping [`Lifeline`] stops the watch without joining a
//! potentially blocked diagnostic worker. It does not cancel an already armed exit watchdog.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use regia_app::prelude::*;

/// Live watchdog budgets. All durations are monotonic; no simulation clock is used.
#[derive(Debug, Clone)]
pub struct Settings {
    /// First report after this much time without progress (default 3 seconds).
    pub stall_after: Duration,
    /// First report during loading (default 45 seconds).
    pub loading_after: Duration,
    /// Deeper report after this much time without progress (default 30 seconds).
    /// Loading never produces a report before `loading_after`.
    pub deep_after: Duration,
    /// Watchdog polling interval (default 100 milliseconds).
    pub poll_every: Duration,
    /// Optional destructive deadline from observing the quit flag. Defaults to none,
    /// preserving clean-exit save safety. Fast/clean exit entry points supply their own budget.
    pub quit_after: Option<Duration>,
    /// Failure exit code for a quit overrun (default 5, the fast-exit deadline code).
    pub quit_exit_code: i32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            stall_after: Duration::from_secs(3),
            loading_after: Duration::from_secs(45),
            deep_after: Duration::from_secs(30),
            poll_every: Duration::from_millis(100),
            quit_after: None,
            quit_exit_code: 5,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Events {
    stalled: bool,
    deep: bool,
    recovered: bool,
    exit: bool,
}

#[derive(Default)]
struct Watch {
    sequence: u64,
    progress_at: Duration,
    paused: bool,
    stalled: bool,
    deep: bool,
    quit_at: Option<Duration>,
    exited: bool,
}

impl Watch {
    fn poll(
        &mut self,
        now: Duration,
        sequence: u64,
        loading: bool,
        paused: bool,
        quit: bool,
        settings: &Settings,
    ) -> Events {
        let mut events = Events::default();
        if quit {
            let began = *self.quit_at.get_or_insert(now);
            if !self.exited
                && settings
                    .quit_after
                    .is_some_and(|d| now.saturating_sub(began) >= d)
            {
                self.exited = true;
                events.exit = true;
            }
        }
        if sequence != self.sequence || paused || self.paused {
            events.recovered = self.stalled;
            self.sequence = sequence;
            self.progress_at = now;
            self.stalled = false;
            self.deep = false;
        }
        self.paused = paused;
        if paused {
            return events;
        }
        let age = now.saturating_sub(self.progress_at);
        let threshold = if loading {
            settings.loading_after
        } else {
            settings.stall_after
        };
        if age >= threshold {
            if !self.stalled {
                events.stalled = true;
                self.stalled = true;
            }
            if !self.deep && age >= settings.deep_after {
                events.deep = true;
                self.deep = true;
            }
        }
        events
    }
}

#[derive(Default)]
struct Shared {
    sequence: AtomicU64,
    loading: AtomicBool,
    paused: AtomicBool,
    quit: Arc<AtomicBool>,
    stalled: AtomicBool,
    stalls: AtomicU64,
    deep: AtomicU64,
    reports: AtomicU64,
    dropped: AtomicU64,
    polls: AtomicU64,
    quit_budget_ms: AtomicU64,
    quit_code: std::sync::atomic::AtomicI32,
}

/// Cheap, cloneable control handle; clones never keep the watchdog alive.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);

impl Handle {
    /// Records actual host progress. Call at least once per responsive frame/tick.
    pub fn heartbeat(&self) {
        self.0.sequence.fetch_add(1, Ordering::Release);
    }

    /// Selects the longer loading threshold; leaving loading restores the normal threshold.
    pub fn set_loading(&self, loading: bool) {
        self.0.loading.store(loading, Ordering::Release);
    }

    /// Suppresses stall reports during intentional suspension; quit deadlines still apply.
    pub fn set_paused(&self, paused: bool) {
        self.0.paused.store(paused, Ordering::Release);
    }

    /// One sticky flag for OS signals and host quit requests. A signal handler only stores
    /// `true` with `Ordering::Release`; it never captures, logs, locks or accesses the world.
    pub fn quit_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0.quit)
    }

    /// Requests quit from any thread. Repeated calls do not restart the deadline.
    pub fn request_quit(&self) {
        self.0.quit.store(true, Ordering::Release);
    }

    /// Installs SIGINT and SIGTERM to set this handle's one sticky quit flag.
    /// Call at host startup, coordinating all process-wide signal users. Handlers stay alive
    /// until process exit. Windows console hosts can instead put `quit_flag()` into
    /// `console_ctrl::ConsoleFlags::shutdown` before installing that handler.
    ///
    /// # Errors
    /// Refuses occupied signals or another lifeline; returns `Unsupported` off
    /// Linux/FreeBSD/Android/macOS.
    pub fn install_quit_signals(&self) -> std::io::Result<()> {
        #[cfg(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "android",
            target_os = "macos"
        ))]
        {
            crate::platform::lifeline::install(self.quit_flag())
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "android",
            target_os = "macos"
        )))]
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "quit signal wiring requires Linux, FreeBSD, Android or macOS",
            ))
        }
    }

    /// The frame runner's cheap sticky-quit poll.
    pub(crate) fn wants_quit(&self) -> bool {
        self.0.quit.load(Ordering::Acquire)
    }

    /// Current watchdog counters, also exposed by `diagnostics.lifeline`.
    pub fn status(&self) -> Status {
        let s = &self.0;
        Status {
            heartbeats: s.sequence.load(Ordering::Acquire),
            polls: s.polls.load(Ordering::Acquire),
            loading: s.loading.load(Ordering::Acquire),
            paused: s.paused.load(Ordering::Acquire),
            quit: s.quit.load(Ordering::Acquire),
            stalled: s.stalled.load(Ordering::Acquire),
            stalls: s.stalls.load(Ordering::Acquire),
            deep_dumps: s.deep.load(Ordering::Acquire),
            reports: s.reports.load(Ordering::Acquire),
            dropped: s.dropped.load(Ordering::Acquire),
        }
    }
}

/// Non-atomic diagnostic view: counters may advance while the fields are read.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Status {
    /// Progress boundaries observed.
    pub heartbeats: u64,
    /// Independent watchdog polls.
    pub polls: u64,
    /// Loading threshold selected.
    pub loading: bool,
    /// Intentional suspension selected.
    pub paused: bool,
    /// Sticky quit request.
    pub quit: bool,
    /// No heartbeat since the current stall was detected.
    pub stalled: bool,
    /// Stall episodes detected.
    pub stalls: u64,
    /// Deep diagnostic requests made.
    pub deep_dumps: u64,
    /// Reports successfully saved (sampling errors are saved as text too).
    pub reports: u64,
    /// Diagnostic jobs refused because the bounded worker was busy or gone.
    pub dropped: u64,
}

/// Owns the watchdog lifetime. Removing/dropping the resource stops its polling thread.
#[derive(Resource)]
pub struct Lifeline {
    handle: Handle,
    // Disconnecting wakes the watchdog immediately. The thread owns only `Shared`.
    _stop: mpsc::Sender<()>,
}

impl Lifeline {
    /// Starts the independent watchdog and bounded diagnostic worker. Install stack sampling
    /// at host startup, before this call, with `stack_sampling::install` when supported. Sampling errors are
    /// included in reports rather than aborting this feature.
    ///
    /// # Errors
    /// Rejects zero stall/poll budgets, exit codes outside 1..=255, or thread-spawn failures.
    pub fn start(settings: Settings) -> std::io::Result<Self> {
        Self::start_with_reporter(settings, capture_report)
    }

    fn start_with_reporter(
        settings: Settings,
        mut report: impl FnMut(bool) -> bool + Send + 'static,
    ) -> std::io::Result<Self> {
        if settings.stall_after.is_zero()
            || settings.loading_after.is_zero()
            || settings.deep_after.is_zero()
            || settings.poll_every.is_zero()
            || !(1..=255).contains(&settings.quit_exit_code)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid lifeline budgets",
            ));
        }
        let shared = Arc::new(Shared::default());
        shared
            .quit_budget_ms
            .store(budget_ms(settings.quit_after), Ordering::Release);
        shared.quit_code.store(settings.quit_exit_code, Ordering::Release);
        let (diagnose, jobs) = mpsc::sync_channel::<bool>(2);
        let reporter = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("regia-hang-report".into())
            .spawn(move || {
                while let Ok(deep) = jobs.recv() {
                    if report(deep) {
                        reporter.reports.fetch_add(1, Ordering::Release);
                    }
                }
            })?;
        let (stop, stopped) = mpsc::channel();
        let watched = Arc::clone(&shared);
        let (ready, started) = mpsc::sync_channel(0);
        std::thread::Builder::new()
            .name("regia-lifeline".into())
            .spawn(move || {
                crate::stack_sampling::protect_current_thread();
                // Startup handshake: no diagnostic job can target this watch before its mask
                // is installed. No frame or wall-clock synchronization is needed by the host.
                if ready.send(()).is_err() {
                    return;
                }
                let start = Instant::now();
                let mut watch = Watch::default();
                let mut settings = settings;
                while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(settings.poll_every) {
                    // begin_exit publishes its budget before releasing the sticky flag. Acquire
                    // that flag first, so a new clean request cannot use a stale fast budget.
                    let quit = watched.quit.load(Ordering::Acquire);
                    settings.quit_after = from_budget_ms(watched.quit_budget_ms.load(Ordering::Acquire));
                    let events = watch.poll(
                        start.elapsed(),
                        watched.sequence.load(Ordering::Acquire),
                        watched.loading.load(Ordering::Acquire),
                        watched.paused.load(Ordering::Acquire),
                        quit,
                        &settings,
                    );
                    watched.polls.fetch_add(1, Ordering::Release);
                    // Never wait on diagnostics, tracing, stdout or file IO on the hard-exit path.
                    if events.exit {
                        crate::platform::exit_immediately(watched.quit_code.load(Ordering::Acquire));
                    }
                    watched.stalled.store(watch.stalled, Ordering::Release);
                    if events.stalled {
                        watched.stalls.fetch_add(1, Ordering::Release);
                    }
                    if events.deep {
                        watched.deep.fetch_add(1, Ordering::Release);
                    }
                    for deep in [false, true] {
                        if (if deep { events.deep } else { events.stalled })
                            && diagnose.try_send(deep).is_err()
                        {
                            watched.dropped.fetch_add(1, Ordering::Release);
                        }
                    }
                    if crate::stack_sampling::take_request() && diagnose.try_send(true).is_err() {
                        watched.dropped.fetch_add(1, Ordering::Release);
                    }
                }
            })?;
        started
            .recv()
            .map_err(|_| std::io::Error::other("lifeline stopped during startup"))?;
        Ok(Self {
            handle: Handle(shared),
            _stop: stop,
        })
    }

    /// Control handle for hosts, loading tasks, and signal wiring.
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }
}

fn capture_report(deep: bool) -> bool {
    let _span = tracing::info_span!("regia_lifeline_report", deep).entered();
    let settings = crate::stack_sampling::Settings {
        max_frames: if deep {
            crate::stack_sampling::FRAME_CAPACITY
        } else {
            96
        },
        ..Default::default()
    };
    let text = match crate::stack_sampling::capture(&settings) {
        Ok(dump) => dump.text(),
        Err(error) => format!("stack sampling unavailable: {error}"),
    };
    let reason = if deep {
        "lifeline deep stall"
    } else {
        "lifeline stall"
    };
    if let Some(path) = crate::crash::write_hang_report(reason, &text) {
        #[cfg(has_window)]
        crate::keep_file_on_fast_exit(&path);
        #[cfg(not(has_window))]
        let _ = path;
        true
    } else {
        tracing::warn!("lifeline could not save hang report");
        false
    }
}

fn budget_ms(budget: Option<Duration>) -> u64 {
    budget.map_or(u64::MAX, |d| {
        u64::try_from(d.as_nanos().div_ceil(1_000_000))
            .unwrap_or(u64::MAX - 1)
            .min(u64::MAX - 1)
    })
}
fn from_budget_ms(ms: u64) -> Option<Duration> {
    (ms != u64::MAX).then_some(Duration::from_millis(ms))
}

/// Marks an exit with the existing exit mode's configured deadline. Kept crate-local so a
/// clean exit never inherits the fast exit's destructive deadline by accident.
#[cfg(has_window)]
pub(crate) fn begin_exit(world: &World, budget: Option<Duration>, code: i32) {
    if let Some(lifeline) = world.get_resource::<Lifeline>() {
        let shared = &lifeline.handle.0;
        shared
            .quit_code
            .store(if code == 0 { 5 } else { code }, Ordering::Release);
        shared.quit_budget_ms.store(budget_ms(budget), Ordering::Release);
        lifeline.handle.request_quit();
    }
}

/// Adds heartbeat and sticky quit-flag polling to a host. Explicit opt-in: no worker starts
/// merely by adding `PlatformPlugin`. Insert exit settings/mode before adding this plugin.
#[derive(Default)]
pub struct LifelinePlugin {
    /// Watchdog budgets; `quit_after` is explicit opt-in for a quit stuck before the frame polls.
    pub settings: Settings,
}

impl Plugin for LifelinePlugin {
    fn build(&self, app: &mut App) {
        let settings = self.settings.clone();
        #[cfg(has_window)]
        let settings = {
            let mut settings = settings;
            if settings.quit_after.is_none() {
                if crate::exit_mode(app.world()) == crate::ExitMode::Fast {
                    let exit = app
                        .world()
                        .get_resource::<crate::FastExitSettings>()
                        .cloned()
                        .unwrap_or_default();
                    settings.quit_after = exit.hard_deadline;
                    settings.quit_exit_code = exit.deadline_exit_code;
                } else {
                    let exit = app
                        .world()
                        .get_resource::<crate::CleanExitSettings>()
                        .cloned()
                        .unwrap_or_default();
                    settings.quit_after = exit.watchdog;
                    settings.quit_exit_code = exit.watchdog_exit_code;
                }
            }
            // Existing exit settings accept zero as the default failure code.
            if settings.quit_exit_code == 0 {
                settings.quit_exit_code = 5;
            }
            settings
        };
        if let Err(error) = crate::stack_sampling::install() {
            tracing::debug!(%error, "lifeline default sampler installation skipped");
        }
        match Lifeline::start(settings) {
            Ok(watch) => {
                app.insert_resource(watch).add_systems(First, pulse);
            }
            Err(error) => tracing::error!(%error, "could not start lifeline"),
        }
    }
}

fn pulse(world: &mut World) {
    let Some(lifeline) = world.get_resource::<Lifeline>() else {
        return;
    };
    let handle = lifeline.handle();
    handle.heartbeat();
    if !handle.wants_quit() {
        return;
    }
    #[cfg(has_window)]
    {
        if crate::fast_exit_requested(world) || world.contains_resource::<crate::CleanExitInProgress>() {
            return;
        }
        if crate::exit_mode(world) == crate::ExitMode::Fast {
            crate::request_fast_exit(world, 0, "lifeline quit flag", 0);
        } else {
            crate::request_clean_exit(world);
        }
    }
    #[cfg(not(has_window))]
    world.write_message(AppExit::Success);
}

#[cfg(test)]
#[path = "lifeline/tests.rs"]
mod tests;
