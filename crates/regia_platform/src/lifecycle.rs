// SPDX-License-Identifier: MPL-2.0
//! Application lifecycle (`docs/specs/11-platform-and-input.md` § 2).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use regia_app::prelude::*;

/// A lifecycle transition. Written as a message and also stored in [`AppLifecycle::last_event`] while
/// the [`Lifecycle`] schedule runs for it.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEvent {
    /// First resume: windows exist, rendering may start. Always followed by `Resumed`.
    Started,
    /// The OS took the window away (Android: home button, screen off). Surfaces must be dropped.
    Suspended,
    /// The window is back (and on the first resume, right after `Started`).
    Resumed,
    /// The OS asks the app to free memory.
    LowMemory,
    /// The app is exiting.
    WillTerminate,
}

/// Where the app is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LifecycleState {
    /// Before the first resume.
    #[default]
    NotStarted,
    /// Windows exist and frames run.
    Running,
    /// Suspended by the OS: no surfaces, no frames.
    Suspended,
    /// Exiting.
    Terminating,
}

/// Current lifecycle state, plus the transition being processed while [`Lifecycle`] runs.
#[derive(Resource, Debug, Clone, Default)]
pub struct AppLifecycle {
    /// Current state.
    pub state: LifecycleState,
    /// The transition the [`Lifecycle`] schedule is running for (`None` outside it).
    pub last_event: Option<LifecycleEvent>,
    /// Number of `Resumed` transitions so far.
    pub resume_count: u64,
}

/// Pure state machine turning winit callbacks into [`LifecycleEvent`]s. winit may repeat
/// `resumed`/`suspended`; repeats produce nothing.
#[derive(Debug, Clone, Default)]
pub struct LifecycleTracker {
    state: LifecycleState,
}

impl LifecycleTracker {
    /// Current state.
    pub fn state(&self) -> LifecycleState {
        self.state
    }

    /// winit `resumed`.
    pub fn resumed(&mut self) -> Vec<LifecycleEvent> {
        match self.state {
            LifecycleState::NotStarted => {
                self.state = LifecycleState::Running;
                vec![LifecycleEvent::Started, LifecycleEvent::Resumed]
            }
            LifecycleState::Suspended => {
                self.state = LifecycleState::Running;
                vec![LifecycleEvent::Resumed]
            }
            LifecycleState::Running | LifecycleState::Terminating => Vec::new(),
        }
    }

    /// winit `suspended`.
    pub fn suspended(&mut self) -> Vec<LifecycleEvent> {
        if self.state == LifecycleState::Running {
            self.state = LifecycleState::Suspended;
            vec![LifecycleEvent::Suspended]
        } else {
            Vec::new()
        }
    }

    /// winit `memory_warning`.
    pub fn memory_warning(&mut self) -> Vec<LifecycleEvent> {
        if self.state == LifecycleState::Terminating {
            Vec::new()
        } else {
            vec![LifecycleEvent::LowMemory]
        }
    }

    /// winit `exiting`.
    pub fn exiting(&mut self) -> Vec<LifecycleEvent> {
        if self.state == LifecycleState::Terminating {
            return Vec::new();
        }
        let mut events = Vec::new();
        if self.state == LifecycleState::Running {
            events.push(LifecycleEvent::Suspended);
        }
        self.state = LifecycleState::Terminating;
        events.push(LifecycleEvent::WillTerminate);
        events
    }
}

/// What the platform lets an app do (spec 140 § 4 rule 4). Present by default (`PlatformPlugin`)
/// so menus can hide what the OS does not allow, such as a "Quit" item on iOS.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlatformCaps {
    /// The app may end itself. `false` on iOS: UIKit has no programmatic quit, `WindowCloseRequested`
    /// never arrives, and a shipping app that exits looks like a crash to the user and to App Review.
    /// The agent's `quit.request` still ends a dev or test build there (ADR-10753).
    pub can_quit: bool,
    /// The OS gives the app one window that is the whole screen (Android, iOS): size and mode
    /// requests are refused with `window_size_fixed`.
    pub fixed_window: bool,
}

impl PlatformCaps {
    /// The capabilities of the target operating system named like `std::env::consts::OS`
    /// (`"ios"`, `"android"`, `"linux"`, ...).
    #[must_use]
    pub fn for_os(target_os: &str) -> Self {
        Self {
            can_quit: target_os != "ios",
            fixed_window: matches!(target_os, "ios" | "android"),
        }
    }

    /// The capabilities of the platform this build runs on.
    #[must_use]
    pub fn current() -> Self {
        Self::for_os(std::env::consts::OS)
    }
}

impl Default for PlatformCaps {
    fn default() -> Self {
        Self::current()
    }
}

/// The "GPU suspended" flag and the count of submits made while it was set (spec 140 § 4 rule 1).
/// One process-wide instance ([`GPU_GATE`]) backs the public functions; tests use their own.
#[derive(Debug)]
struct GpuGate {
    suspended: AtomicBool,
    submits_while_suspended: AtomicU64,
}

impl GpuGate {
    const fn new() -> Self {
        Self {
            suspended: AtomicBool::new(false),
            submits_while_suspended: AtomicU64::new(0),
        }
    }

    fn set_suspended(&self, suspended: bool) {
        self.suspended.store(suspended, Ordering::SeqCst);
    }

    fn suspended(&self) -> bool {
        self.suspended.load(Ordering::SeqCst)
    }

    /// Counts a submit if suspended; returns the new count when it counted.
    fn note_submit(&self) -> Option<u64> {
        if !self.suspended.load(Ordering::Relaxed) {
            return None;
        }
        Some(self.submits_while_suspended.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn submits(&self) -> u64 {
        self.submits_while_suspended.load(Ordering::Relaxed)
    }
}

/// The process's gate. Only the windowed runner sets it, so headless worlds that share a test
/// process never see another world's suspension (and no test touches it).
static GPU_GATE: GpuGate = GpuGate::new();

/// Marks the process's GPU work as suspended (`true`) or allowed (`false`). The windowed runner
/// calls it on every `Suspended` and `Resumed` it applies (OS callbacks, wakes and
/// `lifecycle.drill` cycles): set after `Suspended` is applied, cleared before `Resumed` is.
pub fn set_gpu_suspended(suspended: bool) {
    GPU_GATE.set_suspended(suspended);
}

/// Whether GPU work is suspended now ([`set_gpu_suspended`]). Background GPU work (bakes,
/// readbacks, warm-up) checks it before it submits.
#[must_use]
pub fn gpu_suspended() -> bool {
    GPU_GATE.suspended()
}

/// Renderers call this on every queue submit. A submit while [`gpu_suspended`] is counted
/// ([`submits_while_suspended`]) and logged on the 1st, 2nd, 4th, 8th... occurrence: Metal refuses
/// command buffers from a backgrounded app, and iOS may end an app that keeps trying.
pub fn note_gpu_submit() {
    if let Some(count) = GPU_GATE.note_submit()
        && count.is_power_of_two()
    {
        tracing::warn!(
            target: "regia_platform",
            "gpu_submit_while_suspended: {count} queue submit(s) while the app was suspended (spec 140 § 4)"
        );
    }
}

/// Queue submits made while the app was suspended, since the process started. Must stay 0
/// (the surface audit's `submits_while_suspended`).
#[must_use]
pub fn submits_while_suspended() -> u64 {
    GPU_GATE.submits()
}

/// Applies one transition to the world: state resource, gameplay-time pause, message, and the
/// [`Lifecycle`] schedule. Logs the marker line `regia lifecycle: <event>` that test tooling waits for.
pub fn apply_transition(app: &mut App, event: LifecycleEvent) {
    tracing::info!(target: "regia_platform", "regia lifecycle: {event:?}");
    let world = app.world_mut();
    {
        let mut lifecycle = world.resource_mut::<AppLifecycle>();
        lifecycle.last_event = Some(event);
        // `LowMemory` can arrive in any state (Android sends it before the first resume and while
        // suspended); it never moves the state machine.
        lifecycle.state = match event {
            LifecycleEvent::Started | LifecycleEvent::Resumed => LifecycleState::Running,
            LifecycleEvent::LowMemory => lifecycle.state,
            LifecycleEvent::Suspended => LifecycleState::Suspended,
            LifecycleEvent::WillTerminate => LifecycleState::Terminating,
        };
        if event == LifecycleEvent::Resumed {
            lifecycle.resume_count += 1;
        }
    }
    match event {
        LifecycleEvent::Suspended => world.resource_mut::<Time>().set_suspended(true),
        LifecycleEvent::Resumed => {
            world.resource_mut::<Time>().set_suspended(false);
            world.resource_mut::<RealTime>().reset_clock();
        }
        _ => {}
    }
    world.write_message(event);
    app.run_lifecycle();
    app.world_mut().resource_mut::<AppLifecycle>().last_event = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use LifecycleEvent::*;

    #[test]
    fn first_resume_emits_started_and_resumed() {
        let mut t = LifecycleTracker::default();
        assert_eq!(t.resumed(), [Started, Resumed]);
        assert_eq!(t.state(), LifecycleState::Running);
    }

    #[test]
    fn suspend_resume_cycles_and_ignores_repeats() {
        let mut t = LifecycleTracker::default();
        t.resumed();
        for _ in 0..50 {
            assert_eq!(t.suspended(), [Suspended]);
            assert_eq!(t.suspended(), [], "duplicate suspended");
            assert_eq!(t.resumed(), [Resumed]);
            assert_eq!(t.resumed(), [], "duplicate resumed");
        }
    }

    #[test]
    fn memory_warning_and_exit() {
        let mut t = LifecycleTracker::default();
        t.resumed();
        assert_eq!(t.memory_warning(), [LowMemory]);
        assert_eq!(t.exiting(), [Suspended, WillTerminate]);
        assert_eq!(t.exiting(), []);
        assert_eq!(t.resumed(), []);
    }

    #[test]
    fn low_memory_keeps_the_state_it_found() {
        let mut app = App::new();
        app.init_resource::<AppLifecycle>()
            .add_message::<LifecycleEvent>();
        app.add_systems(Lifecycle, || {});
        apply_transition(&mut app, LowMemory);
        assert_eq!(
            app.world().resource::<AppLifecycle>().state,
            LifecycleState::NotStarted
        );
    }

    #[derive(Resource, Default)]
    struct Seen(Vec<(LifecycleEvent, LifecycleState)>);

    #[test]
    fn transitions_run_lifecycle_schedule_and_pause_time() {
        let mut app = App::new();
        app.init_resource::<AppLifecycle>()
            .init_resource::<Seen>()
            .add_message::<LifecycleEvent>();
        app.add_systems(Lifecycle, |l: Res<AppLifecycle>, mut seen: ResMut<Seen>| {
            if let Some(e) = l.last_event {
                seen.0.push((e, l.state));
            }
        });
        let mut t = LifecycleTracker::default();
        for e in t.resumed().into_iter().chain(t.suspended()) {
            apply_transition(&mut app, e);
        }
        assert!(app.world().resource::<Time>().is_suspended());
        for e in t.resumed() {
            apply_transition(&mut app, e);
        }
        let world = app.world();
        assert!(!world.resource::<Time>().is_suspended());
        assert_eq!(world.resource::<AppLifecycle>().resume_count, 2);
        assert_eq!(
            world.resource::<Seen>().0,
            [
                (Started, LifecycleState::Running),
                (Resumed, LifecycleState::Running),
                (Suspended, LifecycleState::Suspended),
                (Resumed, LifecycleState::Running)
            ]
        );
    }

    #[test]
    fn ios_cannot_quit_and_has_a_fixed_window() {
        let ios = PlatformCaps::for_os("ios");
        assert!(!ios.can_quit, "spec 140 § 4 rule 4: no self-quit on iOS");
        assert!(ios.fixed_window);
        let android = PlatformCaps::for_os("android");
        assert!(android.can_quit && android.fixed_window);
        for desktop in ["linux", "windows", "macos"] {
            let caps = PlatformCaps::for_os(desktop);
            assert!(caps.can_quit && !caps.fixed_window, "{desktop}");
        }
        assert_eq!(PlatformCaps::default(), PlatformCaps::current());
    }

    /// A local gate: the process-wide one is the runner's alone (other tests read its count).
    #[test]
    fn submits_count_only_while_suspended() {
        let gate = GpuGate::new();
        assert_eq!(gate.note_submit(), None, "a running app's submit is not counted");
        gate.set_suspended(true);
        assert!(gate.suspended());
        assert_eq!(gate.note_submit(), Some(1));
        assert_eq!(gate.note_submit(), Some(2));
        gate.set_suspended(false);
        assert!(!gate.suspended());
        assert_eq!(gate.note_submit(), None);
        assert_eq!(gate.submits(), 2);
        assert_eq!(submits_while_suspended(), 0, "no test touches the process's gate");
        assert!(!gpu_suspended());
    }

    #[test]
    fn low_memory_never_changes_the_state() {
        let mut app = App::new();
        app.init_resource::<AppLifecycle>()
            .add_message::<LifecycleEvent>();
        apply_transition(&mut app, LowMemory);
        assert_eq!(
            app.world().resource::<AppLifecycle>().state,
            LifecycleState::NotStarted,
            "a low-memory warning before the first resume must not start the app"
        );
        apply_transition(&mut app, Started);
        apply_transition(&mut app, Suspended);
        apply_transition(&mut app, LowMemory);
        assert_eq!(
            app.world().resource::<AppLifecycle>().state,
            LifecycleState::Suspended
        );
        apply_transition(&mut app, WillTerminate);
        apply_transition(&mut app, LowMemory);
        assert_eq!(
            app.world().resource::<AppLifecycle>().state,
            LifecycleState::Terminating
        );
    }
}
