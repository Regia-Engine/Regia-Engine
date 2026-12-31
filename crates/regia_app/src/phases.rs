// SPDX-License-Identifier: MPL-2.0
//! Main-thread frame breakdown: where the wall time between two [`crate::App::update`] calls went.
//!
//! [`crate::App::update`] times each schedule it runs with two `Instant::now()` reads per schedule
//! (no tracing, no allocation) and publishes the last completed frame as the [`FramePhases`]
//! resource. Telemetry aggregates it per summary window, so a player's log alone splits a slow
//! frame into ECS schedules, extract, render, frame pacing and the time spent outside the app
//! (the event loop, the OS).

use regia_ecs::prelude::*;

/// Number of entries in [`FramePhases::ms`].
pub const PHASE_COUNT: usize = 14;

/// Stable names of [`FramePhases::ms`], in index order (telemetry field names).
pub const PHASE_NAMES: [&str; PHASE_COUNT] = [
    "outside_update",
    "host_schedules",
    "pacing",
    "first",
    "pre_update",
    "state_transition",
    "fixed_update",
    "update",
    "post_update",
    "extract",
    "render",
    "last",
    "clear_trackers",
    "event_wait",
];

/// Index of each phase in [`FramePhases::ms`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Phase {
    /// Wall time between the end of the previous `update` and the start of this one, minus
    /// [`Phase::HostSchedules`], [`Phase::Pacing`] and [`Phase::EventWait`]: event callbacks,
    /// other runner work and OS scheduling.
    OutsideUpdate = 0,
    /// Schedules the host ran through [`crate::App::run_schedule`] between two updates.
    HostSchedules = 1,
    /// [`crate::App::pace_frame`]'s wait for the frame cap (or a frozen loop's throttle).
    Pacing = 2,
    /// `Startup` (first frame only) and `First`.
    First = 3,
    /// `PreUpdate`.
    PreUpdate = 4,
    /// `StateTransition`.
    StateTransition = 5,
    /// Every `FixedUpdate` step of the frame.
    FixedUpdate = 6,
    /// `Update`.
    Update = 7,
    /// `PostUpdate`.
    PostUpdate = 8,
    /// `Extract`.
    Extract = 9,
    /// `Render` (surface acquire, `render_into`, present; `regia_render` splits it further).
    Render = 10,
    /// `Last` (telemetry reads the previous frame's value: it runs inside `Last`).
    Last = 11,
    /// `World::clear_trackers` at the end of the frame.
    ClearTrackers = 12,
    /// Time asleep in the window event loop between updates, excluding event callbacks.
    EventWait = 13,
}

/// The last completed frame's main-thread time by phase, published by [`crate::App::update`].
///
/// The entries sum to the wall time from the end of the update before it to the end of its own
/// update. Systems that read it inside a frame see the previous frame (the current one has not
/// finished).
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct FramePhases {
    /// Runner visibility and throttle configuration at this update's start; absent for custom loops.
    pub runner: Option<RunnerState>,
    /// Frames completed when this record was published (1 = the first frame).
    pub frame: u64,
    /// Milliseconds per phase, indexed by [`Phase`] (names in [`PHASE_NAMES`]).
    pub ms: [f32; PHASE_COUNT],
    /// `FixedUpdate` steps run in that frame.
    pub fixed_steps: u32,
}

impl FramePhases {
    /// Milliseconds of `phase`.
    #[must_use]
    pub fn get(&self, phase: Phase) -> f32 {
        self.ms[phase as usize]
    }

    /// Sum of every phase: the frame's wall time as the app saw it.
    #[must_use]
    pub fn total_ms(&self) -> f32 {
        self.ms.iter().sum()
    }
}

/// Timing state the app keeps between updates (not a resource: the app owns it).
#[derive(Debug, Default)]
pub(crate) struct PhaseClock {
    pub(crate) last_update_end: Option<regia_core::clock::Instant>,
    pub(crate) host_schedules: std::time::Duration,
    pub(crate) pacing: std::time::Duration,
    pub(crate) event_wait: std::time::Duration,
    pub(crate) frames: u64,
}

/// Milliseconds of a duration.
pub(crate) fn ms(d: std::time::Duration) -> f32 {
    d.as_secs_f32() * 1000.0
}

/// How the renderer may acquire swapchain images during this update.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SurfaceAccess {
    /// Use the normal presentation path.
    #[default]
    Normal,
    /// A visible window without focus: acquire with a bounded wait where the backend has one.
    Poll,
    /// Service the application without acquiring a window image.
    Skip,
}

impl SurfaceAccess {
    /// The value reported by the agent protocol.
    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Poll => "poll",
            Self::Skip => "skip",
        }
    }

    /// Arms a nonblocking poll when required. A backend without one returns false from
    /// `arm_poll` and keeps its last image. Skipped frames call neither closure.
    pub fn acquire<T>(self, arm_poll: impl FnOnce() -> bool, acquire: impl FnOnce() -> T) -> Option<T> {
        match self {
            Self::Normal => Some(acquire()),
            Self::Poll if arm_poll() => Some(acquire()),
            _ => None,
        }
    }
}

/// Window runner state sampled before an update. Focus starts false until an OS focus event.
/// Occlusion includes zero-sized windows; stalled and surface refusal are independent signals.
///
/// Construct outside `regia_app` with [`RunnerState::new`]; struct literals are rejected because
/// the type is `#[non_exhaustive]`:
///
/// ```compile_fail,E0639
/// let _ = regia_app::RunnerState {
///     focused: true,
///     surface_access: regia_app::SurfaceAccess::Normal,
///     occluded: false,
///     stalled: false,
///     surface_refused: false,
///     throttle_ms: 0.0,
/// };
/// ```
#[non_exhaustive]
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct RunnerState {
    /// The primary window has received focus from the OS.
    pub focused: bool,
    /// Window presentation policy for this update.
    pub surface_access: SurfaceAccess,
    /// Every window is occluded or zero-sized.
    pub occluded: bool,
    /// Requested redraws stopped arriving.
    pub stalled: bool,
    /// The OS repeatedly refused every attempted surface acquisition.
    pub surface_refused: bool,
    /// Configured hidden, frozen and idle period in milliseconds. Also the longest time between two
    /// images of a visible window without focus.
    pub throttle_ms: f32,
}

impl RunnerState {
    /// A runner state from its five signals. Construct it this way outside `regia_app` because
    /// the struct is `#[non_exhaustive]` (ADR-10193, ADR-13716).
    #[must_use]
    pub const fn new(
        focused: bool,
        occluded: bool,
        stalled: bool,
        surface_refused: bool,
        throttle_ms: f32,
    ) -> Self {
        Self {
            focused,
            surface_access: SurfaceAccess::Normal,
            occluded,
            stalled,
            surface_refused,
            throttle_ms,
        }
    }
}

impl PhaseClock {
    /// Attribute only the measured wait within this between-update interval, exactly once.
    pub(crate) fn begin(&mut self, start: regia_core::clock::Instant, phases: &mut FramePhases) {
        if let Some(end) = self.last_update_end {
            let between = start.saturating_duration_since(end);
            let host = self.host_schedules.min(between);
            let pacing = self.pacing.min(between - host);
            let event_wait = self.event_wait.min(between - host - pacing);
            phases.ms[Phase::OutsideUpdate as usize] = ms(between - host - pacing - event_wait);
            phases.ms[Phase::HostSchedules as usize] = ms(host);
            phases.ms[Phase::Pacing as usize] = ms(pacing);
            phases.ms[Phase::EventWait as usize] = ms(event_wait);
        }
        self.host_schedules = std::time::Duration::ZERO;
        self.pacing = std::time::Duration::ZERO;
        self.event_wait = std::time::Duration::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::clock::Instant;
    use std::time::Duration;

    #[test]
    fn runner_state_new_sets_every_signal() {
        let state = RunnerState::new(true, false, true, false, 250.0);
        assert_eq!(
            state,
            RunnerState {
                focused: true,
                surface_access: SurfaceAccess::Normal,
                occluded: false,
                stalled: true,
                surface_refused: false,
                throttle_ms: 250.0,
            }
        );
    }

    #[test]
    fn skipped_and_unsupported_polls_never_call_acquire() {
        let forbidden = || -> usize { panic!("blocking acquire") };
        assert_eq!(SurfaceAccess::Poll.acquire(|| false, forbidden), None);
        assert_eq!(
            SurfaceAccess::Skip.acquire(|| panic!("arm on a service-only update"), forbidden),
            None
        );
        assert_eq!(
            SurfaceAccess::Normal.acquire(|| panic!("armed a foreground poll"), || 7),
            Some(7)
        );
    }

    #[test]
    fn event_wait_is_separate_and_consumed_once() {
        let end = Instant::now();
        let mut clock = PhaseClock {
            last_update_end: Some(end),
            event_wait: Duration::from_millis(75),
            host_schedules: Duration::from_millis(4),
            pacing: Duration::from_millis(6),
            ..Default::default()
        };
        let mut phases = FramePhases::default();
        clock.begin(end + Duration::from_millis(90), &mut phases);
        assert_eq!(phases.get(Phase::EventWait), 75.0);
        assert_eq!(phases.get(Phase::OutsideUpdate), 5.0);
        assert_eq!(phases.total_ms(), 90.0);
        let mut next = FramePhases::default();
        clock.begin(end + Duration::from_millis(90), &mut next);
        assert_eq!(next.get(Phase::EventWait), 0.0);
        assert_eq!(next.total_ms(), 90.0);
    }

    #[test]
    fn wait_before_first_update_and_excess_wait_do_not_invent_time() {
        let now = Instant::now();
        let mut clock = PhaseClock {
            event_wait: Duration::from_secs(9),
            ..Default::default()
        };
        let mut phases = FramePhases::default();
        clock.begin(now, &mut phases);
        assert_eq!(phases.total_ms(), 0.0);
        clock.last_update_end = Some(now);
        clock.event_wait = Duration::from_secs(9);
        clock.begin(now + Duration::from_millis(10), &mut phases);
        assert_eq!(phases.get(Phase::EventWait), 10.0);
        assert_eq!(phases.get(Phase::OutsideUpdate), 0.0);
    }
}
