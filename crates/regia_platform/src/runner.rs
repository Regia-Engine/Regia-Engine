// SPDX-License-Identifier: MPL-2.0
//! The winit runner (`docs/specs/11-platform-and-input.md` § 1–2): owns the OS event loop and drives
//! [`App::update`] once per redraw.

use regia_core::clock::Instant;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use regia_app::prelude::*;
use regia_app::{LoopControl, LoopMode, SurfaceAccess};
use regia_ecs::ecs::query::QueryState;
use regia_ecs::ecs::world::WorldId;
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, Ime, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::WindowId;

use crate::events::*;
use crate::lifecycle::{AppLifecycle, LifecycleTracker, apply_transition};
use crate::window::{
    DisplayHandle, ExtraWindowRefusal, ExtraWindowRefused, PrimaryWindow, Window, WindowHandles,
    WindowSettings, window_attributes,
};

/// Runner options, mainly for automated tests.
#[derive(Resource, Debug, Clone, Default)]
pub struct RunnerSettings {
    /// Desktop only: every N frames, run a full suspend → resume cycle through the same code path the
    /// OS uses, to exercise surface teardown and recreation without a device.
    pub simulate_suspend_every: Option<u64>,
}

/// A requested redraw that does not arrive within this time means the compositor stopped sending them
/// (Wayland sends no frame callbacks to windows on hidden workspaces, and often no occlusion event).
const STALL_AFTER: Duration = Duration::from_millis(250);

/// How long a requested redraw may stay undelivered before a FOCUSED window counts as stalled. A focused window
/// is almost always visible, so a missing callback for a quarter second is far more likely a slow frame or a
/// busy compositor than a hidden window (a partner game 10-16: a normal focused Hyprland window flapped into the hidden
/// throttle, 54 -> 25 -> 10 fps). Unfocused windows keep [`STALL_AFTER`] (the hidden-workspace case).
const FOCUSED_STALL_AFTER: Duration = Duration::from_secs(2);

/// The shortest time between two images of a visible window without keyboard focus: every second update of a
/// 60 Hz loop, so a game beside an editor keeps moving (ADR-17955).
const BACKGROUND_PRESENT_PERIOD: Duration = Duration::from_millis(30);

/// An update with a background image that takes this long was held by the display server: far above a slow frame,
/// below the one-second acquire timeout.
const BLOCKED_PRESENT: Duration = Duration::from_millis(250);

/// The first pause of [`BackgroundHold`] after a blocked image. Each blocked retry doubles it, up to
/// [`LONGEST_BLOCKED_PAUSE`].
const FIRST_BLOCKED_PAUSE: Duration = Duration::from_secs(2);

/// The longest pause after blocked images.
const LONGEST_BLOCKED_PAUSE: Duration = Duration::from_secs(8);

/// Keeps the images of a window without focus from holding up the game: a server or a physics tick must not wait
/// for a picture nobody may see (ADR-17955).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct BackgroundHold {
    /// No image before this time.
    until: Option<Instant>,
    /// The current pause of a blocked window; zero while images come through.
    pause: Duration,
}

impl BackgroundHold {
    /// Records the time of one update that asked for an image and ended at `end`. `tick` is the service period.
    fn note(&mut self, end: Instant, cost: Duration, tick: Duration) {
        if cost >= BLOCKED_PRESENT {
            self.pause = (self.pause * 2).clamp(FIRST_BLOCKED_PAUSE, LONGEST_BLOCKED_PAUSE);
            self.until = Some(end + self.pause);
        } else {
            self.pause = Duration::ZERO;
            // An update longer than a tick delays the ticks behind it: at most a fifth of the time goes to images.
            self.until = (cost > tick).then(|| end + cost * 4);
        }
    }

    /// Whether an image may be asked for at `now`.
    fn allows(&self, now: Instant) -> bool {
        self.until.is_none_or(|until| now >= until)
    }
}

/// Whether redraws have stalled: one was requested at `wanted_since` and has not arrived. Time spent inside our own
/// frames is not a stall: the clock starts when the redraw is requested, not when the last frame began.
/// `disabled` (`REGIA_NO_HIDDEN_THROTTLE`) turns the heuristic off; only explicit occlusion hides then.
fn redraw_stalled(wanted_since: Option<Instant>, now: Instant, focused: bool, disabled: bool) -> bool {
    let after = if focused { FOCUSED_STALL_AFTER } else { STALL_AFTER };
    !disabled && wanted_since.is_some_and(|since| now.saturating_duration_since(since) > after)
}

/// Whether a hidden (throttled) window is due a simulation step from `about_to_wait`: a forced frame, or the
/// throttle period has passed since the last step. Other wake-ups (a redraw that already stepped, input events)
/// must not add steps, or the step count depends on how many events the compositor sends.
fn hidden_frame_due(force: bool, since_last: Duration, throttle: Duration) -> bool {
    force || since_last >= throttle
}

/// Winit's wait start excludes our previous callbacks and frame work.
fn event_wait_duration(cause: StartCause, now: Instant) -> Option<Duration> {
    #[cfg(target_arch = "wasm32")]
    let _ = now;
    match cause {
        StartCause::WaitCancelled { start, .. } | StartCause::ResumeTimeReached { start, .. } => {
            #[cfg(not(target_arch = "wasm32"))]
            {
                Some(now.saturating_duration_since(start))
            }
            #[cfg(target_arch = "wasm32")]
            {
                Some(start.elapsed())
            }
        }
        StartCause::Init | StartCause::Poll => None,
    }
}

// An installed lifeline polls signal quits while an otherwise idle loop sleeps. It does not
// change the idle frame cadence: only a pending quit forces a frame at the next wake.
fn lifeline_idle_deadline(planned: Instant, now: Instant) -> Instant {
    planned.min(now + Duration::from_millis(100))
}

fn control_flow_until(deadline: Instant) -> ControlFlow {
    #[cfg(not(target_arch = "wasm32"))]
    {
        ControlFlow::WaitUntil(deadline)
    }
    // winit uses its own browser Instant type. Exchange a duration, never different clock types.
    #[cfg(target_arch = "wasm32")]
    {
        ControlFlow::wait_duration(deadline.saturating_duration_since(Instant::now()))
    }
}
fn hidden_deadline(frame_start: Instant, now: Instant, throttle: Duration) -> Instant {
    (frame_start + throttle).max(now)
}

fn hidden_poll_deadline(frame_start: Instant, now: Instant, throttle: Duration) -> Instant {
    hidden_deadline(frame_start, now, throttle).min(now + STALL_AFTER)
}

/// A focused or fullscreen window that has been "hidden" (occluded, or stalled redraws) for this long is
/// presented anyway. The hidden heuristics can be wrong (missing frame callbacks on a fullscreen Xwayland or HDR
/// surface; a stale occlusion event) and a wrong "hidden" on the focused, topmost window freezes the
/// screen while the game keeps running (a partner game 10-15: an unfocused fullscreen Wayland window, hidden for 10
/// minutes). A fullscreen window on a workspace that is really not shown may block in present for a while;
/// that is the price, and `Surface` acquire timeouts are already handled by the renderer.
const FOCUSED_HIDDEN_GRACE: Duration = Duration::from_secs(2);

/// Stall / visibility log lines are rate-limited to one per this interval, with a count of the rest.
const VISIBILITY_LOG_EVERY: Duration = Duration::from_secs(5);

/// Whether a window that has been hidden since `hidden_since` must be presented regardless: it is
/// focused or fullscreen (a fullscreen window stays on top of its workspace even without focus, so a
/// wrong "hidden" freezes the screen either way) and the hidden state has outlasted
/// [`FOCUSED_HIDDEN_GRACE`].
fn must_present_anyway(focused: bool, fullscreen: bool, hidden_since: Option<Instant>, now: Instant) -> bool {
    (focused || fullscreen)
        && hidden_since.is_some_and(|since| now.saturating_duration_since(since) >= FOCUSED_HIDDEN_GRACE)
}

/// Whether a loop started in `mode` wants the vsync thread. A vsync callback wakes the process on every
/// display refresh, which is what a [`LoopMode::Lazy`] app exists to avoid: it presents rarely, and its
/// swapchain paces the frames it does present (ADR-2533).
fn wants_display_clock(mode: LoopMode) -> bool {
    mode != LoopMode::Lazy
}

/// True while every window is hidden or redraws have stalled. Frames keep running at a throttled rate
/// (specs/11 § 2: minimise ≈ throttled frames) and the renderer skips presenting (presenting to a hidden
/// Wayland surface can block on vsync).
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurfacesHidden(pub bool);

/// Render ticks in a row from which [`OccludedAcquires::hides`] answers true.
pub const OCCLUDED_ACQUIRES_HIDE: u32 = 3;

/// Render ticks in a row on which the OS refused every window surface's texture because the window is
/// occluded (wgpu `CurrentSurfaceTexture::Occluded`; on macOS the window's occlusion state says "not
/// visible": a locked console, a sleeping display) (ADR-7335).
///
/// The renderer counts them; from [`OCCLUDED_ACQUIRES_HIDE`] on, the runner steps frames at the hidden
/// rate instead of on every redraw. winit reports occlusion only when it changes, so a window created
/// while already occluded never gets a `WindowEvent::Occluded`, and macOS keeps delivering redraws to it
/// at once: before this, such a window ran about 1,500 empty frames a second. [`SurfacesHidden`] stays
/// false meanwhile, so the renderer keeps asking for a texture on each step, and the first one it gets
/// resets the count and ends the throttle.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OccludedAcquires(pub u32);

impl OccludedAcquires {
    /// Notes one render tick: `attempted` window surfaces asked for a texture, `occluded` of them were
    /// refused as occluded, and `acquired` says whether any surface got one. A tick that tried nothing
    /// (no window, a zero-sized one) leaves the count alone.
    pub fn note_tick(&mut self, attempted: u32, occluded: u32, acquired: bool) {
        if acquired {
            self.0 = 0;
        } else if attempted > 0 && occluded >= attempted {
            self.0 = self.0.saturating_add(1);
        } else if attempted > 0 {
            self.0 = 0;
        }
    }

    /// The OS has refused the surfaces as occluded for [`OCCLUDED_ACQUIRES_HIDE`] ticks in a row.
    pub fn hides(self) -> bool {
        self.0 >= OCCLUDED_ACQUIRES_HIDE
    }
}

/// Whether a `RedrawRequested` runs a frame. While the OS refuses the surfaces as occluded
/// ([`OccludedAcquires::hides`]) only one frame per `throttle` runs, the hidden rate; otherwise every
/// redraw does.
fn redraw_runs_frame(refused: bool, since_last: Duration, throttle: Duration) -> bool {
    !refused || hidden_frame_due(false, since_last, throttle)
}

/// The window that has keyboard focus, as the windowing system last reported it (`None` while no window of
/// this app has it). The renderer reads it to decide which windows wait for the compositor (ADR-1750).
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FocusedWindow(pub Option<Entity>);

impl FocusedWindow {
    /// Applies one focus event: a gain names the window, a loss clears it only if that window held the
    /// focus (some compositors send the new window's gain before the old window's loss).
    pub fn update(&mut self, window: Entity, focused: bool) {
        if focused {
            self.0 = Some(window);
        } else if self.0 == Some(window) {
            self.0 = None;
        }
    }

    /// Forgets `window` when it is destroyed while holding the focus.
    pub fn window_destroyed(&mut self, window: Entity) {
        self.update(window, false);
    }
}

/// True when frames are rendered by a software (CPU) adapter: lavapipe, llvmpipe, WARP.
///
/// A plain fact for crates that must not depend on the renderer: `regia_render` publishes it
/// whenever its `RenderDevice` is created or replaced, and the audio output gate's `Auto` throttle
/// reads it (a CPU-bound software renderer starves the realtime audio callback). Absent or `false`
/// means a hardware adapter, or no device yet.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SoftwareRenderer(pub bool);

/// How often the machine slept while the app ran (Steam Deck: the Deck's power button or lid). The
/// runner updates it when [`crate::sleep::SleepDetector`] sees a gap and answers with a synthetic
/// suspend → resume cycle, because winit reports `suspended` only on mobile.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemSleepStats {
    /// Sleeps detected.
    pub sleeps: u32,
    /// Total time slept.
    pub total_slept: Duration,
}

/// Frame pacing on the display's vsync, where the platform has a tick source (ADR-1942).
struct DisplayClock {
    pacer: crate::frame_pacing::DisplayPacer,
    thread: crate::platform::VsyncThread,
    /// The rate last suggested to the compositor.
    hint: Option<f32>,
    /// The frame loop's performance hint session (ADR-5461).
    perf: Option<crate::platform::PerfHintSession>,
    /// The kernel id of the frame loop thread (the one that started the clock).
    loop_thread: i32,
}

impl DisplayClock {
    /// Keeps the performance hint session in step with `hint.enabled` and reports a paced frame's
    /// `work` against the slot of `row` (ADR-5461).
    fn drive_perf_hint(
        &mut self,
        hint: &mut crate::frame_pacing::FramePerfHint,
        row: &crate::frame_pacing::PacingTraceRow,
        work: Duration,
    ) {
        if !hint.enabled {
            if self.perf.take().is_some() {
                tracing::info!(target: "regia_platform", "frame pacing: performance hint session closed");
            }
            *hint = crate::frame_pacing::FramePerfHint {
                enabled: false,
                ..Default::default()
            };
            return;
        }
        let Some(target) = crate::frame_pacing::perf_hint_target_ns(row.period_ns, row.interval) else {
            return;
        };
        if !row.paced {
            return;
        }
        let as_i64 = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        if self.perf.is_none() && !hint.unavailable {
            let threads: Vec<i32> = std::iter::once(self.loop_thread)
                .chain(self.thread.thread_id())
                .filter(|t| *t > 0)
                .collect();
            self.perf = crate::platform::PerfHintSession::open(&threads, as_i64(target));
            hint.active = self.perf.is_some();
            hint.unavailable = self.perf.is_none();
            hint.target_ns = self.perf.as_ref().map(|_| target);
            if hint.active {
                tracing::info!(
                    target: "regia_platform",
                    "frame pacing: performance hint session for {} threads, target {:.2} ms",
                    threads.len(),
                    target as f64 / 1e6
                );
            } else {
                tracing::info!(target: "regia_platform", "frame pacing: no performance hint session");
            }
        }
        let Some(session) = self.perf.as_mut() else {
            return;
        };
        if crate::frame_pacing::perf_hint_retarget(hint.target_ns, target) {
            if session.set_target(as_i64(target)) {
                hint.target_ns = Some(target);
            } else {
                hint.failures += 1;
            }
        }
        let work = as_i64(u64::try_from(work.as_nanos()).unwrap_or(u64::MAX));
        if session.report(work) {
            hint.reports += 1;
        } else {
            hint.failures += 1;
        }
    }
}

/// How many event-loop turns the runner keeps turning after the clean exit, at most, so the OS can
/// destroy the windows it dropped (ADR-10907). winit on Windows destroys a dropped window only
/// through a message posted to it; once `run_app` has returned nothing dispatches that message, the
/// window stays on screen and Windows reports it as not responding. One turn dispatches it; the
/// rest is margin for platforms that never report `Destroyed`, which end after these turns.
pub(crate) const EXIT_DRAIN_TURNS: u32 = 8;

/// The runner's exit after the clean exit has run inside the event loop (ADR-10907): the windows
/// the clean exit dropped that the OS has not reported destroyed yet, and the loop turns left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExitDrain {
    pending: Vec<WindowId>,
    turns_left: u32,
}

impl ExitDrain {
    /// Waits for `windows` to be destroyed, for at most `turns` loop turns.
    pub(crate) fn new(windows: impl IntoIterator<Item = WindowId>, turns: u32) -> Self {
        Self {
            pending: windows.into_iter().collect(),
            turns_left: turns,
        }
    }

    /// The OS reported `window` destroyed.
    pub(crate) fn destroyed(&mut self, window: WindowId) {
        self.pending.retain(|w| *w != window);
    }

    /// One event-loop turn has ended; `true` when the loop may end now (every window destroyed, or
    /// out of turns).
    pub(crate) fn turn(&mut self) -> bool {
        if self.pending.is_empty() {
            return true;
        }
        self.turns_left = self.turns_left.saturating_sub(1);
        self.turns_left == 0
    }

    /// Windows dropped and not reported destroyed yet.
    pub(crate) fn pending(&self) -> usize {
        self.pending.len()
    }
}

struct WinitRunner {
    #[cfg(windows)]
    _timer_resolution: crate::platform::FrameTimerResolution,
    app: App,
    sleep: crate::sleep::SleepDetector,
    display_clock: Option<DisplayClock>,
    tracker: LifecycleTracker,
    windows: HashMap<WindowId, Entity>,
    primary: Option<Entity>,
    /// Per window: occluded (winit `Occluded`).
    hidden: HashMap<WindowId, bool>,
    /// Per window: zero-sized (minimised). Kept apart from `hidden` so a resize of a still
    /// occluded window does not clear the occlusion.
    zero_sized: HashMap<WindowId, bool>,
    exit: Option<AppExit>,
    /// The clean exit released the OS windows; the loop turns until the OS destroyed them
    /// (ADR-10907). The GPU teardown is [`Self::gpu_exit`] and runs when the drain ends
    /// (ADR-16433), so a callback during the drain still sees the world.
    exit_drain: Option<ExitDrain>,
    /// GPU teardown waiting until the exit drain has pumped window destruction.
    gpu_exit: Option<crate::exit::CleanExitResume>,
    /// Run the next frame directly from `about_to_wait` instead of waiting for `RedrawRequested`.
    /// Set after every resume: recreated surfaces have presented nothing yet, and on Wayland winit only
    /// delivers redraws after a frame callback, which an unmapped surface never gets.
    force_frame: bool,
    /// Since when a redraw has been requested and not delivered (`None`: none outstanding).
    redraw_wanted_since: Option<Instant>,
    /// `REGIA_NO_HIDDEN_THROTTLE=1`: the redraw-stall heuristic is off.
    no_hidden_throttle: bool,
    /// Redraws stopped arriving; running throttled frames until one does.
    stalled: bool,
    /// When the last frame started.
    last_frame: Instant,
    /// An input or window event arrived since the last frame ([`LoopMode::Lazy`] runs a frame).
    dirty: bool,
    /// The primary window has input focus (from `WindowEvent::Focused`).
    focused: bool,
    /// A desktop focus loss left every game window without keyboard focus.
    background: bool,
    /// Start of the last background presentation opportunity.
    last_background_probe: Option<Instant>,
    /// The pause after a slow or blocked background image of this focus loss.
    background_hold: BackgroundHold,
    /// Since when the surfaces have counted as hidden (occluded or stalled); `None` while visible.
    hidden_since: Option<Instant>,
    /// The forced-present override has been logged for this hidden episode.
    forced_logged: bool,
    /// Last time a stall / visibility line was logged, and how many were suppressed since.
    last_visibility_log: Option<Instant>,
    suppressed_visibility_logs: u32,
    /// The OS appearance last reported as `SystemThemeChanged` (true = dark).
    last_dark: Option<bool>,
    /// Native OS color-scheme feed (Linux XDG Desktop Portal Settings; inert elsewhere).
    theme_feed: crate::system_theme::SystemThemeFeed,
    /// The OS accessibility settings last read (ADR-16831).
    os_accessibility: crate::OsAccessibilitySettings,
    /// Follows them on desktop, from the first window to the end of the event loop.
    accessibility_watcher: Option<crate::OsAccessibilityWatcher>,
    /// Reads the OS display density as a scale factor, live (ADR-5379): Android's
    /// `Configuration.densityDpi / 160` through JNI, `None` elsewhere (winit's value stands).
    display_scale: fn() -> Option<f64>,
    /// The stage function, when the app runs stages (ADR-11184).
    stages: Option<crate::stages::StageDriver>,
    /// OS windows created in this process ([`crate::stages::StageRunnerStats::windows_created`]).
    windows_created: u32,
    /// The primary window was created hidden ([`crate::WindowReveal`]) and is not shown yet.
    reveal_pending: bool,
    /// OS cursors created from [`crate::CursorImage`]s, by image content.
    cursor_images: crate::cursor_image::CursorImageCache<winit::window::CustomCursor>,
    /// The cached `Window` query of the extra-window opener and the world it was built for (a stage
    /// change swaps the world, and a query state only runs on its own world).
    window_query: Option<(WorldId, QueryState<Entity, With<Window>>)>,
    /// `Window` entities without an OS id, reused every frame so a frame with nothing to open
    /// allocates nothing.
    awaiting_windows: Vec<Entity>,
    /// The [`crate::MobileScreen`] each OS window has.
    #[cfg(target_os = "ios")]
    mobile_screen: crate::mobile_screen::MobileScreenSync<WindowId>,
}

/// The scale factor of an Android density in dpi (`densityDpi / 160`, winit's formula); `None`
/// for a density that is not positive.
#[cfg(any(target_os = "android", test))]
pub(crate) fn scale_from_density_dpi(dpi: i32) -> Option<f64> {
    (dpi > 0).then(|| f64::from(dpi) / 160.0)
}

/// The live OS display scale ([`WinitRunner::display_scale`] outside tests).
fn os_display_scale() -> Option<f64> {
    #[cfg(target_os = "android")]
    {
        crate::platform::system_display_scale()
    }
    #[cfg(not(target_os = "android"))]
    {
        None
    }
}

/// One OS window opened for a [`Window`] that is not the primary.
struct OpenedOsWindow {
    id: WindowId,
    handle: Option<Arc<winit::window::Window>>,
    physical_size: (u32, u32),
    scale_factor: f64,
    focused: bool,
    theme_dark: Option<bool>,
    monitor: Option<crate::window::MonitorExtent>,
    /// The index into the creation-time monitor list of the monitor a fullscreen window opened
    /// on; `None` when it opened windowed.
    fullscreen_monitor: Option<usize>,
    /// That monitor's name, when the OS reports one.
    fullscreen_monitor_name: Option<String>,
}

/// The attributes a non-primary OS window is created with (visible), and the index into
/// `monitors` of the monitor a fullscreen one opens on, as for the primary window.
/// [`crate::WindowReveal`] defers only the primary window (nothing reveals another one later),
/// and the screen-reader adapter, which wants a hidden window at creation, attaches to the
/// primary only.
fn extra_window_attributes(
    window: &Window,
    screen: &crate::MobileScreen,
    monitors: &crate::window_os::ListedMonitors,
) -> (winit::window::WindowAttributes, Option<usize>) {
    let (attributes, monitor) = window_attributes(window, monitors);
    (crate::window_os::with_mobile_screen(attributes, screen), monitor)
}

impl WinitRunner {
    fn transition(&mut self, events: Vec<crate::LifecycleEvent>) {
        for event in events {
            if event == crate::LifecycleEvent::Resumed {
                self.force_frame = true;
                self.redraw_wanted_since = None;
                // GPU work is allowed again before the renderer recreates its surfaces (spec 140
                // § 4 rule 1); the `Suspended` arm below forbids it after they are dropped.
                crate::set_gpu_suspended(false);
            }
            if let Some(clock) = &mut self.display_clock {
                match event {
                    crate::LifecycleEvent::Resumed => {
                        clock.pacer.resume_ticks();
                        clock.thread.set_active(true);
                        // The new surface has no rate preference yet.
                        clock.hint = None;
                    }
                    crate::LifecycleEvent::Suspended => {
                        clock.thread.set_active(false);
                        clock.pacer.suspend_ticks();
                    }
                    _ => {}
                }
            }
            apply_transition(&mut self.app, event);
            if event == crate::LifecycleEvent::Suspended {
                crate::set_gpu_suspended(true);
            }
        }
    }

    /// Applies a [`crate::MobileScreen`] change to the open windows. The event loop is on the main
    /// thread, so the UIKit calls run in place.
    #[cfg(target_os = "ios")]
    fn sync_mobile_screen(&mut self) {
        let world = self.app.world_mut();
        let Some(wanted) = world.get_resource::<crate::MobileScreen>().copied() else {
            return;
        };
        let mut changed = false;
        if let Some(handles) = world.get_resource::<WindowHandles>() {
            for (_, window) in handles.iter() {
                changed |= self.mobile_screen.sync(window.id(), wanted, window.as_ref());
            }
        }
        if changed {
            tracing::info!(target: "regia_platform", "mobile screen applied: {wanted:?}");
        }
        let applied = crate::MobileScreenApplied(self.mobile_screen.applied());
        if world.get_resource::<crate::MobileScreenApplied>() != Some(&applied) {
            world.insert_resource(applied);
        }
    }

    /// Folds queued browser page signals (visibility, freeze, pagehide/pageshow, blur, GPU loss)
    /// into one suspend or resume each, through the same transitions a native suspend takes
    /// (ADR-11335). Runs before the runner decides whether a frame may run.
    #[cfg(target_arch = "wasm32")]
    fn drain_web_page_events(&mut self) {
        for event in crate::platform::take_web_page_events() {
            let step = crate::web_lifecycle::web_page_step(self.app.world_mut(), &mut self.tracker, event);
            self.transition(step.transitions);
        }
    }

    /// Starts the platform's vsync ticks; without a tick source frames stay on the software cap.
    fn start_display_clock(&mut self) {
        if self.display_clock.is_some() || !wants_display_clock(self.loop_control().mode()) {
            return;
        }
        let ticks = crate::frame_pacing::VsyncTicks::new();
        let Some(thread) = crate::platform::start_vsync_thread(ticks.clone()) else {
            return;
        };
        let source = crate::frame_pacing::PacingSource::Choreographer;
        let mut pacer = crate::frame_pacing::DisplayPacer::new(ticks, source, crate::platform::monotonic_ns);
        pacer.set_sched_probe(Some(crate::platform::thread_sched_sample));
        self.display_clock = Some(DisplayClock {
            pacer,
            thread,
            hint: None,
            perf: None,
            loop_thread: crate::platform::current_thread_id(),
        });
    }

    /// Paces the frame that just ran on the display's vsync. `false` leaves it to the software cap.
    fn pace_on_display(&mut self, cost: Duration) -> bool {
        if self.display_clock.is_none() {
            return false;
        }
        let hidden = self.all_hidden() || self.stalled;
        let bench = self.loop_control().mode() == LoopMode::Bench;
        let Some(clock) = &mut self.display_clock else {
            return false;
        };
        let world = self.app.world();
        let settings = world
            .get_resource::<crate::frame_pacing::FramePacingSettings>()
            .copied()
            .unwrap_or_default();
        let mode = settings.mode;
        let cap = world
            .get_resource::<regia_app::FramePacing>()
            .and_then(regia_app::FramePacing::period);
        let swapchain_wait = crate::frame_pacing::take_swapchain_wait().min(cost);
        let wake_ahead = world
            .get_resource::<crate::frame_pacing::FrameWakeAhead>()
            .copied()
            .unwrap_or_default();
        clock.pacer.set_wake_ahead(wake_ahead.lead_ns);
        let steady = world
            .get_resource::<crate::frame_pacing::FrameSteadyStart>()
            .copied()
            .unwrap_or_default();
        clock.pacer.set_grid_release(steady.grid);
        clock.pacer.set_grid_follow(steady.grid_follow);
        clock.pacer.set_start_offset(steady.start_offset_ns);
        clock.pacer.set_auto_offset(steady.auto_offset);
        clock.pacer.set_drain_run(steady.drain_run);
        let waited = if hidden || bench {
            clock.pacer.skip_frame();
            None
        } else {
            clock.pacer.pace_frame(cost, swapchain_wait, cap, settings)
        };
        let row = clock.pacer.trace_row(cost, swapchain_wait, waited);
        let mut perf_hint = world
            .get_resource::<crate::frame_pacing::FramePerfHint>()
            .copied()
            .unwrap_or_default();
        let perf_before = perf_hint;
        clock.drive_perf_hint(&mut perf_hint, &row, cost.saturating_sub(swapchain_wait));
        let mut report = clock.pacer.report(mode);
        // A rate only means something while frames follow it.
        let hint = clock
            .pacer
            .frame_rate_hint()
            .filter(|_| report.source != crate::frame_pacing::PacingSource::Software);
        // The estimate wobbles by a fraction of a hertz: only a real change reaches the compositor.
        let moved = match (hint, clock.hint) {
            (Some(new), Some(old)) => (new - old).abs() > 1.0,
            (None, None) => false,
            _ => true,
        };
        if moved {
            clock.hint = hint;
            for (_, os) in world.resource::<WindowHandles>().iter() {
                crate::platform::set_frame_rate_hint(os, hint.unwrap_or(0.0));
            }
        }
        report.frame_rate_hint = hint;
        if let Some(mut trace) = self
            .app
            .world_mut()
            .get_resource_mut::<crate::frame_pacing::FramePacingTrace>()
        {
            trace.push(crate::frame_pacing::PacingTraceRow { hint_hz: hint, ..row });
        }
        if let Some(mut slot) = self
            .app
            .world_mut()
            .get_resource_mut::<crate::frame_pacing::FramePacingReport>()
        {
            *slot = report;
        }
        let (polled, predicted) = (clock.pacer.polled_releases(), clock.pacer.predicted_releases());
        if (polled, predicted) != (wake_ahead.polled_releases, wake_ahead.predicted_releases)
            && let Some(mut slot) = self
                .app
                .world_mut()
                .get_resource_mut::<crate::frame_pacing::FrameWakeAhead>()
        {
            slot.polled_releases = polled;
            slot.predicted_releases = predicted;
        }
        if perf_hint != perf_before
            && let Some(mut slot) = self
                .app
                .world_mut()
                .get_resource_mut::<crate::frame_pacing::FramePerfHint>()
        {
            *slot = perf_hint;
        }
        let grid_releases = clock.pacer.grid_releases();
        let tuned_offset_ns = clock.pacer.tuned_offset_ns();
        if (grid_releases, tuned_offset_ns) != (steady.grid_releases, steady.tuned_offset_ns)
            && let Some(mut slot) = self
                .app
                .world_mut()
                .get_resource_mut::<crate::frame_pacing::FrameSteadyStart>()
        {
            slot.grid_releases = grid_releases;
            slot.tuned_offset_ns = tuned_offset_ns;
        }
        if let Some(waited) = waited {
            self.app.note_pacing_wait(waited);
        }
        waited.is_some()
    }

    fn create_primary_window(&mut self, event_loop: &ActiveEventLoop) -> bool {
        let settings = self
            .app
            .world()
            .get_resource::<WindowSettings>()
            .cloned()
            .unwrap_or_default();
        let screen = self
            .app
            .world()
            .get_resource::<crate::MobileScreen>()
            .copied()
            .unwrap_or_default();
        // A fullscreen window opens on the monitor its selector resolves to in this list.
        let monitors = crate::window_os::event_loop_monitors(event_loop);
        let (attributes, fullscreen_monitor) = window_attributes(&settings.window, &monitors);
        let attributes = crate::window_os::with_mobile_screen(attributes, &screen);
        // A host that wants no empty window on screen creates it hidden (ADR-11184).
        let reveal = self
            .app
            .world()
            .get_resource::<crate::WindowReveal>()
            .copied()
            .unwrap_or_default();
        let deferred = reveal.creates_hidden();
        let attributes = {
            let visible = attributes.visible && !deferred;
            attributes.with_visible(visible)
        };
        // The screen-reader adapter subclasses the window before it is first shown (ADR-1998).
        #[cfg(feature = "accesskit")]
        let hidden = crate::accessibility::wants_hidden_window(self.app.world());
        #[cfg(feature = "accesskit")]
        let attributes = {
            let visible = attributes.visible && !hidden;
            attributes.with_visible(visible)
        };
        let os_window = match event_loop.create_window(attributes) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                tracing::error!(target: "regia_platform", "cannot create window: {err}");
                return false;
            }
        };
        crate::window_os::publish_monitors(
            self.app.world_mut(),
            &monitors,
            &os_window,
            crate::platform::fractional_scaling(event_loop),
        );
        let size = os_window.inner_size();
        let mut window = settings.window;
        window.physical_size = (size.width, size.height);
        window.scale_factor = os_window.scale_factor();
        let world = self.app.world_mut();
        world.insert_resource(DisplayHandle(event_loop.owned_display_handle()));
        let entity = world
            .spawn((
                crate::window_os::KeptWindowState(crate::window_os::creation_baseline(
                    &window,
                    crate::window_os::created_mode(window.mode, fullscreen_monitor.is_some()),
                )),
                window,
                PrimaryWindow,
                Name::new("Primary Window"),
                crate::window::WindowStatus {
                    monitor: os_window.current_monitor().map(|m| crate::window::MonitorExtent {
                        physical_size: (m.size().width, m.size().height),
                        scale_factor: m.scale_factor(),
                    }),
                    fullscreen_monitor,
                    fullscreen_monitor_name: fullscreen_monitor
                        .and_then(|index| monitors.infos.get(index))
                        .and_then(|m| m.name.clone()),
                    ..Default::default()
                },
                crate::cursor_grab::CursorGrabState::for_backend(crate::platform::cursor_grab_backend(
                    &os_window,
                )),
                crate::window::WindowOcclusion::default(),
                crate::WindowMinimized::default(),
                crate::WindowPresent::default(),
                crate::RenderFramesSkipped::default(),
            ))
            .id();
        world
            .resource_mut::<WindowHandles>()
            .insert(entity, os_window.clone());
        if let Err(error) = crate::alt_menu::install(&os_window) {
            tracing::warn!(target: "regia_platform", %error, "bare-Alt menu suppression unavailable");
        }
        // Windows: the exe's icon resource 1 on the title bar and taskbar (no-op elsewhere).
        crate::platform::apply_exe_icon(&os_window);
        self.windows.insert(os_window.id(), entity);
        #[cfg(target_os = "ios")]
        self.mobile_screen.opened(os_window.id(), screen);
        self.primary = Some(entity);
        // iOS draws on UIKit's update cycle, which a ProMotion panel runs at 60 Hz unless something
        // asks for more: ask for the panel's full rate (ADR-10913); the pacer's hint lowers it.
        if cfg!(target_os = "ios") {
            crate::platform::set_frame_rate_hint(&os_window, 0.0);
        }
        // Start focused when the OS says the new window already has focus: some platforms send no
        // `Focused(true)` for a window created focused (KI-RN-027, ADR-10193).
        self.adopt_initial_focus(entity, os_window.has_focus());
        #[cfg(feature = "accesskit")]
        {
            crate::accessibility::attach_to_window(self.app.world_mut(), entity, &os_window);
            if hidden && !deferred {
                os_window.set_visible(true);
            }
        }
        self.reveal_pending = deferred;
        self.windows_created = self.windows_created.saturating_add(1);
        self.publish_stage_stats(None);
        self.poll_theme_feed();
        let dark = os_window
            .theme()
            .map(|theme| theme == winit::window::Theme::Dark)
            .or_else(|| self.platform_dark_appearance());
        self.report_appearance(entity, dark);
        self.watch_os_accessibility(&os_window);
        self.report_os_accessibility();
        tracing::info!(
            target: "regia_platform",
            "window created: {}x{} physical, scale {:.2}, backend {}, fullscreen {}",
            size.width,
            size.height,
            os_window.scale_factor(),
            display_backend(&os_window),
            os_window.fullscreen().is_some()
        );
        true
    }

    /// `Window` entities that are not in the OS id map, in entity order. The returned buffer is
    /// [`Self::awaiting_windows`]; hand it back with [`Self::return_awaiting_windows`].
    ///
    /// Runs every frame: the query state is kept across frames (rebuilt only for a new world) and the
    /// known windows are few, so a linear scan of the id map beats building a set.
    fn window_entities_without_os_id(&mut self) -> Vec<Entity> {
        let world_id = self.app.world().id();
        let query = match &mut self.window_query {
            Some((id, query)) if *id == world_id => query,
            slot => {
                let query = self.app.world_mut().query_filtered::<Entity, With<Window>>();
                &mut slot.insert((world_id, query)).1
            }
        };
        let mut found = std::mem::take(&mut self.awaiting_windows);
        found.clear();
        for entity in query.iter(self.app.world()) {
            if !self.windows.values().any(|known| *known == entity) {
                found.push(entity);
            }
        }
        found.sort_unstable();
        found
    }

    /// Keeps the buffer of [`Self::window_entities_without_os_id`] for the next frame.
    fn return_awaiting_windows(&mut self, mut buffer: Vec<Entity>) {
        buffer.clear();
        self.awaiting_windows = buffer;
    }

    /// The OS window id recorded for `entity`, when this runner has opened one.
    ///
    /// Production maps an OS id to an entity. The reverse lookup exists for tests.
    #[cfg(test)]
    fn os_window_id(&self, entity: Entity) -> Option<WindowId> {
        self.windows
            .iter()
            .find(|(_, mapped)| **mapped == entity)
            .map(|(id, _)| *id)
    }

    /// Opens an OS window for every [`Window`] that does not have one yet.
    ///
    /// The primary window is created by [`Self::create_primary_window`]. Every other `Window`
    /// gets its own OS window and id on desktop (ADR-14074). Android and iOS have one fixed OS
    /// window, so a further `Window` is marked [`ExtraWindowRefused`] and is not retried.
    fn open_extra_windows(&mut self, event_loop: &ActiveEventLoop) {
        let screen = self
            .app
            .world()
            .get_resource::<crate::MobileScreen>()
            .copied()
            .unwrap_or_default();
        let handles_theme_feed = self.theme_feed.handles_platform();
        let feed_dark = self.theme_feed.current_dark();
        self.open_extra_windows_with(crate::platform::FIXED_WINDOW, |window| {
            // Listed per opened window, so a frame with no window to open enumerates nothing.
            let monitors = crate::window_os::event_loop_monitors(event_loop);
            let (attributes, fullscreen_monitor) = extra_window_attributes(window, &screen, &monitors);
            let fullscreen_monitor_name = fullscreen_monitor
                .and_then(|index| monitors.infos.get(index))
                .and_then(|m| m.name.clone());
            let os_window = match event_loop.create_window(attributes) {
                Ok(created) => Arc::new(created),
                Err(err) => {
                    tracing::error!(target: "regia_platform", "cannot create extra window: {err}");
                    return None;
                }
            };
            let size = os_window.inner_size();
            let scale = os_window.scale_factor();
            let id = os_window.id();
            let focused = os_window.has_focus();
            let monitor = os_window
                .current_monitor()
                .map(|monitor| crate::window::MonitorExtent {
                    physical_size: (monitor.size().width, monitor.size().height),
                    scale_factor: monitor.scale_factor(),
                });
            let theme_dark = os_window
                .theme()
                .map(|theme| theme == winit::window::Theme::Dark)
                .or_else(|| {
                    if handles_theme_feed {
                        feed_dark
                    } else {
                        crate::platform::system_dark_appearance()
                    }
                });
            tracing::info!(
                target: "regia_platform",
                "extra window created: {}x{} physical, scale {:.2}, id {}",
                size.width,
                size.height,
                scale,
                u64::from(id)
            );
            Some(OpenedOsWindow {
                id,
                handle: Some(os_window),
                physical_size: (size.width, size.height),
                scale_factor: scale,
                focused,
                theme_dark,
                monitor,
                fullscreen_monitor,
                fullscreen_monitor_name,
            })
        });
    }

    /// Records an OS id for each waiting [`Window`] `create` accepts, and drops ids whose
    /// entity no longer has a [`Window`].
    fn open_extra_windows_with(
        &mut self,
        fixed: bool,
        mut create: impl FnMut(&Window) -> Option<OpenedOsWindow>,
    ) {
        if fixed {
            self.close_os_windows_without_a_component();
            self.refuse_extra_windows();
            return;
        }
        self.close_os_windows_without_a_component();
        let awaiting = self.window_entities_without_os_id();
        for &entity in &awaiting {
            if self.app.world().get::<ExtraWindowRefused>(entity).is_some() {
                continue;
            }
            let Some(window) = self.app.world().get::<Window>(entity).cloned() else {
                continue;
            };
            let _span = tracing::info_span!("open_extra_window").entered();
            match create(&window) {
                Some(opened) => self.bind_opened_window(entity, &window, opened),
                None => {
                    if self.mark_extra_window_refused(entity, ExtraWindowRefusal::CreateFailed) {
                        tracing::warn!(
                            target: "regia_platform",
                            "window {entity}: the OS refused to open it ({}); remove ExtraWindowRefused to try again",
                            ExtraWindowRefusal::CreateFailed.code()
                        );
                    }
                }
            }
        }
        self.return_awaiting_windows(awaiting);
    }

    /// Marks every `Window` without an OS id as refused. A second call does not log again.
    fn refuse_extra_windows(&mut self) {
        let awaiting = self.window_entities_without_os_id();
        for &entity in &awaiting {
            if self.mark_extra_window_refused(entity, ExtraWindowRefusal::FixedWindowPlatform) {
                tracing::warn!(
                    target: "regia_platform",
                    "window {entity}: not opened, this platform has one OS window ({})",
                    ExtraWindowRefusal::FixedWindowPlatform.code()
                );
            }
        }
        self.return_awaiting_windows(awaiting);
    }

    /// Inserts [`ExtraWindowRefused`] once. Returns whether this call inserted it.
    fn mark_extra_window_refused(&mut self, entity: Entity, reason: ExtraWindowRefusal) -> bool {
        if self.app.world().get::<ExtraWindowRefused>(entity).is_some() {
            return false;
        }
        let Ok(mut row) = self.app.world_mut().get_entity_mut(entity) else {
            return false;
        };
        row.insert(ExtraWindowRefused { reason });
        true
    }

    /// Drops OS windows whose entity no longer has a [`Window`] (despawn or component removal).
    fn close_os_windows_without_a_component(&mut self) {
        // Every frame: nothing to drop is the common case, checked without allocating.
        if self
            .windows
            .values()
            .all(|entity| self.app.world().get::<Window>(*entity).is_some())
        {
            return;
        }
        let known: Vec<(WindowId, Entity)> = self.windows.iter().map(|(id, entity)| (*id, *entity)).collect();
        let stale: Vec<(WindowId, Entity)> = known
            .into_iter()
            .filter(|(_, entity)| self.app.world().get::<Window>(*entity).is_none())
            .collect();
        for (id, entity) in stale {
            self.windows.remove(&id);
            #[cfg(target_os = "ios")]
            self.mobile_screen.closed(id);
            self.hidden.remove(&id);
            self.zero_sized.remove(&id);
            if let Some(mut handles) = self.app.world_mut().get_resource_mut::<WindowHandles>() {
                handles.remove(entity);
            }
            // The same focus bookkeeping as `WindowEvent::Destroyed`: a closed window cannot hold focus.
            if self.primary == Some(entity) {
                self.primary = None;
                self.focused = false;
            }
            self.forget_window_focus(entity);
        }
    }

    /// Stores `opened` on `entity`: the id map, the handle when there is one, and the size the
    /// OS reported so the next `PostUpdate` does not treat creation as a resize.
    fn bind_opened_window(&mut self, entity: Entity, window: &Window, opened: OpenedOsWindow) {
        let mut recorded = window.clone();
        recorded.physical_size = opened.physical_size;
        recorded.scale_factor = opened.scale_factor;
        if let Some(mut stored) = self.app.world_mut().get_mut::<Window>(entity) {
            stored.physical_size = recorded.physical_size;
            stored.scale_factor = recorded.scale_factor;
        }
        let baseline = crate::window_os::creation_baseline(
            &recorded,
            crate::window_os::created_mode(recorded.mode, opened.fullscreen_monitor.is_some()),
        );
        let monitor = opened.monitor;
        let title = std::mem::take(&mut recorded.title);
        let title = if title.is_empty() {
            "Window".to_owned()
        } else {
            title
        };
        if let Ok(mut row) = self.app.world_mut().get_entity_mut(entity) {
            if row.get::<crate::window_os::KeptWindowState>().is_none() {
                row.insert(crate::window_os::KeptWindowState(baseline));
            }
            if row.get::<crate::window::WindowStatus>().is_none() {
                row.insert(crate::window::WindowStatus {
                    monitor,
                    fullscreen_monitor: opened.fullscreen_monitor,
                    fullscreen_monitor_name: opened.fullscreen_monitor_name.clone(),
                    ..Default::default()
                });
            }
            if row.get::<Name>().is_none() {
                row.insert(Name::new(title));
            }
            if row.get::<crate::window::WindowOcclusion>().is_none() {
                row.insert(crate::window::WindowOcclusion::default());
            }
            if row.get::<crate::WindowMinimized>().is_none() {
                row.insert(crate::WindowMinimized::default());
            }
            if row.get::<crate::WindowPresent>().is_none() {
                row.insert(crate::WindowPresent::default());
            }
            if row.get::<crate::RenderFramesSkipped>().is_none() {
                row.insert(crate::RenderFramesSkipped::default());
            }
        }
        if let Some(os) = opened.handle {
            if let Ok(mut row) = self.app.world_mut().get_entity_mut(entity)
                && row.get::<crate::cursor_grab::CursorGrabState>().is_none()
            {
                row.insert(crate::cursor_grab::CursorGrabState::for_backend(
                    crate::platform::cursor_grab_backend(&os),
                ));
            }
            self.app
                .world_mut()
                .resource_mut::<WindowHandles>()
                .insert(entity, os.clone());
            if let Err(error) = crate::alt_menu::install(&os) {
                tracing::warn!(
                    target: "regia_platform",
                    %error,
                    "bare-Alt menu suppression unavailable"
                );
            }
        }
        self.windows.insert(opened.id, entity);
        self.windows_created = self.windows_created.saturating_add(1);
        self.publish_stage_stats(None);
        self.adopt_initial_focus(entity, opened.focused);
        self.report_appearance(entity, opened.theme_dark);
    }

    /// Whether to service this wake and how long after the frame start to schedule the next.
    fn background_wake(&mut self, now: Instant) -> Option<(bool, Duration)> {
        if !self.background
            || self.reveal_pending
            || self.all_hidden()
            || self.surfaces_refused()
            || self.present_skip_active()
        {
            return None;
        }
        let period = self.background_service_period();
        let force = std::mem::take(&mut self.force_frame);
        let due = hidden_frame_due(force, now.saturating_duration_since(self.last_frame), period);
        Some((due, period))
    }

    fn background_service_period(&self) -> Duration {
        let throttle = self.loop_control().throttle_period();
        self.app
            .world()
            .get_resource::<FixedTime>()
            .map_or(throttle, |fixed| {
                fixed.step().clamp(Duration::from_millis(1), throttle)
            })
    }

    fn note_poll_cost(&mut self, cost: Duration) {
        let tick = self.background_service_period();
        self.background_hold.note(self.last_frame + cost, cost, tick);
    }

    fn begin_update(&mut self, now: Instant) -> regia_app::RunnerState {
        self.last_frame = now;
        self.dirty = false;
        let all_hidden = self.all_hidden();
        let skip_present = self.present_skip_active();
        let mut runner = regia_app::RunnerState::new(
            self.focused,
            all_hidden || skip_present,
            self.stalled,
            self.surfaces_refused(),
            self.loop_control().throttle_period().as_secs_f32() * 1000.0,
        );
        if skip_present {
            self.set_hidden(false);
            runner.surface_access = SurfaceAccess::Skip;
        } else if self.background && !self.reveal_pending {
            let period = self
                .loop_control()
                .throttle_period()
                .min(BACKGROUND_PRESENT_PERIOD);
            let due = self.background_hold.allows(now)
                && !all_hidden
                && self
                    .last_background_probe
                    .is_none_or(|last| now.saturating_duration_since(last) >= period);
            self.set_hidden(all_hidden);
            runner.surface_access = if due {
                self.last_background_probe = Some(now);
                SurfaceAccess::Poll
            } else {
                SurfaceAccess::Skip
            };
        }
        self.app.world_mut().insert_resource(runner);
        runner
    }

    /// Applies the cursor image changes this frame's `apply_window_changes` queued: creating an OS
    /// cursor needs the active event loop, which only the runner holds.
    fn apply_cursor_images(&mut self, event_loop: &ActiveEventLoop) {
        let world = self.app.world_mut();
        let Some(mut pending) = world.get_resource_mut::<crate::cursor_image::PendingCursorImages>() else {
            return;
        };
        if pending.0.is_empty() {
            return;
        }
        let queued = std::mem::take(&mut pending.0);
        // A window closed since the change was queued has nothing to set.
        let requests: Vec<_> = {
            let handles = world.resource::<WindowHandles>();
            queued
                .into_iter()
                .filter_map(|(entity, image)| handles.get(entity).cloned().map(|os| (os, image)))
                .collect()
        };
        let mut calls = world
            .get_resource::<crate::CursorCalls>()
            .copied()
            .unwrap_or_default();
        let mut backend = crate::cursor_image::WinitCursors { event_loop };
        crate::cursor_image::apply_cursor_images(requests, &mut self.cursor_images, &mut backend, &mut calls);
        if let Some(mut stored) = world.get_resource_mut::<crate::CursorCalls>() {
            *stored = calls;
        }
    }

    fn frame(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_arch = "wasm32")]
        self.drain_web_page_events();
        // An `AppExit` was seen: no further update; `about_to_wait` runs the clean exit.
        if self.exit.is_some() || self.tracker.state() != crate::LifecycleState::Running {
            return;
        }
        if let Some(slept) = self.sleep.poll() {
            tracing::info!(
                target: "regia_platform",
                "system woke after {:.1} s asleep: recreating surfaces and audio",
                slept.as_secs_f32()
            );
            self.app.world_mut().insert_resource(SystemSleepStats {
                sleeps: self.sleep.sleeps,
                total_slept: self.sleep.total_slept,
            });
            let events = crate::sleep::wake_events(&mut self.tracker, Some(slept));
            self.transition(events);
            if let Some(mut pacing) = self.app.world_mut().get_resource_mut::<regia_app::FramePacing>() {
                // The deadline chain is stale after a sleep; restart it.
                pacing.wait_for(None);
            }
        }
        // One queued lifecycle drill cycle per frame (`lifecycle.drill`): the surfaces drop and
        // come back through the same transitions an Android home press takes.
        let drill_events = match self.app.world_mut().get_resource_mut::<crate::LifecycleDrill>() {
            Some(mut drill) => crate::lifecycle_drill::next_drill_events(&mut self.tracker, &mut drill),
            None => Vec::new(),
        };
        self.transition(drill_events);
        self.poll_os_accessibility();
        let runner = self.begin_update(Instant::now());
        // A `Window` spawned on an earlier frame gets its OS window before this frame's
        // `PostUpdate`, which is what applies the component to that window.
        self.open_extra_windows(event_loop);
        self.poll_theme_feed();
        self.app.update();
        if runner.surface_access == SurfaceAccess::Poll {
            self.note_poll_cost(self.last_frame.elapsed());
        }
        self.apply_cursor_images(event_loop);
        #[cfg(target_os = "ios")]
        self.sync_mobile_screen();
        // Browser callbacks own cadence; never sleep or spin on the browser main thread.
        // A frozen native loop is paced by the event loop's wake-up time (`about_to_wait`).
        if !cfg!(target_arch = "wasm32")
            && !self.loop_control().is_frozen()
            && (runner.surface_access == SurfaceAccess::Normal
                || self.loop_control().mode() == LoopMode::Lazy)
        {
            let cost = self.last_frame.elapsed();
            if !self.pace_on_display(cost) {
                let slept = self.app.pace_frame();
                // The display pacer pushed this frame's row already; the cap's sleep is the rest
                // of its time (ADR-4913).
                if self.display_clock.is_some()
                    && let Some(mut trace) = self
                        .app
                        .world_mut()
                        .get_resource_mut::<crate::frame_pacing::FramePacingTrace>()
                {
                    trace.note_cap_wait(slept);
                }
            }
        }
        // A fast exit (ADR-8833) flushes and ends the process here once its frame has come; an
        // `AppExit` in `ExitMode::Fast` becomes one. While one waits, no clean exit starts.
        if !cfg!(target_arch = "wasm32") {
            crate::fast_exit::poll_fast_exit(&mut self.app);
            if crate::fast_exit::fast_exit_requested(self.app.world()) {
                self.set_hidden(true);
                return;
            }
        }
        if let Some(exit) = self.app.should_exit() {
            // The clean exit runs from the next `about_to_wait`, inside the loop, so the OS can
            // still destroy the windows it drops (ADR-10907). Never from here: this may be a
            // window's own redraw callback.
            self.exit = Some(exit);
            // UIKit does not deliver exiting after exit(); use its process-exit seam.
            #[cfg(target_os = "ios")]
            self.end_process_on_ios(event_loop);
            #[cfg(not(target_os = "ios"))]
            event_loop.set_control_flow(ControlFlow::Poll);
            #[cfg(not(target_os = "ios"))]
            return;
        }
        self.reveal_after_frame();
        // A stage request of this frame: the next stage replaces the app now, before any event
        // reaches the old world again (ADR-11184).
        if self.stages.is_some()
            && let Some(next) = regia_app::stage::take_request(self.app.world_mut())
        {
            self.change_stage(&next);
            return;
        }
        let every = self
            .app
            .world()
            .get_resource::<RunnerSettings>()
            .and_then(|s| s.simulate_suspend_every);
        let frame = self.app.world().resource::<Time>().frame_count();
        if let Some(n) = every.filter(|n| *n > 0 && frame.is_multiple_of(*n)) {
            tracing::info!(target: "regia_platform", "simulated suspend/resume at frame {frame} (every {n})");
            let suspended = self.tracker.suspended();
            self.transition(suspended);
            let resumed = self.tracker.resumed();
            self.transition(resumed);
        }
    }

    /// Runs the clean exit through the surface step, drops the OS windows, and starts the exit
    /// drain (ADR-10907, ADR-16433). The GPU teardown waits in [`Self::gpu_exit`] until the drain
    /// ends, so this thread can pump `WM_DESTROY` before it blocks in the resource drop.
    fn start_exit_drain(&mut self) {
        let events = self.tracker.exiting();
        if !events.is_empty() {
            self.gpu_exit = Some(crate::exit::release_os_windows(&mut self.app, &events));
        }
        let windows: Vec<WindowId> = self.windows.keys().copied().collect();
        tracing::info!(
            target: "regia_platform",
            "regia exit: waiting for the OS to destroy {} window(s), at most {EXIT_DRAIN_TURNS} loop turns",
            windows.len()
        );
        self.exit_drain = Some(ExitDrain::new(windows, EXIT_DRAIN_TURNS));
    }

    /// One `about_to_wait` while exiting: starts the drain on the first, ends the loop once the
    /// windows are destroyed or the turns are spent (ADR-10907).
    fn exit_turn(&mut self, event_loop: &ActiveEventLoop) {
        if self.exit_drain.is_none() {
            self.start_exit_drain();
        }
        if self.exit_drain.as_mut().is_none_or(ExitDrain::turn) {
            if let Some(drain) = &self.exit_drain {
                tracing::info!(
                    target: "regia_platform",
                    "regia exit: event loop ends ({} window(s) not reported destroyed)",
                    drain.pending()
                );
            }
            // The windows are destroyed, or the drain gave up. The GPU drop can block; it no
            // longer shares the thread with a live window (ADR-16433).
            self.finish_gpu_exit();
            event_loop.exit();
        } else {
            event_loop.set_control_flow(ControlFlow::Poll);
        }
    }

    fn finish_gpu_exit(&mut self) {
        if let Some(resume) = self.gpu_exit.take() {
            crate::exit::finish_clean_exit(&mut self.app, resume);
        }
    }

    /// The renderer reports that the OS refuses every surface as occluded ([`OccludedAcquires`]).
    fn surfaces_refused(&self) -> bool {
        self.app
            .world()
            .get_resource::<OccludedAcquires>()
            .is_some_and(|o| o.hides())
    }

    fn all_hidden(&self) -> bool {
        !self.windows.is_empty()
            && self.windows.keys().all(|id| {
                self.hidden.get(id).copied().unwrap_or(false)
                    || self.zero_sized.get(id).copied().unwrap_or(false)
            })
    }

    /// Every OS window is occluded, minimized, or holding a failed acquire (ADR-16437).
    ///
    /// Reads the reports, not [`crate::WindowPresent::skip`], which the render system sets a frame
    /// later. An empty window map is not a skip: the loop has nothing to pace yet. A pending
    /// resume clears the hold immediately so the resuming frame can acquire and reconfigure.
    fn every_window_skips_present(&self) -> bool {
        if self.windows.is_empty() {
            return false;
        }
        let world = self.app.world();
        self.windows.values().all(|entity| {
            let occluded = world
                .get::<crate::window::WindowOcclusion>(*entity)
                .is_some_and(|state| state.occluded);
            let minimized = world
                .get::<crate::WindowMinimized>(*entity)
                .is_some_and(|state| state.minimized);
            let held = world
                .get::<crate::WindowPresent>(*entity)
                .is_some_and(|present| present.acquire_held() && !present.resume_requested());
            occluded || minimized || held
        })
    }

    /// True when present-skip pacing owns the loop: every window skips present, and a deferred
    /// startup reveal is not still waiting for its first image (unless every window's acquire
    /// already returned occluded).
    fn present_skip_active(&self) -> bool {
        if !self.every_window_skips_present() {
            return false;
        }
        if !self.reveal_pending {
            return true;
        }
        let world = self.app.world();
        self.windows.values().all(|entity| {
            world
                .get::<crate::WindowPresent>(*entity)
                .is_some_and(|present| present.acquire_held() && !present.resume_requested())
        })
    }

    /// Any OS window is fullscreen.
    fn any_fullscreen(&self) -> bool {
        self.app
            .world()
            .resource::<WindowHandles>()
            .iter()
            .any(|(_, w)| w.fullscreen().is_some())
    }

    fn set_hidden(&mut self, hidden: bool) {
        // The fast exit hid the windows: nothing is presented again (a Wayland surface that
        // got a null buffer must not get a new one).
        // A deliberately hidden startup window must still render its first image; suppressing
        // presents on an initial occlusion event would leave its reveal waiting forever.
        let hidden =
            (hidden && !self.reveal_pending) || crate::fast_exit::fast_exit_requested(self.app.world());
        let mut flag = self.app.world_mut().resource_mut::<SurfacesHidden>();
        if flag.0 != hidden {
            flag.0 = hidden;
            self.log_visibility(format_args!("surfaces hidden: {hidden}"));
        }
    }

    /// Log a visibility transition at most once per [`VISIBILITY_LOG_EVERY`]; a compositor that flaps
    /// the state must not turn into thousands of log events a minute.
    fn log_visibility(&mut self, line: std::fmt::Arguments<'_>) {
        let now = Instant::now();
        if self
            .last_visibility_log
            .is_some_and(|last| now.duration_since(last) < VISIBILITY_LOG_EVERY)
        {
            self.suppressed_visibility_logs += 1;
            return;
        }
        let suppressed = std::mem::take(&mut self.suppressed_visibility_logs);
        self.last_visibility_log = Some(now);
        if suppressed > 0 {
            tracing::debug!(target: "regia_platform", "{line} ({suppressed} similar lines suppressed)");
        } else {
            tracing::debug!(target: "regia_platform", "{line}");
        }
    }

    fn request_redraws(&self) {
        for os in self
            .app
            .world()
            .resource::<WindowHandles>()
            .iter()
            .map(|(_, w)| w)
        {
            os.request_redraw();
        }
    }

    /// `about_to_wait` for the frozen, bench and lazy loops ([`LoopControl`]).
    fn run_non_continuous(
        &mut self,
        event_loop: &ActiveEventLoop,
        control: &LoopControl,
        throttle: Duration,
    ) {
        if control.is_frozen() {
            // Frozen: game time is paused; keep the window and the agent protocol alive at the
            // throttled rate.
            if std::mem::take(&mut self.force_frame) || self.last_frame.elapsed() >= throttle {
                self.frame(event_loop);
            }
            event_loop.set_control_flow(control_flow_until(self.last_frame + throttle));
            return;
        }
        match control.mode() {
            LoopMode::Bench => {
                // Flat out: no redraw round trip, no sleeping.
                self.force_frame = false;
                self.frame(event_loop);
                event_loop.set_control_flow(ControlFlow::Poll);
            }
            _ => {
                // Lazy: a frame on input / window events or a request, else the idle tick.
                let requested = self
                    .app
                    .world_mut()
                    .get_resource_mut::<LoopControl>()
                    .is_some_and(|mut c| c.take_redraw_request());
                if self.dirty
                    || requested
                    || std::mem::take(&mut self.force_frame)
                    || self.last_frame.elapsed() >= throttle
                {
                    self.frame(event_loop);
                }
                event_loop.set_control_flow(control_flow_until(self.last_frame + throttle));
            }
        }
    }

    fn write<M: Message>(&mut self, message: M) {
        self.app.world_mut().write_message(message);
    }

    /// Puts the OS accessibility settings into the world ([`crate::OsAccessibility`], ADR-16831):
    /// on desktop what the watcher last read, on Android what the activity says now (window
    /// creation, every resume, every configuration change). A stage's fresh world gets them again.
    fn report_os_accessibility(&mut self) {
        #[cfg(target_os = "android")]
        {
            self.os_accessibility = crate::platform::os_accessibility_settings();
        }
        crate::report_os_accessibility(self.app.world_mut(), self.os_accessibility);
    }

    /// Follows the OS accessibility settings from the first window on. A change asks for a redraw,
    /// so a lazy or throttled loop runs a frame for it.
    fn watch_os_accessibility(&mut self, os_window: &Arc<winit::window::Window>) {
        if self.accessibility_watcher.is_some() {
            return;
        }
        let window = Arc::downgrade(os_window);
        self.accessibility_watcher = Some(crate::OsAccessibilityWatcher::attach(
            os_window,
            Arc::new(move || {
                if let Some(window) = window.upgrade() {
                    window.request_redraw();
                }
            }),
        ));
    }

    /// Takes a change from the watcher before the frame's update, so the frame shows it.
    fn poll_os_accessibility(&mut self) {
        if let Some(settings) = self.accessibility_watcher.as_mut().and_then(|w| w.poll()) {
            self.os_accessibility = settings;
            crate::report_os_accessibility(self.app.world_mut(), settings);
        }
    }

    /// Re-reads OS settings that may change without a window event (Android night mode, font size,
    /// display size; Linux portal appearance): after every resume, and when the primary window
    /// gains focus.
    fn reread_os_settings(&mut self) {
        self.poll_theme_feed();
        if let Some(window) = self.primary {
            self.report_appearance(window, self.platform_dark_appearance());
        }
        self.report_os_accessibility();
        self.report_display_scale();
    }

    /// Re-reads the OS display density ([`Self::display_scale`]) and applies it to the primary
    /// window when it moved (ADR-5379). winit 0.30.13 on Android takes the scale from the native
    /// configuration it copied at the last `ConfigChanged`, which Settings > Display size and
    /// `wm density` leave at the old density, so its `ScaleFactorChanged` never carries the change.
    fn report_display_scale(&mut self) {
        let Some(window) = self.primary else {
            return;
        };
        let Some(scale) = (self.display_scale)() else {
            return;
        };
        if let Some(current) = self.app.world().get::<Window>(window).map(|w| w.scale_factor)
            && (current - scale).abs() > 1e-6
        {
            tracing::info!(target: "regia_platform", "OS display scale {scale:.3} (was {current:.3})");
            self.set_scale_factor(window, scale);
        }
    }

    /// Stores `scale_factor` on `window` and writes [`WindowScaleFactorChanged`].
    fn set_scale_factor(&mut self, window: Entity, scale_factor: f64) {
        if let Some(mut w) = self.app.world_mut().get_mut::<Window>(window) {
            w.scale_factor = scale_factor;
        }
        self.write(WindowScaleFactorChanged { window, scale_factor });
    }

    /// winit's `ScaleFactorChanged`: on Android every configuration change, carrying a scale that
    /// may be stale, so the live OS density wins when there is one (ADR-5379).
    fn scale_factor_changed(&mut self, window: Entity, winit_scale: f64) {
        let scale = (self.display_scale)()
            .filter(|_| self.primary == Some(window))
            .unwrap_or(winit_scale);
        self.set_scale_factor(window, scale);
        // winit's Android backend reports every configuration change (the manifest keeps
        // `uiMode` changes in-process) as a scale-factor change: re-read the night mode.
        self.report_appearance(window, self.platform_dark_appearance());
        self.report_os_accessibility();
    }

    /// A new window's focus as the OS reports it at creation (`Window::has_focus`): a focused
    /// window counts as a focus gain now, instead of waiting for an OS focus event that may never
    /// come. An unfocused one changes nothing (the runner starts unfocused).
    fn adopt_initial_focus(&mut self, window: Entity, os_focused: bool) {
        if os_focused && !(self.primary == Some(window) && self.focused) {
            self.focus_changed(window, true);
        }
    }

    /// `WindowEvent::Moved`: counts the move on the window's [`crate::window::WindowStatus`].
    fn window_moved(&mut self, window: Entity) {
        if let Some(mut status) = self
            .app
            .world_mut()
            .get_mut::<crate::window::WindowStatus>(window)
        {
            status.moves = status.moves.saturating_add(1);
        }
    }

    /// `WindowEvent::Occluded`: when the report changed, stores it on the window's
    /// [`crate::window::WindowOcclusion`] and writes [`WindowOccluded`].
    ///
    /// A window with no report yet counts as not occluded, so the first `Occluded(false)` writes
    /// nothing. A window created already occluded holds its acquire without an `Occluded(true)`
    /// event, so `Occluded(false)` still requests a resume when an acquire hold is active. The
    /// report does not enter the hidden-rate map: a stalled redraw (Wayland frame callback) and a
    /// zero-sized window still throttle, and a reported occlusion skips present at the frame cap
    /// instead (ADR-16437).
    fn window_occluded(&mut self, _id: WindowId, window: Entity, occluded: bool) {
        let was = self
            .app
            .world()
            .get::<crate::window::WindowOcclusion>(window)
            .is_some_and(|state| state.occluded);
        if !occluded {
            let held = self
                .app
                .world()
                .get::<crate::WindowPresent>(window)
                .is_some_and(|present| present.acquire_held());
            if was || held {
                if let Some(mut present) = self.app.world_mut().get_mut::<crate::WindowPresent>(window) {
                    present.request_resume();
                }
                self.force_frame = true;
            }
        }
        if was == occluded {
            return;
        }
        if let Some(mut state) = self
            .app
            .world_mut()
            .get_mut::<crate::window::WindowOcclusion>(window)
        {
            state.occluded = occluded;
        }
        self.write(WindowOccluded { window, occluded });
    }

    /// `WindowEvent::Focused`.
    fn focus_changed(&mut self, window: Entity, focused: bool) {
        if self.primary == Some(window) {
            self.focused = focused;
        }
        let background = {
            let mut focus = self.app.world_mut().resource_mut::<FocusedWindow>();
            focus.update(window, focused);
            focus.0.is_none()
        };
        self.set_background(background);
        if focused {
            // A window created already occluded may receive focus on unlock without an
            // `Occluded(false)` transition; release an acquire hold when not explicitly hidden.
            let should_resume = {
                let world = self.app.world();
                let occluded = world
                    .get::<crate::window::WindowOcclusion>(window)
                    .is_some_and(|state| state.occluded);
                let minimized = world
                    .get::<crate::WindowMinimized>(window)
                    .is_some_and(|state| state.minimized);
                let held = world
                    .get::<crate::WindowPresent>(window)
                    .is_some_and(|present| present.acquire_held());
                held && !occluded && !minimized
            };
            if should_resume {
                if let Some(mut present) = self.app.world_mut().get_mut::<crate::WindowPresent>(window) {
                    present.request_resume();
                }
                self.force_frame = true;
            }
        }
        self.write(WindowFocused { window, focused });
        if focused && self.primary == Some(window) {
            self.reread_os_settings();
        }
    }

    fn forget_window_focus(&mut self, window: Entity) {
        if let Some(mut focus) = self.app.world_mut().get_resource_mut::<FocusedWindow>()
            && focus.0 == Some(window)
        {
            focus.window_destroyed(window);
            self.set_background(true);
        }
    }

    fn set_background(&mut self, background: bool) {
        if crate::platform::PACE_BACKGROUND_WINDOWS && self.background != background {
            self.background = background;
            self.last_background_probe = None;
            self.background_hold = BackgroundHold::default();
            self.redraw_wanted_since = None;
            self.stalled = false;
            self.force_frame = true;
            self.set_hidden(self.all_hidden());
        }
    }

    /// Writes [`SystemThemeChanged`] when the OS appearance is known and differs from the last
    /// report (window creation, every resume, winit's `ThemeChanged`, live Linux portal signals).
    fn report_appearance(&mut self, window: Entity, dark: Option<bool>) {
        if let Some(dark) = dark
            && self.last_dark != Some(dark)
        {
            self.last_dark = Some(dark);
            self.write(SystemThemeChanged { window, dark });
        }
    }

    /// Current OS dark appearance from the native theme feed (when active on this platform) or the
    /// platform seam (`Android` `Configuration.uiMode`, or Linux one-shot portal query).
    fn platform_dark_appearance(&self) -> Option<bool> {
        if self.theme_feed.handles_platform() {
            self.theme_feed.current_dark()
        } else {
            crate::platform::system_dark_appearance()
        }
    }

    /// Writes the current OS scheme into a world that has not heard it.
    ///
    /// The dedup bit is cleared first. A pending portal update is then drained once. Clearing
    /// the bit after that drain writes the same update a second time.
    fn reemit_os_theme_after_stage(&mut self, entity: Entity) {
        self.last_dark = None;
        self.poll_theme_feed();
        let dark = self
            .app
            .world()
            .resource::<WindowHandles>()
            .get(entity)
            .and_then(|os| os.theme())
            .map(|theme| theme == winit::window::Theme::Dark)
            .or_else(|| self.platform_dark_appearance());
        self.report_appearance(entity, dark);
    }

    /// Drains live color-scheme updates from [`Self::theme_feed`] and writes [`SystemThemeChanged`]
    /// for the primary window when the preference changes. Returns `true` if a message was written.
    fn poll_theme_feed(&mut self) -> bool {
        let changes = self.theme_feed.drain_dark_changes();
        if changes.is_empty() {
            return false;
        }
        let Some(window) = self.primary else {
            return false;
        };
        let mut emitted = false;
        for dark in changes {
            match dark {
                Some(dark) => {
                    if self.last_dark != Some(dark) {
                        self.last_dark = Some(dark);
                        self.write(SystemThemeChanged { window, dark });
                        emitted = true;
                    }
                }
                None => {
                    // Portal switched to "no preference": clear dedup state without emitting
                    // a synthetic preference so a host or user override stays intact.
                    self.last_dark = None;
                }
            }
        }
        emitted
    }

    /// Writes a raw input message unless the loop ignores input ([`LoopMode::Bench`]).
    fn write_input<M: Message>(&mut self, message: M) {
        let _ = self.write_input_with_id(message);
    }

    /// [`Self::write_input`] returning the written message's id (`None` when input is not
    /// accepted), for a follow-up message that must name its event (`TouchForce`).
    fn write_input_with_id<M: Message>(
        &mut self,
        message: M,
    ) -> Option<regia_app::prelude::bevy_ecs::message::MessageId<M>> {
        if self.loop_control().accepts_input() {
            self.app.world_mut().write_message(message)
        } else {
            None
        }
    }

    fn loop_control(&self) -> LoopControl {
        self.app
            .world()
            .get_resource::<LoopControl>()
            .cloned()
            .unwrap_or_default()
    }

    /// Shows a primary window created hidden once a frame ends with a [`crate::WindowReveal`] that
    /// allows it (ADR-11184): that frame has rendered and presented into it.
    fn reveal_after_frame(&mut self) {
        if !self.reveal_pending {
            return;
        }
        let reveal = self
            .app
            .world()
            .get_resource::<crate::WindowReveal>()
            .copied()
            .unwrap_or_default();
        if !reveal.shows_after_frame() {
            return;
        }
        if !self
            .app
            .world()
            .get_resource::<crate::PrimaryWindowPresented>()
            .is_some_and(|presented| presented.is_presented())
        {
            return;
        }
        self.reveal_pending = false;
        if let Some(os) = self
            .primary
            .and_then(|e| self.app.world().resource::<WindowHandles>().get(e).cloned())
        {
            os.set_visible(true);
            tracing::info!(target: "regia_platform", "window shown after its first frame ({reveal:?})");
        }
    }

    /// Writes [`crate::stages::StageRunnerStats`] into the current world (a stage app only), with
    /// `change`'s numbers when a stage change just ran.
    fn publish_stage_stats(&mut self, change: Option<&regia_app::stage::StageChangeReport>) {
        if self.stages.is_none() {
            return;
        }
        let window_id = self.primary.and_then(|e| {
            self.app
                .world()
                .resource::<WindowHandles>()
                .get(e)
                .map(|w| u64::from(w.id()))
        });
        let windows_created = self.windows_created;
        let world = self.app.world_mut();
        let mut stats = world.get_resource_or_init::<crate::stages::StageRunnerStats>();
        stats.windows_created = windows_created;
        stats.window_id = window_id;
        if let Some(change) = change {
            stats.changes = change.changes;
            stats.last_teardown_ms = change.teardown.as_secs_f64() * 1e3;
            stats.last_build_ms = change.build.as_secs_f64() * 1e3;
            stats.last_entities_dropped = change.entities_dropped;
            stats.last_carried = change.carried.iter().map(|n| (*n).to_owned()).collect();
        }
    }

    /// Replaces the app with the stage `next` inside this event loop (ADR-11184; the order is
    /// [`regia_app::stage::change_stage`]'s). The primary OS window, its surface and everything
    /// else the old world's [`regia_app::stage::StageCarry`] names go to the new world; the window
    /// gets a new entity there. The boot's `Started` + `Resumed` are replayed on the new world and
    /// its first frame runs at once.
    fn change_stage(&mut self, next: &str) {
        let Some(mut driver) = self.stages.take() else {
            return;
        };
        let world = self.app.world();
        let settings = world
            .get_resource::<crate::CleanExitSettings>()
            .cloned()
            .unwrap_or_default();
        let old_primary = self.primary;
        let window = old_primary.and_then(|e| world.get::<Window>(e).cloned());
        let applied = old_primary
            .and_then(|e| world.get::<crate::window_os::KeptWindowState>(e))
            .map(|state| state.0.clone());
        let status = old_primary.and_then(|e| world.get::<crate::window::WindowStatus>(e).cloned());
        let occlusion = old_primary
            .and_then(|e| world.get::<crate::window::WindowOcclusion>(e).copied())
            .unwrap_or_default();
        let minimized = old_primary
            .and_then(|e| world.get::<crate::WindowMinimized>(e).copied())
            .unwrap_or_default();
        let present = old_primary
            .and_then(|e| world.get::<crate::WindowPresent>(e).copied())
            .unwrap_or_default();
        let skipped = old_primary
            .and_then(|e| world.get::<crate::RenderFramesSkipped>(e).copied())
            .unwrap_or_default();
        let mut new_primary = None;
        let mut drop_world = |world: World| crate::stages::drop_stage_world(world, &settings);
        let mut prepare = |world: &mut World| {
            let mut remap = regia_app::stage::StageRemap::default();
            if let (Some(old), Some(window)) = (old_primary, window.clone()) {
                let entity = world
                    .spawn((
                        crate::window_os::KeptWindowState(applied.clone().unwrap_or_else(|| window.clone())),
                        window,
                        PrimaryWindow,
                        Name::new("Primary Window"),
                        status.clone().unwrap_or_default(),
                        occlusion,
                        minimized,
                        present,
                        skipped,
                        crate::stages::KeptWindow,
                    ))
                    .id();
                remap.insert(old, entity);
                new_primary = Some(entity);
            }
            remap
        };
        let mut build = |name: &str, app: &mut App| driver.build(name, app);
        let drop_hook: regia_app::stage::DropWorld<'_> = &mut drop_world;
        let prepare_hook: regia_app::stage::PrepareWorld<'_> = &mut prepare;
        let report = regia_app::stage::change_stage(
            &mut self.app,
            next,
            &mut build,
            regia_app::stage::StageHooks {
                drop_world: Some(drop_hook),
                prepare: Some(prepare_hook),
            },
        );
        self.stages = Some(driver);
        // Only the primary window lives on; any other closed with the old stage.
        let kept: Option<WindowId> = self
            .windows
            .iter()
            .find(|(_, e)| Some(**e) == old_primary)
            .map(|(id, _)| *id);
        self.windows.retain(|id, _| Some(*id) == kept);
        self.hidden.retain(|id, _| Some(*id) == kept);
        self.zero_sized.retain(|id, _| Some(*id) == kept);
        if let (Some(id), Some(entity)) = (kept, new_primary) {
            self.windows.insert(id, entity);
        }
        self.primary = new_primary;
        if let Some(entity) = new_primary {
            self.app
                .world_mut()
                .resource_mut::<FocusedWindow>()
                .update(entity, self.focused);
        }
        self.publish_stage_stats(Some(&report));
        // The new world boots as a launch does; its renderer finds the carried device and surface
        // (the old stage's last frame, its loading screen, is still on screen).
        apply_transition(&mut self.app, crate::LifecycleEvent::Started);
        apply_transition(&mut self.app, crate::LifecycleEvent::Resumed);
        if let Some(entity) = new_primary {
            self.reemit_os_theme_after_stage(entity);
        }
        self.report_os_accessibility();
        let hidden = self.all_hidden() || self.stalled;
        self.set_hidden(hidden);
        self.force_frame = true;
        self.redraw_wanted_since = None;
    }
}

fn button(state: ElementState) -> ButtonState {
    match state {
        ElementState::Pressed => ButtonState::Pressed,
        ElementState::Released => ButtonState::Released,
    }
}

fn mouse_button(b: winit::event::MouseButton) -> MouseButton {
    match b {
        winit::event::MouseButton::Left => MouseButton::Left,
        winit::event::MouseButton::Right => MouseButton::Right,
        winit::event::MouseButton::Middle => MouseButton::Middle,
        winit::event::MouseButton::Back => MouseButton::Back,
        winit::event::MouseButton::Forward => MouseButton::Forward,
        winit::event::MouseButton::Other(n) => MouseButton::Other(n),
    }
}

fn physical_key_name(key: winit::keyboard::PhysicalKey) -> String {
    match key {
        winit::keyboard::PhysicalKey::Code(code) => format!("{code:?}"),
        winit::keyboard::PhysicalKey::Unidentified(native) => format!("Unidentified({native:?})"),
    }
}

/// The numeric OS code of a key winit has no [`winit::keyboard::KeyCode`] for; `None` for a named
/// key. The text in [`KeyboardInput::physical_key`] is winit's `Debug` output (hexadecimal for
/// Android), so consumers that need the number read this instead of parsing the text.
fn native_key_code(key: winit::keyboard::PhysicalKey) -> Option<NativeKeyCode> {
    use winit::keyboard::{NativeKeyCode as Winit, PhysicalKey};
    let PhysicalKey::Unidentified(native) = key else {
        return None;
    };
    Some(match native {
        Winit::Android(code) => NativeKeyCode::Android(code),
        Winit::MacOS(code) => NativeKeyCode::MacOs(code),
        Winit::Windows(code) => NativeKeyCode::Windows(code),
        Winit::Xkb(code) => NativeKeyCode::Xkb(code),
        Winit::Unidentified => NativeKeyCode::Unidentified,
    })
}

/// The physical key's name, except that a key winit cannot identify whose logical key is
/// `BrowserBack` (Android's Back, `Unidentified(Android(0x0004))`) is named `BrowserBack`, so a
/// binding or a capture's cancel list can name it (ADR-4932).
fn physical_key_name_for(physical: winit::keyboard::PhysicalKey, logical: &winit::keyboard::Key) -> String {
    if matches!(physical, winit::keyboard::PhysicalKey::Unidentified(_))
        && *logical == winit::keyboard::Key::Named(winit::keyboard::NamedKey::BrowserBack)
    {
        return "BrowserBack".to_owned();
    }
    physical_key_name(physical)
}

/// A touch's pressure, `0..=1`, from winit's force (spec 140 § 6.1): `Calibrated` is divided by
/// its maximum, `Normalized` is taken as is; `None` (no force hardware) and a non-finite value give
/// no pressure, so the touch keeps 1.0.
pub(crate) fn touch_pressure(force: Option<winit::event::Force>) -> Option<f32> {
    let pressure = force?.normalized();
    pressure.is_finite().then(|| pressure.clamp(0.0, 1.0) as f32)
}

/// A key's logical name for [`KeyboardInput::logical_key`]. The iOS soft keyboard's Return and Tab
/// arrive as `Character("\n")` / `Character("\t")` (winit sends `insertText:` one character at a
/// time), which text fields would drop as control characters: they become `Enter` and `Tab`, the
/// names a hardware key has (spec 140 § 6.2).
pub(crate) fn logical_key_name(key: &winit::keyboard::Key) -> String {
    match key {
        winit::keyboard::Key::Character(text) if matches!(text.as_str(), "\n" | "\r" | "\r\n") => {
            "Enter".to_owned()
        }
        winit::keyboard::Key::Character(text) if text.as_str() == "\t" => "Tab".to_owned(),
        winit::keyboard::Key::Character(text) => text.to_string(),
        winit::keyboard::Key::Named(named) => format!("{named:?}"),
        winit::keyboard::Key::Unidentified(native) => format!("Unidentified({native:?})"),
        winit::keyboard::Key::Dead(c) => format!("Dead({c:?})"),
    }
}

impl WinitRunner {
    /// iOS only: runs the clean exit (`exiting`) and ends the process with the app's code, as
    /// `run_with` would after `run_app` returned (ADR-10753). `finish_exit` returns when no GPU
    /// worker was stuck; UIKit would then keep delivering events (a `resignKeyWindow` focus event)
    /// to a torn-down world, so the process ends here.
    #[cfg(target_os = "ios")]
    fn end_process_on_ios(&mut self, event_loop: &ActiveEventLoop) -> ! {
        let code = match &self.exit {
            Some(AppExit::Error(code)) => i32::from(code.get()),
            _ => 0,
        };
        ApplicationHandler::exiting(self, event_loop);
        crate::deliberate_exit::finish_exit(code, regia_core::log::flush_installed);
        regia_core::log::flush_installed();
        crate::deliberate_exit::flush_stdio();
        crate::platform::exit_immediately(code)
    }
}

impl ApplicationHandler for WinitRunner {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if self.exit_drain.is_some() {
            return;
        }
        if self.tracker.state() == crate::LifecycleState::Running
            && let Some(watch) = self.app.world().get_resource::<crate::lifeline::Lifeline>()
        {
            watch.handle().heartbeat();
            watch.handle().set_paused(false);
            self.force_frame |= watch.handle().wants_quit();
        }
        if let Some(waited) = event_wait_duration(cause, Instant::now()) {
            self.app.record_event_wait(waited);
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.exit.is_some() {
            return;
        }
        if let Some(watch) = self.app.world().get_resource::<crate::lifeline::Lifeline>() {
            watch.handle().heartbeat();
            watch.handle().set_paused(false);
        }
        if self.primary.is_none() && !self.create_primary_window(event_loop) {
            self.exit = Some(AppExit::Error(std::num::NonZeroU8::MIN));
            event_loop.exit();
            return;
        }
        // Windows spawned before the loop (and any that appeared while suspended) need an OS id
        // before the first frame's `PostUpdate`.
        self.open_extra_windows(event_loop);
        self.start_display_clock();
        let events = self.tracker.resumed();
        self.transition(events);
        #[cfg(target_arch = "wasm32")]
        {
            self.drain_web_page_events();
            let step =
                crate::web_lifecycle::sync_initial_web_lifecycle(self.app.world_mut(), &mut self.tracker);
            self.transition(step.transitions);
        }
        // Android has no appearance, font size or display size event that winit reports: any of
        // them may have changed while paused.
        self.reread_os_settings();
        event_loop.set_control_flow(ControlFlow::Poll);
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        if self.exit_drain.is_some() {
            return;
        }
        if let Some(watch) = self.app.world().get_resource::<crate::lifeline::Lifeline>() {
            watch.handle().heartbeat();
            watch.handle().set_paused(false);
        }
        let events = self.tracker.suspended();
        self.transition(events);
        // Only the intentional OS sleep is exempt: a stuck surface-drop/autosave transition
        // above still gets a live hang report.
        if let Some(watch) = self.app.world().get_resource::<crate::lifeline::Lifeline>() {
            watch.handle().set_paused(true);
        }
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn memory_warning(&mut self, _event_loop: &ActiveEventLoop) {
        if self.exit_drain.is_some() {
            return;
        }
        let events = self.tracker.memory_warning();
        self.transition(events);
    }

    /// Every quit ends here (window close, `AppExit`, the OS ending the app): the clean exit
    /// runs the exit transitions between leaving fullscreen and dropping the device. After an
    /// `AppExit` it has already run inside the loop (ADR-10907) and this does nothing.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.accessibility_watcher = None;
        self.theme_feed.stop();
        // The in-loop exit paused before the GPU teardown. Finish it if the drain never did
        // (the loop is ending either way). A teardown that already finished took `gpu_exit`.
        self.finish_gpu_exit();
        let events = self.tracker.exiting();
        if events.is_empty() {
            return;
        }
        if cfg!(target_arch = "wasm32") {
            // Stop callbacks and apply lifecycle on the browser thread. Native watchdog/drop
            // workers and process exit have no browser equivalent.
            self.transition(events);
            self.windows.clear();
            #[cfg(target_arch = "wasm32")]
            {
                crate::platform::set_web_canvas(None);
                crate::platform::remove_web_page_listeners();
                if let Err(error) = crate::platform::notify_web_loop_stopped() {
                    tracing::warn!(target: "regia_platform", %error, "browser stop notification failed");
                }
            }
        } else {
            crate::exit::run_clean_exit_at_process_end(&mut self.app, &events);
        }
        // iOS: `run_app` never returns, and UIKit ends the process as soon as will-terminate
        // returns, so what `run_with` does after `run_app` (the log flush) happens here (spec 140
        // § 3.3, ADR-10925).
        #[cfg(target_os = "ios")]
        {
            regia_core::log::flush_installed();
            crate::deliberate_exit::flush_stdio();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(drain) = &mut self.exit_drain {
            if matches!(event, WindowEvent::Destroyed) {
                drain.destroyed(id);
            }
            return;
        }
        let Some(&window) = self.windows.get(&id) else {
            return;
        };
        // Stamp input as the OS hands it over (winit exposes no OS event time).
        let timestamp = InputTimestamp::now();
        if !matches!(event, WindowEvent::RedrawRequested) {
            self.dirty = true;
        }
        match event {
            WindowEvent::RedrawRequested => {
                tracing::trace!(target: "regia_platform", "redraw requested");
                self.redraw_wanted_since = None;
                if self.stalled {
                    self.stalled = false;
                    self.set_hidden(false);
                }
                if self.present_skip_active() || (self.background && !self.reveal_pending) {
                    // The timer owns background and present-skipped updates even if the OS floods redraws.
                    return;
                }
                let throttle = self.loop_control().throttle_period();
                if !redraw_runs_frame(self.surfaces_refused(), self.last_frame.elapsed(), throttle) {
                    // The OS refuses the surfaces as occluded: `about_to_wait` steps at the hidden rate.
                    return;
                }
                self.frame(event_loop)
            }
            WindowEvent::CloseRequested => self.write(WindowCloseRequested { window }),
            WindowEvent::Resized(size) => {
                if let Some(mut w) = self.app.world_mut().get_mut::<Window>(window) {
                    w.physical_size = (size.width, size.height);
                }
                self.zero_sized.insert(id, size.width == 0 || size.height == 0);
                self.write(WindowResized {
                    window,
                    width: size.width,
                    height: size.height,
                });
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.scale_factor_changed(window, scale_factor);
            }
            WindowEvent::Focused(focused) => self.focus_changed(window, focused),
            WindowEvent::Moved(_) => self.window_moved(window),
            WindowEvent::ThemeChanged(theme) => {
                self.report_appearance(window, Some(theme == winit::window::Theme::Dark));
            }
            WindowEvent::Occluded(occluded) => self.window_occluded(id, window, occluded),
            WindowEvent::DroppedFile(path) => self.write(FileDropped { window, path }),
            WindowEvent::Ime(ime) => match ime {
                Ime::Enabled => self.write_input(ImeEvent::Enabled(window)),
                Ime::Preedit(text, cursor) => {
                    self.write_input(ImeEvent::Preedit(window, text));
                    self.write_input(ImeEvent::PreeditCursor(window, cursor));
                }
                Ime::Commit(text) => self.write_input(ImeEvent::Commit(window, text)),
                Ime::Disabled => self.write_input(ImeEvent::Disabled(window)),
            },
            WindowEvent::KeyboardInput {
                event, is_synthetic, ..
            } => {
                if event.state == ElementState::Pressed
                    && event.logical_key
                        == winit::keyboard::Key::Named(winit::keyboard::NamedKey::BrowserBack)
                {
                    self.write(BackPressed);
                }
                let state = button(event.state);
                let input = self.write_input_with_id(KeyboardInput {
                    window,
                    physical_key: physical_key_name_for(event.physical_key, &event.logical_key),
                    logical_key: logical_key_name(&event.logical_key),
                    state,
                    repeat: event.repeat,
                    timestamp,
                });
                if let Some(code) = native_key_code(event.physical_key) {
                    self.write_input(NativeKeyInput {
                        window,
                        code,
                        state: button(event.state),
                        repeat: event.repeat,
                        timestamp,
                    });
                }
                if let Some(input) = input {
                    // A key the OS reports as already down (held across focus gain) is not a press.
                    if is_synthetic {
                        self.write_input(KeySynthetic { window, input });
                    }
                    if let Some(typed) =
                        TextTyped::from_key(window, event.text.as_deref(), state, is_synthetic)
                    {
                        self.write_input(typed);
                    }
                }
            }
            WindowEvent::MouseInput { state, button: b, .. } => self.write_input(MouseButtonInput {
                window,
                button: mouse_button(b),
                state: button(state),
                timestamp,
            }),
            WindowEvent::CursorMoved { position, .. } => self.write_input(CursorMoved {
                window,
                position: (position.x, position.y),
                timestamp,
            }),
            WindowEvent::MouseWheel { delta, .. } => self.write_input(match delta {
                MouseScrollDelta::LineDelta(x, y) => MouseWheel {
                    window,
                    delta: (x, y),
                    unit: WheelUnit::Line,
                    timestamp,
                },
                MouseScrollDelta::PixelDelta(p) => MouseWheel {
                    window,
                    delta: (p.x as f32, p.y as f32),
                    unit: WheelUnit::Pixel,
                    timestamp,
                },
            }),
            WindowEvent::Touch(touch) => {
                let input = self.write_input_with_id(TouchInput {
                    window,
                    id: touch.id,
                    phase: match touch.phase {
                        winit::event::TouchPhase::Started => TouchPhase::Started,
                        winit::event::TouchPhase::Moved => TouchPhase::Moved,
                        winit::event::TouchPhase::Ended => TouchPhase::Ended,
                        winit::event::TouchPhase::Cancelled => TouchPhase::Cancelled,
                    },
                    position: (touch.location.x, touch.location.y),
                    timestamp,
                });
                if let (Some(input), Some(pressure)) = (input, touch_pressure(touch.force)) {
                    self.write_input(crate::TouchForce {
                        window,
                        id: touch.id,
                        input,
                        pressure,
                    });
                }
            }
            WindowEvent::Destroyed => {
                self.windows.remove(&id);
                #[cfg(target_os = "ios")]
                self.mobile_screen.closed(id);
                if self.primary == Some(window) {
                    self.focused = false;
                }
                self.forget_window_focus(window);
                self.app
                    .world_mut()
                    .resource_mut::<WindowHandles>()
                    .remove(window);
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if self.exit_drain.is_some() {
            return;
        }
        if let DeviceEvent::MouseMotion { delta } = event {
            self.dirty = true;
            self.write_input(MouseMotion {
                delta,
                timestamp: InputTimestamp::now(),
            });
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        if self.exit_drain.is_some() {
            return;
        }
        if self.poll_theme_feed() {
            self.dirty = true;
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.exit.is_none() {
            self.about_to_wait_running(event_loop);
        }
        // Checked again: the frame this turn ran may have written `AppExit`. The clean exit runs
        // here, inside the loop, and its control flow wins over the one set above (ADR-10907).
        if self.exit.is_some() {
            self.exit_turn(event_loop);
        }
    }
}

impl WinitRunner {
    /// `about_to_wait` while the app runs: frame scheduling and the hidden/stall heuristics.
    fn about_to_wait_running(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_arch = "wasm32")]
        self.drain_web_page_events();
        if self.tracker.state() != crate::LifecycleState::Running {
            return;
        }
        let control = self.loop_control();
        let throttle = control.throttle_period();
        let continuous =
            !control.is_frozen() && matches!(control.mode(), LoopMode::Continuous | LoopMode::RunFrames(_));
        if !continuous {
            // These modes request no redraws; keep the stall detector from firing on that.
            self.stalled = false;
            self.redraw_wanted_since = None;
        }
        if continuous && let Some((due, period)) = self.background_wake(Instant::now()) {
            if due {
                self.frame(event_loop);
            }
            event_loop.set_control_flow(control_flow_until(self.last_frame + period));
            return;
        }
        if continuous && self.surfaces_refused() {
            // The OS refuses every surface as occluded (ADR-7335): nothing can present, whatever the
            // window events say, so the focused-window override below does not apply. Step at the
            // hidden rate; `SurfacesHidden` stays false so each step asks for a texture again, and the
            // first one granted ends this. No redraw requests: macOS answers them at once, which spins.
            self.set_hidden(false);
            self.redraw_wanted_since = None;
            let force = std::mem::take(&mut self.force_frame);
            if hidden_frame_due(force, self.last_frame.elapsed(), throttle) {
                self.frame(event_loop);
            }
            event_loop.set_control_flow(control_flow_until(self.last_frame + throttle));
            return;
        }
        let now = Instant::now();
        // A reported occlusion or minimize paces below, including when the OS also reports a zero
        // size. A stalled redraw (Wayland frame callback, ADR-8170) still throttles.
        let present_held = !self.stalled && self.present_skip_active();
        let hidden_now = !present_held && (self.all_hidden() || self.stalled);
        if hidden_now {
            self.hidden_since.get_or_insert(now);
        } else {
            self.hidden_since = None;
            self.forced_logged = false;
        }
        if hidden_now && must_present_anyway(self.focused, self.any_fullscreen(), self.hidden_since, now) {
            // The focused window has been "hidden" for seconds: the heuristic is wrong or stale. Present
            // (do not let the screen freeze under a running game), and keep asking for redraws so the
            // compositor's own callbacks take over again when they come back.
            if !self.forced_logged {
                self.forced_logged = true;
                tracing::warn!(
                    target: "regia_platform",
                    "focused/fullscreen window counted as hidden for {FOCUSED_HIDDEN_GRACE:?} (focused: {}, occluded: {}, stalled: {}); presenting anyway",
                    self.focused,
                    self.all_hidden(),
                    self.stalled
                );
            }
            self.set_hidden(false);
            let force = std::mem::take(&mut self.force_frame);
            if hidden_frame_due(force, self.last_frame.elapsed(), throttle) {
                self.frame(event_loop);
            }
            self.request_redraws();
            event_loop.set_control_flow(control_flow_until(hidden_poll_deadline(
                self.last_frame,
                Instant::now(),
                throttle,
            )));
            return;
        }
        if hidden_now {
            // Hidden: keep simulating at a low rate without presenting; keep asking for redraws so that
            // the first one after the window becomes visible ends the throttled mode.
            self.set_hidden(true);
            let force = std::mem::take(&mut self.force_frame);
            if hidden_frame_due(force, self.last_frame.elapsed(), throttle) {
                self.frame(event_loop);
            }
            self.request_redraws();
            event_loop.set_control_flow(control_flow_until(hidden_deadline(
                self.last_frame,
                Instant::now(),
                throttle,
            )));
            return;
        }
        self.set_hidden(false);
        if !continuous {
            self.run_non_continuous(event_loop, &control, throttle);
            // Lazy/frozen modes can intentionally wait indefinitely. Arm again at new_events,
            // before processing input or a frame; a hang inside run_non_continuous is watched.
            if (control.is_frozen() || control.mode() != LoopMode::Bench)
                && let Some(watch) = self.app.world().get_resource::<crate::lifeline::Lifeline>()
            {
                watch.handle().set_paused(true);
                event_loop.set_control_flow(ControlFlow::WaitUntil(lifeline_idle_deadline(
                    self.last_frame + throttle,
                    Instant::now(),
                )));
            }
            return;
        }
        if self.present_skip_active() {
            // A reported occlusion or minimize skips the redraw request macOS answers at once, and
            // steps at the frame cap (60 Hz when uncapped) so fixed steps keep their rate
            // (ADR-16437). A stalled redraw and a zero-sized window already returned through the
            // throttle above; `SurfacesHidden` stays false.
            self.set_hidden(false);
            self.redraw_wanted_since = None;
            let period = crate::WindowPresent::paced_present_period(
                self.app.world().resource::<FramePacing>().period(),
            );
            let force = std::mem::take(&mut self.force_frame);
            if hidden_frame_due(force, self.last_frame.elapsed(), period) {
                self.frame(event_loop);
            }
            event_loop.set_control_flow(control_flow_until(self.last_frame + period));
            return;
        }
        if std::mem::take(&mut self.force_frame) {
            self.frame(event_loop);
        }
        self.request_redraws();
        // Stamp after the forced frame: its own run time (a slow first frame after a resume) is
        // not a missing compositor callback.
        let now = Instant::now();
        let wanted_since = *self.redraw_wanted_since.get_or_insert(now);
        if redraw_stalled(Some(wanted_since), now, self.focused, self.no_hidden_throttle) {
            self.stalled = true;
            self.log_visibility(format_args!(
                "no redraw for {:?}; throttling until the window is visible",
                now.saturating_duration_since(wanted_since)
            ));
        }
        // Sleep until the redraw arrives (it wakes the loop) or the stall timeout passes; never spin.
        let after = if self.focused {
            FOCUSED_STALL_AFTER
        } else {
            STALL_AFTER
        };
        event_loop.set_control_flow(control_flow_until(
            wanted_since + after + Duration::from_millis(1),
        ));
    }
}

/// Which windowing backend winit picked (wayland, xlib, xcb, win32, ...), for logs: on Linux the same
/// binary runs on Wayland natively or on Xwayland, and bug reports need to say which.
fn display_backend(window: &winit::window::Window) -> &'static str {
    use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    match window.display_handle().map(|h| h.as_raw()) {
        Ok(RawDisplayHandle::Wayland(_)) => "wayland",
        Ok(RawDisplayHandle::Xlib(_)) => "x11 (xlib)",
        Ok(RawDisplayHandle::Xcb(_)) => "x11 (xcb)",
        Ok(RawDisplayHandle::Windows(_)) => "win32",
        Ok(RawDisplayHandle::Android(_)) => "android",
        Ok(_) => "other",
        Err(_) => "unknown",
    }
}

/// The runner installed by [`crate::PlatformPlugin`].
pub(crate) fn run(mut app: App) -> AppExit {
    // The event loop's thread runs every frame: on Windows it goes one step above normal so the
    // frame cap's wait and the frame itself keep their core (ADR-10795).
    crate::background::raise_frame_thread_priority();
    app.init_resource::<AppLifecycle>()
        .init_resource::<WindowHandles>();
    // `regia::run_stages` (ADR-11184): the stage function for every later stage.
    let stages = app.world_mut().remove_non_send::<crate::stages::StageDriver>();
    if stages.is_some() {
        // Each change frees a world's large blocks; fixed thresholds return them (ADR-11415).
        crate::stages::configure_stage_allocator();
    }
    let event_loop = match crate::platform::build_event_loop(app.world_mut()) {
        Ok(event_loop) => event_loop,
        Err(err) => {
            tracing::error!(target: "regia_platform", "cannot create the event loop: {err}");
            return AppExit::Error(std::num::NonZeroU8::MIN);
        }
    };
    let wake_proxy = event_loop.create_proxy();
    let theme_feed = crate::system_theme::SystemThemeFeed::start_native(Arc::new(move || {
        let _ = wake_proxy.send_event(());
    }));
    let runner = WinitRunner {
        // Desktop has no vsync tick source, so its software cap needs the request too.
        #[cfg(windows)]
        _timer_resolution: crate::platform::FrameTimerResolution::new(),
        app,
        sleep: crate::sleep::SleepDetector::default(),
        display_clock: None,
        tracker: LifecycleTracker::default(),
        windows: HashMap::new(),
        primary: None,
        hidden: HashMap::new(),
        zero_sized: HashMap::new(),
        exit: None,
        exit_drain: None,
        gpu_exit: None,
        force_frame: false,
        redraw_wanted_since: None,
        no_hidden_throttle: regia_core::brand::env_var_os("REGIA_NO_HIDDEN_THROTTLE")
            .is_some_and(|v| v != "0"),
        stalled: false,
        last_frame: Instant::now(),
        dirty: false,
        focused: false,
        background: false,
        last_background_probe: None,
        background_hold: BackgroundHold::default(),
        hidden_since: None,
        forced_logged: false,
        last_visibility_log: None,
        suppressed_visibility_logs: 0,
        last_dark: None,
        theme_feed,
        os_accessibility: Default::default(),
        accessibility_watcher: None,
        display_scale: os_display_scale,
        stages,
        windows_created: 0,
        reveal_pending: false,
        cursor_images: Default::default(),
        window_query: None,
        awaiting_windows: Vec::new(),
        #[cfg(target_os = "ios")]
        mobile_screen: crate::mobile_screen::MobileScreenSync::default(),
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut runner = runner;
        if let Err(err) = event_loop.run_app(&mut runner) {
            tracing::error!(target: "regia_platform", "event loop error: {err}");
            return AppExit::Error(std::num::NonZeroU8::MIN);
        }
        runner.exit.unwrap_or(AppExit::Success)
    }
    #[cfg(target_arch = "wasm32")]
    {
        use winit::platform::web::EventLoopExtWebSys;
        let mut runner = runner;
        // A tab opened in the background starts hidden; it resumes on its first visible signal.
        runner
            .app
            .world_mut()
            .insert_resource(crate::web_lifecycle::WebLifecycleCoordinator::new(
                crate::platform::web_page_hidden(),
            ));
        runner
            .app
            .add_message::<crate::web_lifecycle::WebLifecycleCommand>();
        if let Err(error) = crate::platform::install_web_page_listeners() {
            tracing::warn!(target: "regia_platform", %error, "browser page lifecycle listeners unavailable");
        }
        event_loop.spawn_app(runner);
        // The browser owns callbacks now; this is registration success, not a game exit status.
        AppExit::Success
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_lazy_loop_goes_without_the_vsync_thread() {
        assert!(!wants_display_clock(LoopMode::Lazy));
        for mode in [LoopMode::Continuous, LoopMode::Bench, LoopMode::RunFrames(3)] {
            assert!(wants_display_clock(mode), "{mode:?}");
        }
    }

    use super::*;
    use regia_app::LoopSettings;

    /// Spec 140 § 6.2: what winit's iOS `insertText:` sends, one character per key, reads as the
    /// names a text field acts on (Return and Tab included); everything else is unchanged.
    #[test]
    fn soft_keyboard_characters_get_key_names() {
        use winit::keyboard::{Key, NamedKey};
        let name = |k: Key| logical_key_name(&k);
        assert_eq!(name(Key::Character("\n".into())), "Enter");
        assert_eq!(name(Key::Character("\r".into())), "Enter");
        assert_eq!(name(Key::Character("\t".into())), "Tab");
        assert_eq!(name(Key::Character("é".into())), "é");
        assert_eq!(
            name(Key::Character("\u{200d}".into())),
            "\u{200d}",
            "a ZWJ stays text"
        );
        assert_eq!(
            name(Key::Named(NamedKey::Enter)),
            "Enter",
            "the hardware name agrees"
        );
        assert_eq!(name(Key::Named(NamedKey::Backspace)), "Backspace");
    }

    /// Spec 140 § 6.1: real pressure where the hardware reports a force, none otherwise.
    #[test]
    fn touch_pressure_comes_from_the_force() {
        use winit::event::Force;
        assert_eq!(
            touch_pressure(None),
            None,
            "no force hardware: the touch keeps 1.0"
        );
        let calibrated = Force::Calibrated {
            force: 1.5,
            max_possible_force: 6.0,
            altitude_angle: None,
        };
        assert_eq!(touch_pressure(Some(calibrated)), Some(0.25));
        assert_eq!(touch_pressure(Some(Force::Normalized(0.5))), Some(0.5));
        assert_eq!(touch_pressure(Some(Force::Normalized(2.0))), Some(1.0), "clamped");
        assert_eq!(
            touch_pressure(Some(Force::Normalized(-1.0))),
            Some(0.0),
            "clamped"
        );
        let zero_max = Force::Calibrated {
            force: 1.0,
            max_possible_force: 0.0,
            altitude_angle: None,
        };
        assert_eq!(touch_pressure(Some(zero_max)), None, "infinite: no pressure");
        assert_eq!(touch_pressure(Some(Force::Normalized(f64::NAN))), None);
    }

    /// Android gamepad buttons reach the game as unidentified keys; the numeric code travels
    /// unchanged while the text form is winit's hexadecimal `Debug` output.
    #[test]
    fn an_unidentified_key_carries_its_native_code_as_a_number() {
        use winit::keyboard::{KeyCode, NativeKeyCode as Winit, PhysicalKey};
        let button_a = PhysicalKey::Unidentified(Winit::Android(96));
        assert_eq!(native_key_code(button_a), Some(NativeKeyCode::Android(96)));
        assert_eq!(physical_key_name(button_a), "Unidentified(Android(0x0060))");
        let mode = PhysicalKey::Unidentified(Winit::Android(110));
        assert_eq!(native_key_code(mode), Some(NativeKeyCode::Android(110)));
        assert_eq!(
            native_key_code(PhysicalKey::Unidentified(Winit::Xkb(300))),
            Some(NativeKeyCode::Xkb(300))
        );
        assert_eq!(
            native_key_code(PhysicalKey::Unidentified(Winit::Windows(0x5b))),
            Some(NativeKeyCode::Windows(0x5b))
        );
        assert_eq!(
            native_key_code(PhysicalKey::Unidentified(Winit::MacOS(0x37))),
            Some(NativeKeyCode::MacOs(0x37))
        );
        assert_eq!(
            native_key_code(PhysicalKey::Unidentified(Winit::Unidentified)),
            Some(NativeKeyCode::Unidentified)
        );
        assert_eq!(
            native_key_code(PhysicalKey::Code(KeyCode::KeyW)),
            None,
            "named keys have no native code"
        );
    }

    /// ADR-4932: Android's Back has no winit key code and reaches the game as
    /// `Unidentified(Android(0x0004))`, so without this a rebind capture would bind it and no
    /// cancel list could name it.
    #[test]
    fn the_android_back_key_has_a_name_a_binding_can_use() {
        use winit::keyboard::{Key, KeyCode, NamedKey, NativeKeyCode, PhysicalKey};
        let back = PhysicalKey::Unidentified(NativeKeyCode::Android(4));
        assert_eq!(
            physical_key_name_for(back, &Key::Named(NamedKey::BrowserBack)),
            "BrowserBack"
        );
        // Every other key keeps its name.
        let menu = PhysicalKey::Unidentified(NativeKeyCode::Android(82));
        assert_eq!(
            physical_key_name_for(menu, &Key::Named(NamedKey::ContextMenu)),
            physical_key_name(menu)
        );
        assert_eq!(
            physical_key_name_for(PhysicalKey::Code(KeyCode::KeyW), &Key::Character("w".into())),
            "KeyW"
        );
        assert_eq!(
            physical_key_name_for(
                PhysicalKey::Code(KeyCode::BrowserBack),
                &Key::Named(NamedKey::BrowserBack)
            ),
            "BrowserBack"
        );
    }

    pub(super) fn runner() -> WinitRunner {
        let mut app = App::new();
        crate::events::register(&mut app);
        app.init_resource::<WindowHandles>()
            .init_resource::<SurfacesHidden>()
            .init_resource::<FocusedWindow>();
        WinitRunner {
            #[cfg(windows)]
            _timer_resolution: crate::platform::FrameTimerResolution::new(),
            sleep: crate::sleep::SleepDetector::default(),
            display_clock: None,
            app,
            tracker: LifecycleTracker::default(),
            windows: HashMap::new(),
            primary: None,
            hidden: HashMap::new(),
            zero_sized: HashMap::new(),
            exit: None,
            exit_drain: None,
            gpu_exit: None,
            force_frame: false,
            redraw_wanted_since: None,
            no_hidden_throttle: false,
            stalled: false,
            last_frame: Instant::now(),
            dirty: false,
            focused: false,
            background: false,
            last_background_probe: None,
            background_hold: BackgroundHold::default(),
            hidden_since: None,
            forced_logged: false,
            last_visibility_log: None,
            suppressed_visibility_logs: 0,
            last_dark: None,
            theme_feed: crate::system_theme::SystemThemeFeed::inactive(),
            os_accessibility: Default::default(),
            accessibility_watcher: None,
            display_scale: no_display_scale,
            stages: None,
            windows_created: 0,
            reveal_pending: false,
            cursor_images: Default::default(),
            window_query: None,
            awaiting_windows: Vec::new(),
            #[cfg(target_os = "ios")]
            mobile_screen: crate::mobile_screen::MobileScreenSync::default(),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    #[test]
    fn unfocused_acquire_cannot_delay_service_or_fixed_ticks() {
        #[derive(Resource, Default)]
        struct Counts {
            input: usize,
            network: usize,
            pending_packets: usize,
            fixed: usize,
        }

        let mut r = runner();
        let window = r.app.world_mut().spawn_empty().id();
        r.primary = Some(window);
        r.windows.insert(WindowId::from(1), window);
        r.focus_changed(window, true);
        r.focus_changed(window, false);
        assert!(!r.all_hidden());
        assert!(!r.stalled);
        assert!(!r.surfaces_refused());

        LoopSettings::default().fixed_hz(50.0).apply(r.app.world_mut());
        let tick = Duration::from_millis(20);
        let throttle = r.loop_control().throttle_period();
        r.app.insert_resource(TimeUpdateStrategy::ManualDuration(tick));
        r.app.init_resource::<Counts>();
        r.app.add_systems(
            PreUpdate,
            |mut input: MessageReader<MouseMotion>, mut c: ResMut<Counts>| {
                c.input += input.read().count();
            },
        );
        r.app.add_systems(Update, |mut c: ResMut<Counts>| {
            let arrived = std::mem::take(&mut c.pending_packets);
            c.network += arrived;
        });
        r.app
            .add_systems(FixedUpdate, |mut c: ResMut<Counts>| c.fixed += 1);

        // The compositor releases the first image at t=1s. A blocking acquire advances
        // the fake driver's clock to that time. A zero-timeout poll simply sees no image.
        #[derive(Resource, Default)]
        struct Fifo {
            elapsed: Duration,
            waited: Duration,
            attempts: Vec<Duration>,
            acquired: usize,
        }
        r.app.init_resource::<Fifo>();
        r.app.add_systems(
            Render,
            |state: Res<regia_app::RunnerState>, mut fifo: ResMut<Fifo>| {
                let timeout = std::cell::Cell::new(Duration::from_secs(1));
                let _ = state.surface_access.acquire(
                    || {
                        timeout.set(Duration::ZERO);
                        true
                    },
                    || {
                        let elapsed = fifo.elapsed;
                        fifo.attempts.push(elapsed);
                        let remaining = Duration::from_secs(1).saturating_sub(elapsed);
                        fifo.waited = timeout.get().min(remaining);
                        fifo.elapsed = elapsed + fifo.waited;
                        if fifo.waited == remaining {
                            fifo.acquired += 1;
                        }
                    },
                );
            },
        );

        let start = r.last_frame;
        // The first redraw is already delivered. Subsequent OS wakeups have no redraw.
        for ms in 0..1000 {
            let elapsed = Duration::from_millis(ms);
            let now = start + elapsed;
            let wake = r.background_wake(now);
            if ms > 0 && !wake.is_some_and(|(due, _)| due) {
                continue;
            }
            r.begin_update(now);
            r.app.world_mut().resource_mut::<Fifo>().elapsed = elapsed;
            r.write_input(MouseMotion {
                delta: (1.0, 0.0),
                timestamp: InputTimestamp(elapsed),
            });
            r.app.world_mut().resource_mut::<Counts>().pending_packets += 1;
            r.app.update();
            assert_eq!(
                r.app.world().resource::<Fifo>().waited,
                Duration::ZERO,
                "blocking acquire at {ms} ms"
            );
            assert_eq!(wake, Some((true, tick)));
            assert!(!r.app.world().resource::<SurfacesHidden>().0);
            let c = r.app.world().resource::<Counts>();
            assert_eq!(c.input, ms as usize / 20 + 1);
            assert_eq!(c.network, ms as usize / 20 + 1);
        }
        assert_eq!(throttle, Duration::from_millis(100));
        let fifo = r.app.world().resource::<Fifo>();
        // An image every 40 ms: the first 20 ms tick at least 30 ms after the last image.
        assert_eq!(fifo.attempts, (0..25).map(|i| tick * 2 * i).collect::<Vec<_>>());
        assert_eq!(fifo.acquired, 0);
        let c = r.app.world().resource::<Counts>();
        assert_eq!((c.input, c.network, c.fixed), (50, 50, 50));
        r.focus_changed(window, true);
        let now = start + Duration::from_secs(1);
        assert_eq!(r.background_wake(now), None);
        assert_eq!(r.begin_update(now).surface_access, SurfaceAccess::Normal);
        r.app.world_mut().resource_mut::<Fifo>().elapsed = Duration::from_secs(1);
        r.app.update();
        assert_eq!(r.app.world().resource::<Fifo>().acquired, 1);
        assert!(!r.app.world().resource::<SurfacesHidden>().0);
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    #[test]
    fn a_slow_background_image_pauses_images_and_never_the_service() {
        let mut r = runner();
        let window = r.app.world_mut().spawn_empty().id();
        r.primary = Some(window);
        r.windows.insert(WindowId::from(1), window);
        LoopSettings::default().fixed_hz(50.0).apply(r.app.world_mut());
        let start = r.last_frame;
        r.focus_changed(window, false);
        let first = r.begin_update(start);
        assert_eq!(first.surface_access, SurfaceAccess::Poll);
        r.note_poll_cost(Duration::from_millis(20));
        let next = r.begin_update(start + Duration::from_millis(100));
        assert_eq!(next.surface_access, SurfaceAccess::Poll);
        // Runs the ticks after `at` ms and gives the time of the next image. No tick is left out meanwhile.
        let next_image = |r: &mut WinitRunner, at: u64| {
            for ms in ((at + 20)..=(at + 20_000)).step_by(20) {
                let now = start + Duration::from_millis(ms);
                assert_eq!(r.background_wake(now), Some((true, Duration::from_millis(20))));
                match r.begin_update(now).surface_access {
                    SurfaceAccess::Poll => return ms,
                    access => assert_eq!(access, SurfaceAccess::Skip),
                }
            }
            panic!("no image came back");
        };
        // A frame over one tick: images take a fifth of the time, 42 ms and then 168 ms without.
        r.note_poll_cost(Duration::from_millis(42));
        assert_eq!(next_image(&mut r, 100), 320);
        // A display server that hands out no image: 2, 4, 8 and again 8 seconds after each blocked second.
        let mut at = 320;
        for pause in [2_000, 4_000, 8_000, 8_000] {
            r.note_poll_cost(Duration::from_secs(1));
            let next = next_image(&mut r, at);
            assert_eq!(next, at + 1_000 + pause);
            at = next;
        }
        // One quick image ends the episode.
        r.note_poll_cost(Duration::from_millis(5));
        assert_eq!(next_image(&mut r, at), at + 40);
        r.note_poll_cost(Duration::from_secs(1));
        r.focus_changed(window, true);
        let now = start + Duration::from_millis(at + 60);
        assert_eq!(r.begin_update(now).surface_access, SurfaceAccess::Normal);
        r.focus_changed(window, false);
        let now = now + Duration::from_millis(20);
        assert_eq!(r.begin_update(now).surface_access, SurfaceAccess::Poll);
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    #[test]
    fn focus_transfer_and_first_reveal_do_not_park_the_application() {
        let mut r = runner();
        let a = r.app.world_mut().spawn_empty().id();
        let b = r.app.world_mut().spawn_empty().id();
        r.primary = Some(a);
        let now = r.last_frame;
        r.focus_changed(a, true);
        r.focus_changed(b, true);
        r.focus_changed(a, false);
        assert_eq!(r.begin_update(now).surface_access, SurfaceAccess::Normal);
        r.focus_changed(b, false);
        r.reveal_pending = true;
        assert_eq!(r.begin_update(now).surface_access, SurfaceAccess::Normal);
        r.reveal_pending = false;
        assert_eq!(r.begin_update(now).surface_access, SurfaceAccess::Poll);
        let id = WindowId::from(1);
        r.windows.insert(id, a);
        r.hidden.insert(id, true);
        assert_eq!(r.background_wake(now), None);
        assert_eq!(
            r.begin_update(now + Duration::from_secs(3)).surface_access,
            SurfaceAccess::Skip
        );
        assert!(r.app.world().resource::<SurfacesHidden>().0);
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    #[test]
    fn occluded_or_minimized_skips_acquire_even_when_unfocused() {
        let mut r = runner();
        let window = r
            .app
            .world_mut()
            .spawn((
                crate::window::WindowOcclusion::default(),
                crate::WindowMinimized::default(),
                crate::WindowPresent::default(),
                crate::RenderFramesSkipped::default(),
            ))
            .id();
        let id = WindowId::from(1);
        r.primary = Some(window);
        r.windows.insert(id, window);
        let now = r.last_frame;
        r.focus_changed(window, true);
        r.focus_changed(window, false);
        assert!(r.background_wake(now).is_some());
        assert_eq!(r.begin_update(now).surface_access, SurfaceAccess::Poll);

        // Occluded while unfocused: no acquire poll at all, present-skip owns the loop.
        r.window_occluded(id, window, true);
        let t1 = now + Duration::from_secs(1);
        assert_eq!(r.background_wake(t1), None);
        let state = r.begin_update(t1);
        assert_eq!(state.surface_access, SurfaceAccess::Skip);
        assert!(state.occluded);
        assert!(!r.app.world().resource::<SurfacesHidden>().0);

        // Becoming visible while still unfocused returns to the poll path.
        r.window_occluded(id, window, false);
        let t2 = now + Duration::from_secs(2);
        assert!(r.background_wake(t2).is_some());
        assert_eq!(r.begin_update(t2).surface_access, SurfaceAccess::Poll);

        // Minimized while unfocused also skips acquire completely.
        r.app
            .world_mut()
            .get_mut::<crate::WindowMinimized>(window)
            .expect("minimized")
            .minimized = true;
        let t3 = now + Duration::from_secs(3);
        assert_eq!(r.background_wake(t3), None);
        let state = r.begin_update(t3);
        assert_eq!(state.surface_access, SurfaceAccess::Skip);
        assert!(state.occluded);

        // Restore and regain focus: normal acquire resumes.
        r.app
            .world_mut()
            .get_mut::<crate::WindowMinimized>(window)
            .expect("minimized")
            .minimized = false;
        r.focus_changed(window, true);
        let t4 = now + Duration::from_secs(4);
        assert_eq!(r.background_wake(t4), None);
        let state = r.begin_update(t4);
        assert_eq!(state.surface_access, SurfaceAccess::Normal);
        assert!(!state.occluded);
    }

    #[test]
    fn created_occluded_window_holds_until_visible_or_focused() {
        let mut r = runner();
        let window = r
            .app
            .world_mut()
            .spawn((
                crate::window::WindowOcclusion::default(),
                crate::WindowMinimized::default(),
                crate::WindowPresent::default(),
                crate::RenderFramesSkipped::default(),
            ))
            .id();
        let id = WindowId::from(9_u64);
        r.primary = Some(window);
        r.windows.insert(id, window);
        let now = r.last_frame;

        // Window created already occluded: no Occluded(true) event arrived, first acquire returns Occluded.
        {
            let world = r.app.world_mut();
            let mut skipped = *world.get::<crate::RenderFramesSkipped>(window).expect("skipped");
            world
                .get_mut::<crate::WindowPresent>(window)
                .expect("present")
                .note_occluded_acquire(&mut skipped);
            *world
                .get_mut::<crate::RenderFramesSkipped>(window)
                .expect("skipped") = skipped;
        }
        assert!(r.present_skip_active());
        let state = r.begin_update(now);
        assert_eq!(state.surface_access, SurfaceAccess::Skip);
        assert!(state.occluded);

        // An Occluded(false) event releases the hold even though WindowOcclusion was already false,
        // without emitting a duplicate WindowOccluded message.
        r.window_occluded(id, window, false);
        assert!(r.force_frame);
        assert!(!r.present_skip_active());
        assert_eq!(
            r.app
                .world()
                .resource::<Messages<WindowOccluded>>()
                .iter_current_update_messages()
                .count(),
            0
        );
        let state = r.begin_update(now + Duration::from_millis(20));
        assert_eq!(state.surface_access, SurfaceAccess::Normal);
        assert!(!state.occluded);

        // Focusing a window that is still acquire-held (when no Occluded(false) arrived) also resumes.
        {
            let world = r.app.world_mut();
            let mut skipped = *world.get::<crate::RenderFramesSkipped>(window).expect("skipped");
            world
                .get_mut::<crate::WindowPresent>(window)
                .expect("present")
                .note_occluded_acquire(&mut skipped);
        }
        assert!(r.present_skip_active());
        r.focus_changed(window, true);
        assert!(!r.present_skip_active());
        let state = r.begin_update(now + Duration::from_millis(40));
        assert_eq!(state.surface_access, SurfaceAccess::Normal);
        assert!(!state.occluded);
    }

    fn no_display_scale() -> Option<f64> {
        None
    }

    /// ADR-10907: the exit drain ends the loop once every dropped window is reported destroyed,
    /// and after at most `EXIT_DRAIN_TURNS` turns where the OS never reports it.
    #[test]
    fn the_exit_drain_waits_for_the_windows_and_is_bounded() {
        let a = WindowId::from(1);
        let b = WindowId::from(2);
        let mut drain = ExitDrain::new([a, b], EXIT_DRAIN_TURNS);
        assert!(!drain.turn(), "both windows still exist");
        drain.destroyed(a);
        assert!(!drain.turn(), "one window still exists");
        drain.destroyed(b);
        assert!(drain.turn(), "every window destroyed: the loop ends");

        let mut never = ExitDrain::new([a], 3);
        let turns = (0..10).take_while(|_| !never.turn()).count() + 1;
        assert_eq!(
            turns, 3,
            "a platform that never reports Destroyed ends after the bound"
        );
        assert_eq!(never.pending(), 1);

        assert!(
            ExitDrain::new([], EXIT_DRAIN_TURNS).turn(),
            "no window: ends at once"
        );
    }

    /// ADR-10907 (partner request R51): an `AppExit` runs the clean exit inside the event loop, before the
    /// loop ends, and the drain then waits for the OS to destroy the windows the runner owned.
    /// Before, the clean exit ran from winit's `exiting`, after the last turn: on Windows the
    /// windows it dropped were never destroyed and stayed on screen as "not responding".
    #[test]
    fn an_app_exit_runs_the_clean_exit_inside_the_loop_and_drains_the_windows() {
        let mut r = runner();
        r.app.init_resource::<AppLifecycle>();
        r.app.add_message::<crate::LifecycleEvent>();
        r.app.add_systems(Lifecycle, || {});
        let _ = r.tracker.resumed();
        let window = r.app.world_mut().spawn_empty().id();
        let id = WindowId::from(7);
        r.windows.insert(id, window);
        r.primary = Some(window);
        r.exit = Some(AppExit::Success);

        r.start_exit_drain();

        assert!(
            !r.app.world().contains_resource::<WindowHandles>(),
            "the clean exit ran: the world is cleared"
        );
        assert_eq!(r.tracker.state(), crate::LifecycleState::Terminating);
        assert!(
            r.tracker.exiting().is_empty(),
            "winit's `exiting` has nothing left to run"
        );
        let drain = r.exit_drain.as_mut().expect("drain started");
        assert_eq!(drain.pending(), 1);
        assert!(!drain.turn());
        drain.destroyed(id);
        assert!(drain.turn(), "the loop ends once the OS destroyed the window");
    }

    /// ADR-10907: the runner's `about_to_wait` checks for an exit after the turn's frame, and a
    /// frame never runs once an `AppExit` was seen (wiring check; the loop needs an OS window).
    #[test]
    fn the_runner_starts_the_exit_from_about_to_wait_not_from_the_frame() {
        let src = include_str!("runner.rs");
        // A function's text: from its signature to the first line that closes it.
        let body = |name: &str| {
            let start = src.find(name).unwrap_or_else(|| panic!("{name} missing"));
            let rest = &src[start..];
            &rest[..rest.find("\n    }\n").unwrap_or(rest.len())]
        };
        let about = body("fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {");
        let run = about
            .find("about_to_wait_running(event_loop)")
            .expect("running half");
        let exit = about.find("self.exit_turn(event_loop)").expect("exit half");
        assert!(run < exit, "the exit is checked after the turn's frame");
        let frame = body("fn frame(&mut self, event_loop: &ActiveEventLoop) {");
        assert!(
            frame.contains("if self.exit.is_some() ||"),
            "no frame after AppExit"
        );
        let check = body("if let Some(exit) = self.app.should_exit() {");
        let check = &check[..check.find("\n        }\n").unwrap_or(check.len())];
        assert!(check.contains("self.exit = Some(exit);"), "{check}");
        assert!(
            !check.contains("event_loop.exit()"),
            "the frame does not end the loop itself: {check}"
        );
    }

    #[test]
    fn a_deferred_window_waits_for_a_present_not_just_an_update() {
        let mut runner = runner();
        runner.reveal_pending = true;
        runner.app.insert_resource(crate::WindowReveal::AfterFirstFrame);
        runner.app.init_resource::<crate::PrimaryWindowPresented>();
        runner.reveal_after_frame();
        assert!(
            runner.reveal_pending,
            "an update without a present cannot reveal the window"
        );
        runner
            .app
            .world_mut()
            .resource_mut::<crate::PrimaryWindowPresented>()
            .note();
        runner.app.insert_resource(crate::WindowReveal::Hidden);
        runner.reveal_after_frame();
        assert!(runner.reveal_pending, "Hidden stays hidden even after a present");
        runner.app.insert_resource(crate::WindowReveal::AfterFirstFrame);
        runner.reveal_after_frame();
        assert!(!runner.reveal_pending, "a successful present allows the reveal");
    }

    /// A second [`Window`] is given its own OS window id, distinct from the primary, and loses
    /// that id when the entity is despawned.
    #[test]
    fn a_second_window_has_an_os_window_id() {
        let mut runner = runner();
        let primary = runner
            .app
            .world_mut()
            .spawn((Window::default(), PrimaryWindow))
            .id();
        runner.windows.insert(WindowId::from(1), primary);
        runner.primary = Some(primary);
        let second = runner
            .app
            .world_mut()
            .spawn(Window {
                title: "Panel".into(),
                ..Window::default()
            })
            .id();
        let mut next = 2u64;
        runner.open_extra_windows_with(false, |_window| {
            let id = WindowId::from(next);
            next += 1;
            Some(OpenedOsWindow {
                id,
                handle: None,
                physical_size: (640, 360),
                scale_factor: 1.0,
                focused: false,
                theme_dark: None,
                monitor: None,
                fullscreen_monitor: None,
                fullscreen_monitor_name: None,
            })
        });
        let second_id = runner.os_window_id(second);
        assert!(second_id.is_some(), "a second Window has an OS window id");
        assert_ne!(second_id, Some(WindowId::from(1)));
        assert_eq!(runner.os_window_id(primary), Some(WindowId::from(1)));
        assert_eq!(
            runner
                .app
                .world()
                .get::<Window>(second)
                .map(|window| window.physical_size),
            Some((640, 360)),
            "the OS size is written onto the second Window"
        );

        assert!(runner.app.world_mut().despawn(second));
        runner.open_extra_windows_with(false, |_| None);
        assert_eq!(
            runner.os_window_id(second),
            None,
            "despawning the Window drops its OS window id"
        );
        assert_eq!(runner.os_window_id(primary), Some(WindowId::from(1)));

        let src = include_str!("runner.rs");
        let start = src
            .find("fn frame(&mut self, event_loop: &ActiveEventLoop) {")
            .expect("frame");
        let rest = &src[start..];
        let frame = &rest[..rest.find("\n    }\n").unwrap_or(rest.len())];
        let open = frame
            .find("self.open_extra_windows(event_loop)")
            .expect("open extra windows");
        let update = frame.find("self.app.update()").expect("update");
        assert!(
            open < update,
            "extra windows are opened before this frame's update"
        );
        let opener = src
            .find("fn open_extra_windows(&mut self, event_loop: &ActiveEventLoop) {")
            .expect("opener");
        let opener = &src[opener..];
        let opener = &opener[..opener.find("\n    }\n").unwrap_or(opener.len())];
        assert!(
            opener.contains("event_loop.create_window"),
            "a second Window is created with the event loop"
        );
        assert!(
            opener.contains("FIXED_WINDOW"),
            "a platform with one OS window does not create another"
        );
    }

    /// An [`OpenedOsWindow`] with no OS handle, for the opener tests.
    fn opened(id: u64) -> OpenedOsWindow {
        OpenedOsWindow {
            id: WindowId::from(id),
            handle: None,
            physical_size: (640, 360),
            scale_factor: 1.0,
            focused: false,
            theme_dark: None,
            monitor: None,
            fullscreen_monitor: None,
            fullscreen_monitor_name: None,
        }
    }

    /// A runner with a primary window mapped to OS id 1.
    fn runner_with_primary() -> (WinitRunner, Entity) {
        let mut runner = runner();
        let primary = runner
            .app
            .world_mut()
            .spawn((Window::default(), PrimaryWindow))
            .id();
        runner.windows.insert(WindowId::from(1), primary);
        runner.primary = Some(primary);
        (runner, primary)
    }

    /// Android and iOS keep a single OS window: the opener never asks to create a second one,
    /// marks the `Window` refused once, leaves the primary unmarked, and does not ask again.
    #[test]
    fn a_fixed_window_platform_refuses_a_second_os_window() {
        let (mut runner, primary) = runner_with_primary();
        let second = runner.app.world_mut().spawn(Window::default()).id();
        let mut asked = 0;
        for _ in 0..2 {
            runner.open_extra_windows_with(true, |_| {
                asked += 1;
                Some(opened(2))
            });
        }
        assert_eq!(
            asked, 0,
            "a fixed-window platform never creates a second OS window"
        );
        assert_eq!(runner.os_window_id(second), None);
        assert_eq!(
            runner
                .app
                .world()
                .get::<ExtraWindowRefused>(second)
                .map(|r| r.reason),
            Some(ExtraWindowRefusal::FixedWindowPlatform)
        );
        assert!(runner.app.world().get::<ExtraWindowRefused>(primary).is_none());
        assert_eq!(runner.os_window_id(primary), Some(WindowId::from(1)));
    }

    /// A create the OS refuses is asked for once: the `Window` is marked refused with the
    /// create-failed reason and the next frames do not try again.
    #[test]
    fn a_failed_extra_window_create_is_refused_and_not_retried() {
        let (mut runner, primary) = runner_with_primary();
        let second = runner.app.world_mut().spawn(Window::default()).id();
        let mut asked = 0;
        for _ in 0..3 {
            runner.open_extra_windows_with(false, |_| {
                asked += 1;
                None
            });
        }
        assert_eq!(asked, 1, "a refused create is not retried every frame");
        assert_eq!(runner.os_window_id(second), None);
        assert_eq!(
            runner
                .app
                .world()
                .get::<ExtraWindowRefused>(second)
                .map(|r| r.reason),
            Some(ExtraWindowRefusal::CreateFailed)
        );
        assert!(runner.app.world().get::<ExtraWindowRefused>(primary).is_none());
    }

    /// Each waiting `Window` is created once; a later frame asks for nothing new.
    #[test]
    fn an_extra_window_is_created_once() {
        let (mut runner, _primary) = runner_with_primary();
        let second = runner.app.world_mut().spawn(Window::default()).id();
        let mut asked = 0;
        for _ in 0..3 {
            runner.open_extra_windows_with(false, |_| {
                asked += 1;
                Some(opened(2))
            });
        }
        assert_eq!(asked, 1);
        assert_eq!(runner.os_window_id(second), Some(WindowId::from(2)));
        assert!(runner.app.world().get::<ExtraWindowRefused>(second).is_none());
    }

    /// Removing the `Window` component (the entity lives on) drops the OS id, and the primary
    /// keeps its own.
    #[test]
    fn removing_the_window_component_drops_its_os_id() {
        let (mut runner, primary) = runner_with_primary();
        let second = runner.app.world_mut().spawn(Window::default()).id();
        runner.open_extra_windows_with(false, |_| Some(opened(2)));
        assert_eq!(runner.os_window_id(second), Some(WindowId::from(2)));
        runner.app.world_mut().entity_mut(second).remove::<Window>();
        runner.open_extra_windows_with(false, |_| Some(opened(3)));
        assert_eq!(runner.os_window_id(second), None);
        assert!(
            runner.app.world().get_entity(second).is_ok(),
            "the entity itself stays"
        );
        assert_eq!(runner.os_window_id(primary), Some(WindowId::from(1)));
    }

    /// The opener keeps its `Window` query across frames; a stage change that swaps the world gets
    /// a query built for the new world instead of running the old one on it.
    #[test]
    fn the_cached_window_query_follows_a_world_swap() {
        let (mut runner, _) = runner_with_primary();
        runner.open_extra_windows_with(true, |_| None);
        let mut next = World::new();
        let waiting = next.spawn(Window::default()).id();
        std::mem::swap(runner.app.world_mut(), &mut next);
        runner.windows.clear();
        runner.primary = None;
        runner.open_extra_windows_with(true, |_| None);
        assert_eq!(
            runner
                .app
                .world()
                .get::<ExtraWindowRefused>(waiting)
                .map(|refused| refused.reason),
            Some(ExtraWindowRefusal::FixedWindowPlatform)
        );
    }

    /// Removing the `Window` of a window that holds the keyboard focus forgets that focus, as the
    /// OS `Destroyed` event does.
    #[test]
    fn closing_a_focused_extra_window_forgets_its_focus() {
        let (mut runner, primary) = runner_with_primary();
        let second = runner.app.world_mut().spawn(Window::default()).id();
        runner.open_extra_windows_with(false, |_| Some(opened(2)));
        runner
            .app
            .world_mut()
            .resource_mut::<FocusedWindow>()
            .update(second, true);
        runner.app.world_mut().entity_mut(second).remove::<Window>();
        runner.open_extra_windows_with(false, |_| Some(opened(3)));
        assert_eq!(runner.app.world().resource::<FocusedWindow>().0, None);
        assert_eq!(runner.background, crate::platform::PACE_BACKGROUND_WINDOWS);
        runner
            .app
            .world_mut()
            .resource_mut::<FocusedWindow>()
            .update(primary, true);
        runner.focused = true;
        runner.app.world_mut().entity_mut(primary).remove::<Window>();
        runner.open_extra_windows_with(false, |_| Some(opened(4)));
        assert_eq!(runner.app.world().resource::<FocusedWindow>().0, None);
        assert!(!runner.focused, "a closed primary window is not focused");
    }

    /// Opening an extra window republishes the stage stats, so `windows_created` counts it at once.
    #[test]
    fn opening_an_extra_window_publishes_the_stage_stats() {
        let src = include_str!("runner.rs");
        let bind = src
            .find("fn bind_opened_window(&mut self")
            .expect("bind_opened_window");
        let bind = &src[bind..];
        let bind = &bind[..bind.find("\n    }\n").unwrap_or(bind.len())];
        let bump = bind
            .find("windows_created.saturating_add(1)")
            .expect("windows_created bump");
        assert!(
            bind[bump..].contains("self.publish_stage_stats(None);"),
            "the windows_created bump is published"
        );
    }

    /// `WindowReveal` defers only the primary window: an extra window is created visible under a
    /// deferred reveal (nothing reveals it later) and under the screen-reader hidden creation
    /// (the adapter attaches to the primary only).
    #[test]
    fn an_extra_window_is_created_visible_under_a_deferred_reveal() {
        let screen = crate::MobileScreen::default();
        let monitors = crate::window_os::list_monitors(std::iter::empty(), None, None);
        assert!(
            extra_window_attributes(&Window::default(), &screen, &monitors)
                .0
                .visible
        );
        let src = include_str!("runner.rs");
        let opener = src
            .find("fn open_extra_windows(&mut self, event_loop: &ActiveEventLoop) {")
            .expect("opener");
        let opener = &src[opener..];
        let opener = &opener[..opener.find("\n    }\n").unwrap_or(opener.len())];
        for hidden_creation in ["WindowReveal", "wants_hidden_window", "set_visible"] {
            assert!(
                !opener.contains(hidden_creation),
                "an extra window does not follow the primary's hidden creation ({hidden_creation})"
            );
        }
        let bind = src
            .find("fn bind_opened_window(&mut self")
            .expect("bind_opened_window");
        let bind = &src[bind..];
        let bind = &bind[..bind.find("\n    }\n").unwrap_or(bind.len())];
        assert!(
            !bind.contains("attach_to_window"),
            "the screen-reader adapter stays on the primary window"
        );
    }

    #[test]
    fn deferred_reveal_does_not_suppress_the_present_it_waits_for() {
        let mut runner = runner();
        runner.reveal_pending = true;
        runner.set_hidden(true);
        assert!(!runner.app.world().resource::<SurfacesHidden>().0);
        runner.reveal_pending = false;
        runner.set_hidden(true);
        assert!(runner.app.world().resource::<SurfacesHidden>().0);
    }

    thread_local! {
        /// The density the fake OS reports to [`fake_display_scale`] (each test runs on its own thread).
        #[cfg_attr(
            target_os = "android",
            expect(
                clippy::missing_const_for_thread_local,
                reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
            )
        )]
        static FAKE_DPI: std::cell::Cell<i32> = const { std::cell::Cell::new(360) };
    }

    fn fake_display_scale() -> Option<f64> {
        scale_from_density_dpi(FAKE_DPI.with(std::cell::Cell::get))
    }

    /// A runner whose OS density reads [`FAKE_DPI`], with a primary window at 360 dpi (2.25), like the
    /// TEST Pixel 9 Pro.
    fn runner_on_a_phone() -> (WinitRunner, Entity) {
        let mut r = runner();
        r.display_scale = fake_display_scale;
        FAKE_DPI.with(|d| d.set(360));
        let window = r
            .app
            .world_mut()
            .spawn((
                Window {
                    scale_factor: 2.25,
                    ..Default::default()
                },
                PrimaryWindow,
            ))
            .id();
        r.primary = Some(window);
        (r, window)
    }

    fn scale_messages(r: &WinitRunner) -> Vec<f64> {
        let messages = r.app.world().resource::<Messages<WindowScaleFactorChanged>>();
        messages
            .iter_current_update_messages()
            .map(|m| m.scale_factor)
            .collect()
    }

    fn window_scale(r: &WinitRunner, window: Entity) -> f64 {
        r.app
            .world()
            .get::<Window>(window)
            .map_or(0.0, |w| w.scale_factor)
    }

    /// ADR-4932 row 12, ADR-5379: winit 0.30.13 never reports a live density change on Android, so
    /// `wm density 480` would leave the window at scale 2.25.
    /// The runner re-reads the density itself on resume and when the window gains focus.
    #[test]
    fn the_runner_rereads_the_display_density_on_resume_and_on_focus() {
        let (mut r, window) = runner_on_a_phone();
        // Nothing moved: no message, the scale stays.
        r.reread_os_settings();
        assert!(scale_messages(&r).is_empty());
        // Settings > Display size while the game was paused: the resume path picks it up.
        FAKE_DPI.with(|d| d.set(480));
        r.reread_os_settings();
        assert_eq!(window_scale(&r, window), 3.0);
        assert_eq!(scale_messages(&r), vec![3.0]);
        // Changed again while the game kept running behind a split screen: focus picks it up.
        FAKE_DPI.with(|d| d.set(360));
        r.focus_changed(window, false);
        assert_eq!(window_scale(&r, window), 3.0, "a focus loss reads nothing");
        r.focus_changed(window, true);
        assert_eq!(window_scale(&r, window), 2.25);
        assert_eq!(scale_messages(&r), vec![3.0, 2.25]);
        // A second focus gain with the same density writes nothing more.
        r.focus_changed(window, true);
        assert_eq!(scale_messages(&r), vec![3.0, 2.25]);
    }

    /// winit's `ScaleFactorChanged` on Android carries the stale density: the live OS reading wins.
    /// With no OS reading (desktop) winit's value stands, as before.
    #[test]
    fn a_stale_winit_scale_factor_loses_to_the_live_os_density() {
        let (mut r, window) = runner_on_a_phone();
        FAKE_DPI.with(|d| d.set(480));
        r.scale_factor_changed(window, 2.25);
        assert_eq!(window_scale(&r, window), 3.0);
        assert_eq!(scale_messages(&r), vec![3.0]);

        let (mut desktop, window) = runner_on_a_phone();
        desktop.display_scale = no_display_scale;
        desktop.scale_factor_changed(window, 1.5);
        assert_eq!(window_scale(&desktop, window), 1.5);
        assert_eq!(scale_messages(&desktop), vec![1.5]);
        desktop.reread_os_settings();
        assert_eq!(
            window_scale(&desktop, window),
            1.5,
            "no OS reading changes nothing"
        );
    }

    #[test]
    fn an_android_density_maps_to_winits_scale_factor() {
        assert_eq!(scale_from_density_dpi(160), Some(1.0));
        assert_eq!(scale_from_density_dpi(360), Some(2.25));
        assert_eq!(scale_from_density_dpi(480), Some(3.0));
        assert_eq!(scale_from_density_dpi(0), None);
        assert_eq!(scale_from_density_dpi(-1), None);
    }

    #[test]
    fn focused_window_follows_gains_and_ignores_a_late_loss() {
        let mut world = World::new();
        let (a, b) = (world.spawn_empty().id(), world.spawn_empty().id());
        let mut focus = FocusedWindow::default();
        focus.update(a, true);
        assert_eq!(focus.0, Some(a));
        // The new window's gain arrives before the old window's loss.
        focus.update(b, true);
        focus.update(a, false);
        assert_eq!(focus.0, Some(b));
        focus.update(b, false);
        assert_eq!(focus.0, None);
    }

    #[test]
    fn a_destroyed_window_gives_up_the_focus_only_if_it_held_it() {
        let mut world = World::new();
        let (a, b) = (world.spawn_empty().id(), world.spawn_empty().id());
        let mut focus = FocusedWindow::default();
        focus.update(a, true);
        focus.window_destroyed(b);
        assert_eq!(focus.0, Some(a));
        focus.window_destroyed(a);
        assert_eq!(focus.0, None);
    }

    fn key() -> KeyboardInput {
        KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: "KeyW".into(),
            logical_key: "w".into(),
            state: ButtonState::Pressed,
            repeat: false,
            timestamp: InputTimestamp::now(),
        }
    }

    #[test]
    fn hidden_wakeups_step_once_per_throttle_period() {
        let throttle = Duration::from_millis(100);
        assert!(!hidden_frame_due(false, Duration::ZERO, throttle));
        assert!(!hidden_frame_due(false, Duration::from_millis(99), throttle));
        assert!(hidden_frame_due(false, throttle, throttle));
        assert!(hidden_frame_due(true, Duration::ZERO, throttle));
    }

    #[test]
    fn focused_or_fullscreen_window_is_presented_after_the_hidden_grace() {
        let t0 = Instant::now();
        let later = t0 + FOCUSED_HIDDEN_GRACE;
        let half = t0 + FOCUSED_HIDDEN_GRACE / 2;
        assert!(
            must_present_anyway(true, false, Some(t0), later),
            "focused, hidden past the grace"
        );
        assert!(
            must_present_anyway(false, true, Some(t0), later),
            "unfocused fullscreen is on top too"
        );
        assert!(
            !must_present_anyway(true, true, Some(t0), half),
            "still inside the grace"
        );
        assert!(
            !must_present_anyway(false, false, Some(t0), later),
            "unfocused windowed stays throttled"
        );
        assert!(
            !must_present_anyway(true, true, None, later),
            "visible windows have nothing to override"
        );
    }

    #[test]
    fn a_slow_frame_is_not_a_stall() {
        let t0 = Instant::now();
        // Nothing requested yet (we were busy in a frame): never stalled, however long the frame took.
        assert!(!redraw_stalled(None, t0 + Duration::from_secs(5), false, false));
        assert!(!redraw_stalled(None, t0 + Duration::from_secs(5), true, false));
    }

    #[test]
    fn an_undelivered_redraw_stalls_an_unfocused_window_after_250_ms() {
        let t0 = Instant::now();
        assert!(!redraw_stalled(
            Some(t0),
            t0 + Duration::from_millis(200),
            false,
            false
        ));
        assert!(redraw_stalled(
            Some(t0),
            t0 + Duration::from_millis(300),
            false,
            false
        ));
    }

    #[test]
    fn a_focused_window_needs_two_seconds_and_the_switch_turns_it_off() {
        let t0 = Instant::now();
        assert!(
            !redraw_stalled(Some(t0), t0 + Duration::from_millis(1900), true, false),
            "a slow focused window is not stalled"
        );
        assert!(redraw_stalled(
            Some(t0),
            t0 + Duration::from_millis(2100),
            true,
            false
        ));
        assert!(
            !redraw_stalled(Some(t0), t0 + Duration::from_secs(60), false, true),
            "REGIA_NO_HIDDEN_THROTTLE disables it"
        );
    }

    #[test]
    fn a_resize_does_not_clear_the_occlusion_of_a_window() {
        let mut runner = runner();
        let id = WindowId::dummy();
        runner.windows.insert(id, Entity::PLACEHOLDER);
        runner.hidden.insert(id, true);
        runner.zero_sized.insert(id, false);
        assert!(runner.all_hidden(), "occluded");
        runner.zero_sized.insert(id, true);
        runner.zero_sized.insert(id, false);
        assert!(runner.all_hidden(), "a non-zero resize leaves the occlusion");
        runner.hidden.insert(id, false);
        assert!(!runner.all_hidden());
        runner.zero_sized.insert(id, true);
        assert!(runner.all_hidden(), "minimised");
    }

    #[test]
    fn visibility_log_is_rate_limited() {
        let mut runner = runner();
        for _ in 0..100 {
            runner.log_visibility(format_args!("surfaces hidden: true"));
        }
        assert_eq!(
            runner.suppressed_visibility_logs, 99,
            "one logged, the rest counted"
        );
    }

    #[test]
    fn bench_mode_ignores_input_but_not_window_events() {
        let mut runner = runner();
        runner.write_input(key());
        assert_eq!(runner.app.world().resource::<Messages<KeyboardInput>>().len(), 1);

        LoopSettings::read(runner.app.world())
            .bench()
            .apply(runner.app.world_mut());
        runner.write_input(key());
        runner.write_input(MouseMotion {
            delta: (1.0, 0.0),
            timestamp: InputTimestamp::now(),
        });
        runner.write(WindowCloseRequested {
            window: Entity::PLACEHOLDER,
        });
        let world = runner.app.world();
        assert_eq!(
            world.resource::<Messages<KeyboardInput>>().len(),
            1,
            "bench drops input"
        );
        assert_eq!(world.resource::<Messages<MouseMotion>>().len(), 0);
        assert_eq!(
            world.resource::<Messages<WindowCloseRequested>>().len(),
            1,
            "close requests still arrive"
        );
    }

    /// macOS with the console locked (ADR-7335): every acquire is refused as occluded, and the loop
    /// would run ~1,500 empty frames a second. Three refused ticks in a row hide; one granted texture
    /// ends it.
    #[test]
    fn refused_acquires_hide_after_three_ticks_and_one_grant_ends_it() {
        let mut o = OccludedAcquires::default();
        for tick in 1..OCCLUDED_ACQUIRES_HIDE {
            o.note_tick(1, 1, false);
            assert!(!o.hides(), "tick {tick}");
        }
        o.note_tick(1, 1, false);
        assert!(o.hides());
        // A tick that tried no surface (zero-sized window) keeps the state.
        o.note_tick(0, 0, false);
        assert!(o.hides());
        // Two windows, one refused for another reason (outdated): not every surface is occluded.
        o.note_tick(2, 1, false);
        assert_eq!(o, OccludedAcquires(0));
        for _ in 0..OCCLUDED_ACQUIRES_HIDE {
            o.note_tick(2, 2, false);
        }
        assert!(o.hides());
        o.note_tick(2, 1, true);
        assert_eq!(o, OccludedAcquires(0), "a granted texture ends the throttle");
        let mut saturated = OccludedAcquires(u32::MAX);
        saturated.note_tick(1, 1, false);
        assert_eq!(saturated, OccludedAcquires(u32::MAX));
    }

    #[test]
    fn a_refused_window_steps_once_per_throttle_period_on_redraws() {
        let throttle = Duration::from_millis(100);
        assert!(
            redraw_runs_frame(false, Duration::ZERO, throttle),
            "visible: every redraw steps"
        );
        assert!(!redraw_runs_frame(true, Duration::from_millis(1), throttle));
        assert!(!redraw_runs_frame(true, Duration::from_millis(99), throttle));
        assert!(redraw_runs_frame(true, throttle, throttle));
    }

    #[test]
    fn the_runner_reads_refusals_from_the_renderer() {
        let mut r = runner();
        assert!(!r.surfaces_refused(), "no resource: not refused");
        r.app
            .insert_resource(OccludedAcquires(OCCLUDED_ACQUIRES_HIDE - 1));
        assert!(!r.surfaces_refused());
        r.app
            .world_mut()
            .resource_mut::<OccludedAcquires>()
            .note_tick(1, 1, false);
        assert!(r.surfaces_refused());
    }
    /// KI-RN-027 (ADR-10193): a window the OS creates focused starts focused (some platforms send
    /// no `Focused(true)` for it); one created unfocused waits for the OS event as before.
    #[test]
    fn a_window_created_focused_starts_focused() {
        let mut runner = runner();
        let window = runner.app.world_mut().spawn_empty().id();
        runner.primary = Some(window);
        runner.adopt_initial_focus(window, false);
        assert!(!runner.focused, "an unfocused window waits for the OS");
        assert_eq!(runner.app.world().resource::<FocusedWindow>().0, None);
        runner.adopt_initial_focus(window, true);
        assert!(runner.focused);
        assert_eq!(runner.app.world().resource::<FocusedWindow>().0, Some(window));
        let messages = runner.app.world().resource::<Messages<WindowFocused>>();
        let written: Vec<WindowFocused> = messages.iter_current_update_messages().copied().collect();
        assert_eq!(
            written,
            vec![WindowFocused {
                window,
                focused: true
            }]
        );
        // Already focused (the OS event arrived first): no second gain.
        runner.adopt_initial_focus(window, true);
        let messages = runner.app.world().resource::<Messages<WindowFocused>>();
        assert_eq!(messages.iter_current_update_messages().count(), 1);
    }

    /// winit's `Occluded(true)` writes one `WindowOccluded { occluded: true }` and stores the state
    /// on the window; a repeat of the same state writes nothing, and the change back writes `false`.
    #[test]
    fn an_occluded_report_writes_one_window_occluded() {
        let mut runner = runner();
        let window = runner
            .app
            .world_mut()
            .spawn((
                crate::window::WindowOcclusion::default(),
                crate::WindowPresent::default(),
            ))
            .id();
        let id = WindowId::from(7_u64);
        runner.windows.insert(id, window);
        let written = |runner: &WinitRunner| -> Vec<WindowOccluded> {
            let messages = runner.app.world().resource::<Messages<WindowOccluded>>();
            messages.iter_current_update_messages().copied().collect()
        };
        runner.window_occluded(id, window, false);
        assert!(written(&runner).is_empty(), "a visible window starts visible");
        runner.window_occluded(id, window, true);
        runner.window_occluded(id, window, true);
        assert_eq!(
            written(&runner),
            vec![WindowOccluded {
                window,
                occluded: true
            }]
        );
        let state = runner.app.world().get::<crate::window::WindowOcclusion>(window);
        assert_eq!(state.map(|s| s.occluded), Some(true));
        assert!(
            !runner.hidden.contains_key(&id),
            "a reported occlusion does not enter the hidden-rate map"
        );
        assert!(!runner.all_hidden(), "the stall throttle stays off");
        assert!(!runner.force_frame);
        runner.window_occluded(id, window, false);
        assert_eq!(written(&runner).len(), 2);
        assert!(!written(&runner)[1].occluded);
        let state = runner.app.world().get::<crate::window::WindowOcclusion>(window);
        assert_eq!(state.map(|s| s.occluded), Some(false));
        assert!(runner.force_frame, "a visible report resumes the loop");
        assert!(
            runner
                .app
                .world()
                .get::<crate::WindowPresent>(window)
                .is_some_and(|present| present.resume_requested())
        );
    }

    /// `WindowEvent::Moved` counts on the window's status (telemetry's `window_events.moved`).
    #[test]
    fn window_moves_count_on_the_window_status() {
        let mut runner = runner();
        let window = runner
            .app
            .world_mut()
            .spawn(crate::window::WindowStatus::default())
            .id();
        runner.window_moved(window);
        runner.window_moved(window);
        let status = runner.app.world().get::<crate::window::WindowStatus>(window);
        assert_eq!(status.map(|s| s.moves), Some(2));
        // A window without a status (none in a headless test world) is ignored.
        let bare = runner.app.world_mut().spawn_empty().id();
        runner.window_moved(bare);
    }
}

#[cfg(test)]
mod stall_deadline_tests {
    use super::*;

    #[test]
    fn a_long_hidden_period_has_future_poll_deadlines() {
        let start = Instant::now();
        let throttle = Duration::from_secs(1);
        for elapsed in [25, 275, 525, 775] {
            let now = start + Duration::from_millis(elapsed);
            let deadline = hidden_poll_deadline(start, now, throttle);
            assert!(deadline > now);
            assert!(deadline <= start + throttle);
        }
        assert_eq!(
            hidden_poll_deadline(
                start,
                start + Duration::from_millis(25),
                Duration::from_millis(100)
            ),
            start + Duration::from_millis(100)
        );
    }

    #[test]
    fn event_wakeups_count_only_the_wait() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(75);
        assert_eq!(
            event_wait_duration(
                StartCause::ResumeTimeReached {
                    start,
                    requested_resume: deadline
                },
                deadline
            ),
            Some(Duration::from_millis(75))
        );
        assert_eq!(
            event_wait_duration(
                StartCause::WaitCancelled {
                    start,
                    requested_resume: Some(deadline)
                },
                start + Duration::from_millis(10)
            ),
            Some(Duration::from_millis(10))
        );
        assert_eq!(event_wait_duration(StartCause::Poll, deadline), None);
        assert_eq!(event_wait_duration(StartCause::Init, deadline), None);
        assert_eq!(
            hidden_deadline(
                start,
                start + Duration::from_millis(125),
                Duration::from_millis(100)
            ),
            start + Duration::from_millis(125)
        );
    }

    #[test]
    fn hidden_period_includes_update_work() {
        let start = Instant::now();
        let after_update = start + Duration::from_millis(25);
        let deadline = hidden_deadline(start, after_update, Duration::from_millis(100));
        assert_eq!(deadline.duration_since(start), Duration::from_millis(100));
        assert_eq!(deadline.duration_since(after_update), Duration::from_millis(75));
    }
}

#[cfg(test)]
mod lifeline_idle_tests {
    use super::*;

    #[test]
    fn lifeline_signal_poll_bounds_long_idle_waits_without_delaying_short_ones() {
        let now = Instant::now();
        let soon = now + Duration::from_millis(25);
        assert_eq!(lifeline_idle_deadline(soon, now), soon);
        assert_eq!(
            lifeline_idle_deadline(now + Duration::from_secs(60), now),
            now + Duration::from_millis(100)
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod kib_linux_theme_feed_tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixListener;

    use super::tests::runner;
    use super::*;

    /// Points the portal query at `addr` for this thread only. Other tests keep the process env.
    struct BusOverride;

    impl BusOverride {
        fn set(addr: &str) -> Self {
            crate::platform::set_session_bus_override(Some(addr.to_owned()));
            Self
        }
    }

    impl Drop for BusOverride {
        fn drop(&mut self) {
            crate::platform::set_session_bus_override(None);
        }
    }

    fn align_vec(buf: &mut Vec<u8>, align: usize) {
        let next = buf.len().next_multiple_of(align);
        buf.resize(next, 0);
    }

    fn push_dbus_string(buf: &mut Vec<u8>, s: &str) {
        align_vec(buf, 4);
        buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }

    fn push_header_field_u32(fields: &mut Vec<u8>, code: u8, val: u32) {
        align_vec(fields, 8);
        fields.push(code);
        fields.push(1);
        fields.push(b'u');
        fields.push(0);
        align_vec(fields, 4);
        fields.extend_from_slice(&val.to_le_bytes());
    }

    fn push_header_field_sig(fields: &mut Vec<u8>, code: u8, sig: &str) {
        align_vec(fields, 8);
        fields.push(code);
        fields.push(1);
        fields.push(b'g');
        fields.push(0);
        fields.push(sig.len() as u8);
        fields.extend_from_slice(sig.as_bytes());
        fields.push(0);
    }

    fn build_method_return(serial: u32, reply_serial: u32, sig: &str, body: &[u8]) -> Vec<u8> {
        let mut fields = Vec::new();
        push_header_field_u32(&mut fields, 5, reply_serial);
        if !sig.is_empty() {
            push_header_field_sig(&mut fields, 8, sig);
        }
        let mut msg = vec![b'l', 2, 0, 1]; // METHOD_RETURN
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&serial.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        align_vec(&mut msg, 8);
        msg.extend_from_slice(body);
        msg
    }

    fn read_dbus_serial_and_member(reader: &mut impl Read) -> Option<(u32, String)> {
        let mut fixed = [0u8; 16];
        reader.read_exact(&mut fixed).ok()?;
        let body_len = u32::from_le_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]) as usize;
        let serial = u32::from_le_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]);
        let fields_len = u32::from_le_bytes([fixed[12], fixed[13], fixed[14], fixed[15]]) as usize;
        let padded_fields = (fields_len + 7) & !7;
        let mut rest = vec![0u8; padded_fields + body_len];
        reader.read_exact(&mut rest).ok()?;
        let fields = &rest[..fields_len];
        let mut pos = 0usize;
        let mut member = String::new();
        while pos < fields.len() {
            pos = (pos + 7) & !7;
            if pos >= fields.len() {
                break;
            }
            let code = fields[pos];
            pos += 1;
            let sig_len = *fields.get(pos)? as usize;
            pos += 1;
            let sig = std::str::from_utf8(fields.get(pos..pos + sig_len)?).ok()?;
            pos += sig_len + 1;
            match sig {
                "o" | "s" => {
                    pos = (pos + 3) & !3;
                    let len = u32::from_le_bytes(fields.get(pos..pos + 4)?.try_into().ok()?) as usize;
                    pos += 4;
                    let val = std::str::from_utf8(fields.get(pos..pos + len)?).ok()?;
                    pos += len + 1;
                    if code == 3 {
                        member = val.to_owned();
                    }
                }
                "g" => {
                    let len = *fields.get(pos)? as usize;
                    pos += 1 + len + 1;
                }
                "u" => {
                    pos = (pos + 3) & !3;
                    pos += 4;
                }
                _ => break,
            }
        }
        Some((serial, member))
    }

    fn spawn_one_shot_portal(color_scheme: u32) -> (std::path::PathBuf, std::thread::JoinHandle<()>) {
        let dir = regia_test_utils::unique_temp_dir("kib-linux-theme-feed-fb");
        let sock_path = dir.join("bus");
        let listener = UnixListener::bind(&sock_path).expect("bind fake dbus socket");
        let handle = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut writer = stream.try_clone().expect("clone stream");
            let mut reader = BufReader::new(stream);
            let mut nul = [0u8; 1];
            if reader.read_exact(&mut nul).is_err() {
                return;
            }
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                if line.starts_with("AUTH ") {
                    let _ = writer.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n");
                    let _ = writer.flush();
                } else if line.starts_with("BEGIN") {
                    break;
                }
            }
            let mut next_serial = 1u32;
            while let Some((serial, member)) = read_dbus_serial_and_member(&mut reader) {
                match member.as_str() {
                    "Hello" => {
                        let mut body = Vec::new();
                        push_dbus_string(&mut body, ":1.42");
                        let reply = build_method_return(next_serial, serial, "s", &body);
                        next_serial += 1;
                        let _ = writer.write_all(&reply);
                        let _ = writer.flush();
                    }
                    "ReadOne" => {
                        let mut body = vec![1, b'u', 0, 0];
                        body.extend_from_slice(&color_scheme.to_le_bytes());
                        let reply = build_method_return(next_serial, serial, "v", &body);
                        let _ = writer.write_all(&reply);
                        let _ = writer.flush();
                        break;
                    }
                    _ => break,
                }
            }
        });
        (sock_path, handle)
    }

    #[test]
    fn kib_linux_theme_feed_native_portal_query_reaches_runner() {
        let (sock_path, server) = spawn_one_shot_portal(2); // 2 = PreferLight
        let addr = format!("unix:path={}", sock_path.display());
        let _env = BusOverride::set(&addr);

        let mut r = runner();
        let window = r.app.world_mut().spawn((Window::default(), PrimaryWindow)).id();
        r.primary = Some(window);

        r.reread_os_settings();

        let themes: Vec<(Entity, bool)> = r
            .app
            .world()
            .resource::<Messages<SystemThemeChanged>>()
            .iter_current_update_messages()
            .map(|m| (m.window, m.dark))
            .collect();

        // Connect briefly so the fake server thread exits even when the portal query is missing.
        let _ = std::os::unix::net::UnixStream::connect(&sock_path);
        let _ = server.join();
        if let Some(parent) = sock_path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }

        assert_eq!(
            themes,
            vec![(window, false)],
            "Linux runner must query the XDG Settings portal and emit SystemThemeChanged (PreferLight => dark: false)"
        );
    }

    #[test]
    fn kib_linux_theme_feed_start_native_absent_portal_emits_nothing() {
        let dir = regia_test_utils::unique_temp_dir("kib-linux-theme-feed-native-absent");
        let missing = dir.join("no-bus");
        let addr = format!("unix:path={}", missing.display());
        let _env = BusOverride::set(&addr);

        let mut r = runner();
        r.theme_feed = crate::system_theme::SystemThemeFeed::start_native(Arc::new(|| {}));
        assert_eq!(
            r.theme_feed.status(),
            crate::system_theme::SystemThemeFeedStatus::Unavailable
        );
        let window = r.app.world_mut().spawn((Window::default(), PrimaryWindow)).id();
        r.primary = Some(window);

        r.reread_os_settings();
        assert!(!r.poll_theme_feed());
        let themes: Vec<(Entity, bool)> = r
            .app
            .world()
            .resource::<Messages<SystemThemeChanged>>()
            .iter_current_update_messages()
            .map(|m| (m.window, m.dark))
            .collect();
        assert!(themes.is_empty(), "absent portal must emit no SystemThemeChanged");
        assert_eq!(r.last_dark, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod kib_linux_theme_feed_runner_tests {
    use std::sync::{Arc, Mutex};

    use super::tests::runner;
    use super::*;
    use crate::system_theme::{PortalColorScheme, SystemThemeBackend, SystemThemeFeed};

    struct FakeRunnerThemeBackend {
        initial: Option<PortalColorScheme>,
        queue: Arc<Mutex<Vec<PortalColorScheme>>>,
        available: bool,
    }

    impl SystemThemeBackend for FakeRunnerThemeBackend {
        fn initial(&self) -> Option<PortalColorScheme> {
            self.initial
        }

        fn poll_changes(&mut self) -> Vec<PortalColorScheme> {
            let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        }

        fn is_available(&self) -> bool {
            self.available
        }
    }

    fn theme_messages(r: &WinitRunner) -> Vec<(Entity, bool)> {
        r.app
            .world()
            .resource::<Messages<SystemThemeChanged>>()
            .iter_current_update_messages()
            .map(|m| (m.window, m.dark))
            .collect()
    }

    #[test]
    fn kib_linux_theme_feed_runner_fake_backend_live_transitions_and_dedup() {
        let queue = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeRunnerThemeBackend {
            initial: Some(PortalColorScheme::PreferDark),
            queue: Arc::clone(&queue),
            available: true,
        };
        let mut r = runner();
        r.theme_feed = SystemThemeFeed::from_backend(Box::new(backend));
        let window = r.app.world_mut().spawn((Window::default(), PrimaryWindow)).id();
        r.primary = Some(window);

        // Initial read emits dark once; repeated reread does not duplicate.
        r.reread_os_settings();
        r.reread_os_settings();
        assert_eq!(theme_messages(&r), vec![(window, true)]);

        // Live Light update followed by duplicate Light: emits false once.
        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend([PortalColorScheme::PreferLight, PortalColorScheme::PreferLight]);
        assert!(r.poll_theme_feed());
        assert_eq!(theme_messages(&r), vec![(window, true), (window, false)]);

        // Live NoPreference clears dedup state without emitting a synthetic preference.
        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PortalColorScheme::NoPreference);
        assert!(!r.poll_theme_feed());
        assert_eq!(r.last_dark, None);
        assert_eq!(theme_messages(&r), vec![(window, true), (window, false)]);

        // Subsequent Light after NoPreference emits again cleanly.
        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PortalColorScheme::PreferLight);
        assert!(r.poll_theme_feed());
        assert_eq!(
            theme_messages(&r),
            vec![(window, true), (window, false), (window, false)]
        );
    }

    #[test]
    fn kib_linux_theme_feed_runner_unavailable_feed_emits_nothing() {
        let mut r = runner();
        r.theme_feed = SystemThemeFeed::unavailable();
        let window = r.app.world_mut().spawn((Window::default(), PrimaryWindow)).id();
        r.primary = Some(window);

        r.reread_os_settings();
        assert!(!r.poll_theme_feed());
        assert!(theme_messages(&r).is_empty());
        assert_eq!(r.last_dark, None);
    }

    #[test]
    fn kib_linux_theme_feed_stage_reemit_does_not_duplicate_pending_update() {
        let queue = Arc::new(Mutex::new(vec![PortalColorScheme::PreferLight]));
        let backend = FakeRunnerThemeBackend {
            initial: Some(PortalColorScheme::PreferDark),
            queue: Arc::clone(&queue),
            available: true,
        };
        let mut r = runner();
        r.theme_feed = SystemThemeFeed::from_backend(Box::new(backend));
        let window = r.app.world_mut().spawn((Window::default(), PrimaryWindow)).id();
        r.primary = Some(window);
        r.last_dark = Some(true);

        r.reemit_os_theme_after_stage(window);

        assert_eq!(theme_messages(&r), vec![(window, false)]);
        assert_eq!(r.last_dark, Some(false));
    }
}
