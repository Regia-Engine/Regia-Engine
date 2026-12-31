// SPDX-License-Identifier: MPL-2.0
//! The browser game host: one [`App`] driven from host frame callbacks (spec 141 §§ 2.1, 4, ADR-11334).
//!
//! The host owns the game's [`App`] and a [`TaskQueue`] over its `World`. The browser calls
//! [`WebGameHost::frame`] from `requestAnimationFrame` with the callback timestamp; the host turns the
//! gap since the previous callback into one [`TimeUpdateStrategy::ManualDuration`] frame, so the app
//! never reads a wall clock, and the app's own [`FixedTime`] accumulator runs the fixed ticks: fixed
//! ticks stay separate from the display cadence. A gap longer than [`HostConfig::max_frame_gap`] (a
//! hidden tab, a debugger pause) is clamped, so a resumed page never replays a backlog of ticks.
//!
//! Every frame callback carries the [`FrameToken`] [`WebGameHost::start`] returned. After
//! [`WebGameHost::destroy`], or once the game requested exit, every callback is refused and counted, the
//! task queue is closed (late completions are refused at their ports, see [`crate::tasks`]) and the app
//! is dropped. Tokens of one host never match another host, so a callback left over from an earlier
//! instance on the same page cannot tick a new one.
//!
//! The renderer is not part of this host yet: P2 (`v09-web-render`) adds its frame. Nothing here reports
//! rendering, audio or assets as available.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use regia_app::{App, FixedTime, Plugins, TimeUpdateStrategy};
use regia_ecs::prelude::World;

use crate::tasks::{CancelToken, LateCompletions, QueueClosed, TaskId, TaskQueue, TurnReport};

/// Host instance ids: process-wide so tokens of a destroyed host never match a new one.
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// Host settings.
#[derive(Clone, Debug, PartialEq)]
pub struct HostConfig {
    /// Fixed ticks per second (`FixedTime::hz`).
    pub fixed_hz: f64,
    /// Most fixed ticks one frame may run (`FixedTime::max_substeps`).
    pub max_substeps: u32,
    /// Longest host gap fed to the app as one frame; longer gaps are clamped (no tick backlog).
    pub max_frame_gap: Duration,
    /// Most task polls per frame callback.
    pub task_budget: u32,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            fixed_hz: 60.0,
            max_substeps: 5,
            max_frame_gap: regia_app::MAX_DELTA,
            task_budget: 16,
        }
    }
}

/// The app's fixed clock for `config` (`FixedTime` keeps its bookkeeping fields private, so it is built
/// from its default).
pub(crate) fn fixed_time(config: &HostConfig) -> FixedTime {
    let mut fixed = FixedTime::default();
    fixed.hz = config.fixed_hz;
    fixed.max_substeps = config.max_substeps;
    fixed
}

/// Where a host is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostState {
    /// Built, plugins finished, not started: frame callbacks are refused.
    Created,
    /// Started: frame callbacks with the current token tick the app.
    Running,
    /// The game requested exit: the host is torn down and refuses callbacks.
    Exited,
    /// [`WebGameHost::destroy`] ran: the host refuses callbacks.
    Destroyed,
}

/// Proof a frame callback was scheduled by the current run of this host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameToken {
    instance: u64,
    generation: u64,
}

/// Why a frame callback did not tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The host was never started.
    NotStarted,
    /// The token belongs to another host or an earlier run of this one.
    StaleToken,
    /// The host was destroyed or the game exited.
    TornDown,
}

/// What one frame callback did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameOutcome {
    /// The app ran one frame; the caller schedules the next callback.
    Ticked {
        /// Fixed ticks the frame ran.
        fixed_steps: u32,
        /// The task turn that followed the frame.
        tasks: TurnReport,
    },
    /// The app ran its last frame and requested exit; the host tore itself down. Do not reschedule.
    Exited,
    /// Nothing ran. Do not reschedule.
    Refused(Refusal),
}

/// Counters of a host, kept after teardown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostStats {
    /// Frames the app ran.
    pub frames: u64,
    /// Fixed ticks the app ran.
    pub fixed_steps: u64,
    /// Frame callbacks refused.
    pub refused_frames: u64,
    /// Frames whose host gap was clamped to [`HostConfig::max_frame_gap`].
    pub clamped_gaps: u64,
    /// Tasks dropped by teardown.
    pub dropped_tasks: u64,
}

/// Turns host timestamps (milliseconds, `performance.now()`/rAF) into frame deltas.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HostClock {
    last_ms: Option<f64>,
}

impl HostClock {
    /// The delta since the previous timestamp: zero for the first one after a reset and for a
    /// non-finite or backwards timestamp (which then becomes the new origin), clamped to `max_gap`.
    /// The flag is true when the gap was clamped.
    pub fn delta(&mut self, now_ms: f64, max_gap: Duration) -> (Duration, bool) {
        if !now_ms.is_finite() {
            return (Duration::ZERO, false);
        }
        let previous = self.last_ms.replace(now_ms);
        let Some(previous) = previous else {
            return (Duration::ZERO, false);
        };
        let gap_ms = now_ms - previous;
        if gap_ms <= 0.0 {
            return (Duration::ZERO, false);
        }
        // A gap too long for a `Duration` is an error here, and longer than any `max_gap`.
        match Duration::try_from_secs_f64(gap_ms / 1000.0) {
            Ok(gap) if gap <= max_gap => (gap, false),
            _ => (max_gap, true),
        }
    }

    /// Forgets the origin: the next timestamp starts a fresh interval (start, resume after hidden).
    pub fn reset(&mut self) {
        self.last_ms = None;
    }
}

/// What [`WebGameHost::destroy`] released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Teardown {
    /// Pending tasks dropped without installing.
    pub dropped_tasks: usize,
    /// Whether this call tore the host down (false when it already was).
    pub tore_down: bool,
}

/// One browser game: an [`App`], its task queue and its frame gate (see the module docs).
pub struct WebGameHost {
    app: Option<App>,
    queue: TaskQueue<World>,
    instance: u64,
    generation: u64,
    state: HostState,
    config: HostConfig,
    clock: HostClock,
    stats: HostStats,
}

impl std::fmt::Debug for WebGameHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebGameHost")
            .field("instance", &self.instance)
            .field("generation", &self.generation)
            .field("state", &self.state)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl WebGameHost {
    /// Builds the app with `plugins` (the same game plugins a native host adds), sets the fixed clock
    /// from `config` and finishes the plugins. Late completions are counted in `late`.
    pub fn new(config: HostConfig, plugins: impl Plugins, late: LateCompletions) -> Self {
        let mut app = App::new();
        app.insert_resource(crate::host::fixed_time(&config));
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        app.add_plugins(plugins);
        app.finish_plugins();
        Self {
            app: Some(app),
            queue: TaskQueue::new(late),
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            generation: 0,
            state: HostState::Created,
            config,
            clock: HostClock::default(),
            stats: HostStats::default(),
        }
    }

    /// Starts (or restarts) frame delivery and returns the token the frame callbacks carry. Tokens from
    /// an earlier start stop matching. A torn-down host stays torn down: it returns a token every
    /// callback refuses.
    pub fn start(&mut self) -> FrameToken {
        self.generation += 1;
        if self.state == HostState::Created || self.state == HostState::Running {
            self.state = HostState::Running;
            self.clock.reset();
        }
        self.token()
    }

    fn token(&self) -> FrameToken {
        FrameToken {
            instance: self.instance,
            generation: self.generation,
        }
    }

    /// One frame callback at host time `now_ms` (see the module docs).
    pub fn frame(&mut self, token: FrameToken, now_ms: f64) -> FrameOutcome {
        let _span = tracing::trace_span!("web_game_frame").entered();
        let refusal = match self.state {
            HostState::Created => Some(Refusal::NotStarted),
            HostState::Exited | HostState::Destroyed => Some(Refusal::TornDown),
            HostState::Running if token != self.token() => Some(Refusal::StaleToken),
            HostState::Running => None,
        };
        if let Some(refusal) = refusal {
            self.stats.refused_frames += 1;
            return FrameOutcome::Refused(refusal);
        }
        let Some(app) = self.app.as_mut() else {
            self.stats.refused_frames += 1;
            return FrameOutcome::Refused(Refusal::TornDown);
        };
        let (delta, clamped) = self.clock.delta(now_ms, self.config.max_frame_gap);
        if clamped {
            self.stats.clamped_gaps += 1;
        }
        app.insert_resource(TimeUpdateStrategy::ManualDuration(delta));
        app.update();
        let fixed_steps = app
            .world()
            .get_resource::<regia_app::FramePhases>()
            .map_or(0, |phases| phases.fixed_steps);
        self.stats.frames += 1;
        self.stats.fixed_steps += u64::from(fixed_steps);
        let tasks = self.queue.turn(app.world_mut(), self.config.task_budget);
        if app.should_exit().is_some() {
            self.tear_down(HostState::Exited);
            return FrameOutcome::Exited;
        }
        FrameOutcome::Ticked { fixed_steps, tasks }
    }

    /// Forgets the clock origin so the next frame has a zero delta: call after the page was hidden so
    /// the gap is not fed to the game at all.
    pub fn reset_clock(&mut self) {
        self.clock.reset();
    }

    /// Queues a task whose value installs into the game's `World` (see [`TaskQueue::spawn`]).
    pub fn spawn_task<T, F, I>(
        &mut self,
        cancel: CancelToken,
        work: F,
        install: I,
    ) -> Result<TaskId, QueueClosed>
    where
        T: 'static,
        F: std::future::Future<Output = T> + 'static,
        I: FnOnce(&mut World, T) + 'static,
    {
        self.queue.spawn(cancel, work, install)
    }

    /// The shared late-completion counter, for [`crate::tasks::oneshot`].
    #[must_use]
    pub fn late_completions(&self) -> &LateCompletions {
        self.queue.late_completions()
    }

    /// Tears the host down: closes the task queue, drops the app and refuses every later callback.
    /// Idempotent.
    pub fn destroy(&mut self) -> Teardown {
        if matches!(self.state, HostState::Destroyed | HostState::Exited) {
            return Teardown {
                dropped_tasks: 0,
                tore_down: false,
            };
        }
        let dropped = self.tear_down(HostState::Destroyed);
        Teardown {
            dropped_tasks: dropped,
            tore_down: true,
        }
    }

    fn tear_down(&mut self, state: HostState) -> usize {
        let _span = tracing::debug_span!("web_game_teardown").entered();
        self.state = state;
        self.generation += 1;
        let dropped = self.queue.close();
        self.stats.dropped_tasks += dropped as u64;
        self.app = None;
        dropped
    }

    /// The current state.
    #[must_use]
    pub fn state(&self) -> HostState {
        self.state
    }

    /// The counters (kept after teardown).
    #[must_use]
    pub fn stats(&self) -> HostStats {
        self.stats
    }

    /// The game's world while the host is alive.
    #[must_use]
    pub fn world(&self) -> Option<&World> {
        self.app.as_ref().map(App::world)
    }

    /// The game's world, mutable, while the host is alive.
    pub fn world_mut(&mut self) -> Option<&mut World> {
        self.app.as_mut().map(App::world_mut)
    }

    /// Tasks still queued.
    #[must_use]
    pub fn pending_tasks(&self) -> usize {
        self.queue.pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_starts_at_zero_and_clamps_gaps_and_ignores_bad_timestamps() {
        let max = Duration::from_millis(250);
        let mut clock = HostClock::default();
        assert_eq!(clock.delta(1000.0, max), (Duration::ZERO, false));
        // 15.625 ms is exact in binary floating point.
        assert_eq!(clock.delta(1015.625, max), (Duration::from_micros(15_625), false));
        assert_eq!(clock.delta(f64::NAN, max), (Duration::ZERO, false));
        assert_eq!(clock.delta(1010.0, max), (Duration::ZERO, false));
        assert_eq!(clock.delta(61_010.0, max), (max, true));
        clock.reset();
        assert_eq!(clock.delta(90_000.0, max), (Duration::ZERO, false));
    }

    /// A gap a `Duration` cannot hold is clamped like any other long gap.
    #[test]
    fn a_gap_too_long_for_a_duration_is_clamped() {
        let max = Duration::from_millis(250);
        for (from, to) in [(0.0, 1e23), (0.0, f64::MAX), (-f64::MAX, f64::MAX)] {
            let mut clock = HostClock::default();
            assert_eq!(clock.delta(from, max), (Duration::ZERO, false));
            assert_eq!(clock.delta(to, max), (max, true), "{from} to {to}");
        }
    }
}
