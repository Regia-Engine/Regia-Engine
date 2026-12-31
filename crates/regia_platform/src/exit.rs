// SPDX-License-Identifier: MPL-2.0
//! Clean exit (ADR-188): one ordered, time-boxed GPU shutdown for every way an app quits.
//!
//! A quit used to drop the window surfaces while the app was still fullscreen and the GPU still
//! busy, and left the device to the world's drop, or to the process's exit handlers. On Windows
//! with NVIDIA (fullscreen, Immediate present) that hard-locked the PC; on Linux the desktop froze
//! for about a minute. The runner now runs [`run_clean_exit`] from winit's `exiting`, so a window
//! close, [`AppExit`], [`crate::request_quit`] and [`request_clean_exit`] all take the same path:
//!
//! 0. Before the first step, every fullscreen window goes back to windowed and every OS window is
//!    hidden ([`CleanExitSettings::hide_windows`], ADR-11044): the quit looks done at once, while
//!    the teardown below runs to its end off screen.
//! 1. [`ExitStep::StopBackgroundWork`]: background GPU work stops (the pipeline warm queue).
//! 2. [`ExitStep::LeaveFullscreen`]: any window still fullscreen goes back to windowed.
//! 3. [`ExitStep::WaitGpuIdle`]: the GPU drains, bounded ([`CleanExitSettings::gpu_idle_timeout`]).
//! 4. [`ExitStep::DropSurfaces`]: the `Suspended` and `WillTerminate` lifecycle transitions; the
//!    renderer drops every window surface (swapchain). The runner then drains window destruction
//!    events before ending the desktop loop (ADR-10907).
//! 5. [`ExitStep::DropGpuResources`]: the renderers, then the whole world (every entity,
//!    resource and system state), so nothing that holds a GPU object is left. The desktop
//!    runner drops the OS windows after step 4 and pumps their destruction before this step
//!    (ADR-16433), so the thread is not inside the drop while a window still exists.
//!    [`run_clean_exit`] keeps the windows until the sequence ends, for a caller whose loop
//!    has already stopped.
//! 6. [`ExitStep::DropDevice`]: the GPU device, bounded ([`CleanExitSettings::device_drop_timeout`]).
//! 7. [`ExitStep::SaveCaches`]: the pipeline cache is written to disk.
//!
//! Nothing in the default sequence ends the process early: every destructor (a save, a
//! recording's flush) runs to its end, however long it takes (ADR-11044). Ending the process
//! during the teardown is opt-in ([`CleanExitSettings::world_drop_deadline`],
//! [`CleanExitSettings::watchdog`]) and always reports failure (a nonzero exit code).
//!
//! Engine crates add their part with [`ExitHooks`]. Every step logs its duration, and a step
//! over its budget logs a warning and the sequence goes on: the sequence never waits without a
//! bound of its own. A synchronous `Drop` that blocks forever cannot be interrupted, though, and
//! neither can the driver's own exit handlers after `main` returns: a host keeps a last-resort
//! watchdog for that ([`CleanExitSettings::watchdog`] or [`arm_exit_watchdog`]), which ends the
//! process without running exit handlers (`_exit` / `TerminateProcess`).
//!
//! Suspending (Android's home button, [`crate::RunnerSettings::simulate_suspend_every`]) is not
//! an exit: it still only drops the surfaces and keeps the device.

use regia_core::clock::Instant;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use regia_app::prelude::*;
use regia_ecs::ecs::component::ComponentId;

use crate::CleanExitInProgress;
use crate::lifecycle::{LifecycleEvent, apply_transition};
use crate::window::{DisplayHandle, WindowHandles};

/// One step of the clean exit, in the order [`run_clean_exit`] runs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ExitStep {
    /// Background GPU work stops (the pipeline warm queue's workers).
    StopBackgroundWork,
    /// Every fullscreen window goes back to windowed, before its swapchain goes.
    LeaveFullscreen,
    /// Wait, bounded, for the GPU to finish the submitted work.
    WaitGpuIdle,
    /// The `Suspended` (if running) and `WillTerminate` lifecycle transitions: surfaces drop.
    DropSurfaces,
    /// The renderers and every other GPU-holding object: the world is cleared.
    DropGpuResources,
    /// The GPU device itself.
    DropDevice,
    /// Caches written to disk (the pipeline cache).
    SaveCaches,
}

impl ExitStep {
    /// Every step, in order.
    pub const ALL: [ExitStep; 7] = [
        ExitStep::StopBackgroundWork,
        ExitStep::LeaveFullscreen,
        ExitStep::WaitGpuIdle,
        ExitStep::DropSurfaces,
        ExitStep::DropGpuResources,
        ExitStep::DropDevice,
        ExitStep::SaveCaches,
    ];

    /// Stable snake-case name (`regia::exit` events, `summary.json`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            ExitStep::StopBackgroundWork => "stop_background_work",
            ExitStep::LeaveFullscreen => "leave_fullscreen",
            ExitStep::WaitGpuIdle => "wait_gpu_idle",
            ExitStep::DropSurfaces => "drop_surfaces",
            ExitStep::DropGpuResources => "drop_gpu_resources",
            ExitStep::DropDevice => "drop_device",
            ExitStep::SaveCaches => "save_caches",
        }
    }

    /// Short name for logs.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            ExitStep::StopBackgroundWork => "stop background work",
            ExitStep::LeaveFullscreen => "leave fullscreen",
            ExitStep::WaitGpuIdle => "wait for GPU idle",
            ExitStep::DropSurfaces => "drop surfaces",
            ExitStep::DropGpuResources => "drop renderers and GPU resources",
            ExitStep::DropDevice => "drop device",
            ExitStep::SaveCaches => "save caches",
        }
    }
}

/// Budgets and the last-resort watchdog of the clean exit. Optional resource; the defaults
/// apply without it.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct CleanExitSettings {
    /// Longest wait for the GPU to go idle ([`ExitStep::WaitGpuIdle`]). Default 1 s.
    pub gpu_idle_timeout: Duration,
    /// Longest wait for the device to be destroyed ([`ExitStep::DropDevice`]); the drop runs on
    /// a helper thread, and after this the sequence goes on without it. Default 1 s.
    pub device_drop_timeout: Duration,
    /// Ends the process this long after the clean exit starts if it is still running then
    /// (including the exit handlers after `main` returns), without running exit handlers.
    /// `None` (default): no watchdog.
    pub watchdog: Option<Duration>,
    /// Exit code the watchdog and [`CleanExitSettings::world_drop_deadline`] end the process with:
    /// the teardown did not finish, so it is a failure (ADR-11044; `0` there is replaced by
    /// [`crate::FAST_EXIT_DEADLINE_CODE`]). Default [`crate::FAST_EXIT_DEADLINE_CODE`] (5).
    pub watchdog_exit_code: i32,
    /// Hide every OS window as soon as the clean exit starts, right after leaving fullscreen
    /// (ADR-11044; ADR-10973 hid them after the swapchains dropped), so the quit looks done at once.
    /// Hiding alone does not keep the window responsive: Windows marks a window hung when its
    /// thread has not pumped messages for about five seconds, and a hidden window is still that
    /// window. The desktop runner therefore drops the window handles after the surfaces and pumps
    /// destruction before the GPU teardown (ADR-16433). [`run_clean_exit`] still drops the handles
    /// after the last step. Default true.
    pub hide_windows: bool,
    /// One drop of the world's teardown ([`ExitStep::DropGpuResources`]) still running after this
    /// long is named in a warning while it runs (ADR-10973). Default 500 ms.
    pub slow_drop_warning: Duration,
    /// Opt-in (ADR-11044): at the end of the process (the platform runner's exit, not a direct
    /// [`run_clean_exit`] call), a world teardown still running this long after it started ends
    /// the process as a deliberate exit with [`CleanExitSettings::watchdog_exit_code`], a failure
    /// code (ADR-10973). The drop it interrupts may be writing user data (a save, a recording's
    /// flush), and the device drop and the cache save of the later steps are skipped. `None`
    /// (default): the teardown runs to its end; the windows are hidden from the start anyway.
    pub world_drop_deadline: Option<Duration>,
    /// How long the exit waits for a pipeline compile in flight (the warm queue's and the
    /// material-graph workers', ADR-10990) before it abandons it: a compile cannot be interrupted,
    /// takes seconds on a DX12 cold start, and its result is not needed once the app quits. The
    /// background-work step stops waiting for it after this, the device step does not join it,
    /// and the end of the process ends it as a deliberate exit (no exit handlers run beside a
    /// thread in the driver) instead of waiting. Its cache writes are atomic, so nothing
    /// half-written is left. Default 500 ms.
    pub compile_wait: Duration,
    /// Opt-in (ADR-16433): after the last present, do not destroy GPU resources or the device.
    /// The world's own destructors still run, so a save and the log flush are not skipped. Native
    /// GPU objects are leaked, and the device (including its memory allocator) is forgotten, so
    /// the allocator does not free memory that those objects still name. The operating system
    /// reclaims the device when the process exits. Default false. This does not end the process;
    /// the host returns from its main so that reclaim runs. Leaving the flag set and continuing
    /// to render leaks the old device until the process does exit.
    pub skip_gpu_teardown: bool,
}

impl Default for CleanExitSettings {
    fn default() -> Self {
        Self {
            gpu_idle_timeout: Duration::from_secs(1),
            device_drop_timeout: Duration::from_secs(1),
            watchdog: None,
            watchdog_exit_code: crate::FAST_EXIT_DEADLINE_CODE,
            hide_windows: true,
            slow_drop_warning: Duration::from_millis(500),
            world_drop_deadline: None,
            compile_wait: DEFAULT_COMPILE_WAIT,
            skip_gpu_teardown: false,
        }
    }
}

/// Default [`CleanExitSettings::compile_wait`].
pub const DEFAULT_COMPILE_WAIT: Duration = Duration::from_millis(500);

/// `gpu_shutdown` span stage: swapchain release.
pub const GPU_STAGE_SURFACE: &str = "surface";
/// `gpu_shutdown` span stage: pipelines and bind groups.
pub const GPU_STAGE_PIPELINES: &str = "pipelines";
/// `gpu_shutdown` span stage: buffers, textures and the other allocations they keep alive.
pub const GPU_STAGE_BUFFERS: &str = "buffers/textures";
/// `gpu_shutdown` span stage: device and queue teardown.
pub const GPU_STAGE_DEVICE: &str = "device/queue";

/// The four shutdown stages, in the order the desktop runner reaches them.
pub const GPU_SHUTDOWN_STAGES: [&str; 4] = [
    GPU_STAGE_SURFACE,
    GPU_STAGE_PIPELINES,
    GPU_STAGE_BUFFERS,
    GPU_STAGE_DEVICE,
];

static STAGE_CAPTURE: AtomicBool = AtomicBool::new(false);
static STAGE_CAPTURED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
static STAGE_CAPTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

std::thread_local! {
    /// This thread opted into the live [`StageCapture`]. A helper copies the event-loop
    /// thread's value; other threads stay out, so a parallel test cannot append.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static STAGE_RECORD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread records shutdown stage names into the live [`StageCapture`].
#[must_use]
pub fn shutdown_stage_recording() -> bool {
    STAGE_RECORD.with(std::cell::Cell::get)
}

/// Opts this thread into or out of the live [`StageCapture`]. The renderer-drop helper copies
/// the event-loop thread's [`shutdown_stage_recording`] so its stages are recorded and a
/// parallel test's drop is not.
pub fn set_shutdown_stage_recording(on: bool) {
    STAGE_RECORD.with(|cell| cell.set(on));
}

/// Records GPU shutdown stage names while it is alive. One capture at a time; a second
/// [`StageCapture::start`] waits. Stage timing is logged either way.
pub struct StageCapture {
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl StageCapture {
    /// Clears the capture and starts recording stage names on this thread.
    pub fn start() -> Self {
        let guard = STAGE_CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        STAGE_CAPTURED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        STAGE_CAPTURE.store(true, Ordering::Release);
        set_shutdown_stage_recording(true);
        Self { _guard: guard }
    }

    /// Stage names recorded since [`StageCapture::start`], in enter order.
    pub fn names(&self) -> Vec<&'static str> {
        STAGE_CAPTURED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Drop for StageCapture {
    fn drop(&mut self) {
        set_shutdown_stage_recording(false);
        STAGE_CAPTURE.store(false, Ordering::Release);
        STAGE_CAPTURED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

fn note_stage(stage: &'static str) {
    // The flag alone is process-wide. Recording follows the thread that opened the capture
    // and the helper that copied that choice, so another test's drop does not append.
    if STAGE_CAPTURE.load(Ordering::Acquire) && shutdown_stage_recording() {
        STAGE_CAPTURED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(stage);
    }
}

/// Times one GPU shutdown stage. Entering it opens an info span named `gpu_shutdown` with the
/// field `stage`, and dropping it logs `regia exit: gpu stage <name> took <ms> ms`.
pub struct GpuStageTimer {
    stage: &'static str,
    start: Instant,
    _span: tracing::span::EnteredSpan,
}

impl GpuStageTimer {
    /// Starts the stage. Hold the timer across the work it names.
    #[must_use]
    pub fn enter(stage: &'static str) -> Self {
        note_stage(stage);
        let span = tracing::info_span!(target: "regia_platform", "gpu_shutdown", stage).entered();
        Self {
            stage,
            start: Instant::now(),
            _span: span,
        }
    }
}

impl Drop for GpuStageTimer {
    fn drop(&mut self) {
        let ms = self.start.elapsed().as_secs_f64() * 1e3;
        tracing::info!(
            target: "regia_platform",
            "regia exit: gpu stage {} took {ms:.1} ms",
            self.stage
        );
    }
}

impl CleanExitSettings {
    /// The time `step` may take before the sequence logs it as over budget.
    #[must_use]
    pub fn budget(&self, step: ExitStep) -> Duration {
        const SLACK: Duration = Duration::from_millis(250);
        match step {
            // The warm queue waits up to `compile_wait` for a job in a compile (ADR-10990).
            ExitStep::StopBackgroundWork => self.compile_wait + SLACK,
            ExitStep::LeaveFullscreen => Duration::from_millis(250),
            ExitStep::WaitGpuIdle => self.gpu_idle_timeout + SLACK,
            ExitStep::DropSurfaces => Duration::from_millis(500),
            ExitStep::DropGpuResources => Duration::from_secs(1),
            ExitStep::DropDevice => self.device_drop_timeout + SLACK,
            ExitStep::SaveCaches => Duration::from_millis(500),
        }
    }
}

/// One exit hook: runs during its [`ExitStep`] with the app's world.
pub type ExitHook = Box<dyn FnMut(&mut World) + Send + Sync>;

/// What engine crates run during the clean exit, by step, in the order added. The renderer
/// adds its warm-queue stop, GPU idle wait, device drop and pipeline-cache save here.
///
/// A hook that keeps something alive past [`ExitStep::DropGpuResources`] (the world is cleared
/// there) moves it into its own state first, as the renderer does with its device.
#[derive(Resource, Default)]
pub struct ExitHooks {
    hooks: Vec<(ExitStep, &'static str, ExitHook)>,
    done: Vec<DoneHook>,
    /// The fast exit's flush job builders (`ExitHooks::add_flush`, ADR-8833).
    pub(crate) flush: Vec<(&'static str, crate::fast_exit::FlushHook)>,
    /// The fast exit's hide hooks (`ExitHooks::on_fast_hide`, ADR-8833).
    pub(crate) fast_hide: Vec<(&'static str, crate::fast_exit::FastHideHook)>,
}

/// A callback run once the whole sequence has finished, with its report (no world: it is gone).
pub type DoneHook = Box<dyn FnOnce(&CleanExitReport) + Send + Sync>;

impl ExitHooks {
    /// Adds `hook` to `step`; `name` appears in the exit log.
    pub fn add(
        &mut self,
        step: ExitStep,
        name: &'static str,
        hook: impl FnMut(&mut World) + Send + Sync + 'static,
    ) -> &mut Self {
        self.hooks.push((step, name, Box::new(hook)));
        self
    }

    /// Adds `hook`, run once after the last step with the sequence's report. The world is
    /// already cleared then: the hook keeps what it needs in its own state. Telemetry uses it for
    /// `quit_done` and the final step timings in `summary.json`.
    pub fn on_done(&mut self, hook: impl FnOnce(&CleanExitReport) + Send + Sync + 'static) -> &mut Self {
        self.done.push(Box::new(hook));
        self
    }

    /// Number of hooks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    /// No hooks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }
}

/// How long one step took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStepTiming {
    /// The step.
    pub step: ExitStep,
    /// How long it took.
    pub elapsed: Duration,
    /// Its budget ([`CleanExitSettings::budget`]).
    pub budget: Duration,
}

impl ExitStepTiming {
    /// The step took longer than its budget.
    #[must_use]
    pub fn over_budget(&self) -> bool {
        self.elapsed > self.budget
    }
}

/// What [`run_clean_exit`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanExitReport {
    /// Every step, in the order it ran.
    pub steps: Vec<ExitStepTiming>,
    /// Fullscreen windows sent back to windowed.
    pub left_fullscreen: usize,
    /// Entities despawned when the world was cleared (bevy stores resources as entities: they
    /// count too).
    pub entities_dropped: usize,
    /// The whole sequence.
    pub total: Duration,
    /// OS windows hidden when the exit started ([`CleanExitSettings::hide_windows`]).
    pub windows_hidden: usize,
    /// The slowest drops of the world's teardown, slowest first (at most
    /// [`SLOW_DROPS_KEPT`]): the resource's type name, or `entities and non-send data` for the
    /// rest of the world, and its time (ADR-10973).
    pub slow_drops: Vec<(String, Duration)>,
}

/// How many drops [`CleanExitReport::slow_drops`] keeps.
pub const SLOW_DROPS_KEPT: usize = 4;

/// The name [`CleanExitReport::slow_drops`] gives the final drop of the world (its entities and
/// non-send data, after every resource went one by one).
pub const WORLD_REST_DROP: &str = "entities and non-send data";

/// A window that can leave fullscreen (the winit window; a mock in tests).
pub trait FullscreenWindow {
    /// The window is fullscreen (any kind).
    fn is_fullscreen(&self) -> bool;
    /// Back to windowed.
    fn leave_fullscreen(&self);
}

impl FullscreenWindow for winit::window::Window {
    fn is_fullscreen(&self) -> bool {
        self.fullscreen().is_some()
    }

    fn leave_fullscreen(&self) {
        self.set_fullscreen(None);
    }
}

/// Sends every fullscreen window in `windows` back to windowed; returns how many were.
pub fn leave_fullscreen<'a>(windows: impl IntoIterator<Item = &'a dyn FullscreenWindow>) -> usize {
    let mut n = 0;
    for window in windows {
        if window.is_fullscreen() {
            window.leave_fullscreen();
            n += 1;
        }
    }
    n
}

/// Asks the app to exit through the clean exit: writes [`AppExit::Success`], so the app exits at
/// the end of this frame and the runner runs [`run_clean_exit`]. Unlike [`crate::request_quit`]
/// it does not go through [`crate::ClosePolicy`]: the host has decided. Writing `AppExit` or
/// closing the primary window takes the same path; this call adds a log line and is the one
/// entry point to document for hosts.
pub fn request_clean_exit(world: &mut World) {
    let settings = world
        .get_resource::<CleanExitSettings>()
        .cloned()
        .unwrap_or_default();
    crate::lifeline::begin_exit(world, settings.watchdog, settings.watchdog_exit_code);
    tracing::info!(target: "regia_platform", "regia exit: clean exit requested");
    world.write_message(AppExit::Success);
}

/// The steps of the clean exit that have finished so far in this process, with their durations in
/// milliseconds (cleared when [`run_clean_exit`] starts). An exit hook reads it to report the
/// steps before its own (telemetry's `quit_done`).
#[must_use]
pub fn clean_exit_progress() -> Vec<(ExitStep, f64)> {
    PROGRESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

static PROGRESS: std::sync::Mutex<Vec<(ExitStep, f64)>> = std::sync::Mutex::new(Vec::new());

/// The `regia::exit` event's `data`: every step's time and budget, as JSON text (the platform
/// crate has no JSON dependency; the numbers and names need no escaping).
fn exit_data_json(report: &CleanExitReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(512);
    let _ = write!(
        out,
        "{{\"total_ms\":{:.1},\"left_fullscreen\":{},\"windows_hidden\":{},\"entities_dropped\":{},\"slow_drops\":[",
        report.total.as_secs_f64() * 1e3,
        report.left_fullscreen,
        report.windows_hidden,
        report.entities_dropped
    );
    for (i, (name, elapsed)) in report.slow_drops.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"name\":\"");
        // Type names hold `::`, `<`, `>`, `,` and spaces; escape the JSON specials anyway.
        for c in name.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                c if u32::from(c) < 0x20 => {
                    let _ = write!(out, "\\u{:04x}", u32::from(c));
                }
                c => out.push(c),
            }
        }
        let _ = write!(out, "\",\"ms\":{:.1}}}", elapsed.as_secs_f64() * 1e3);
    }
    out.push_str("],\"steps\":[");
    for (i, t) in report.steps.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"step\":\"{}\",\"ms\":{:.1},\"budget_ms\":{},\"over_budget\":{}}}",
            t.step.name(),
            t.elapsed.as_secs_f64() * 1e3,
            t.budget.as_millis(),
            t.over_budget()
        );
    }
    out.push_str("]}");
    out
}

/// Runs the clean exit on `app`: the [`ExitStep`]s in order, `transitions` (normally
/// [`crate::LifecycleTracker::exiting`]'s) during [`ExitStep::DropSurfaces`]. The platform runner
/// calls it from winit's `exiting`; a custom runner calls it once its loop has ended. The world is
/// empty afterwards; drop the app.
///
/// Logs `regia exit: <step> took <ms> ms` per step and `regia exit: done in <ms> ms`.
///
/// Call it on the thread that runs the app's updates (its non-send data belongs to it). A world
/// teardown past [`CleanExitSettings::world_drop_deadline`] is only named in the log here; the
/// platform runner's exit, which ends the process, also ends it then.
pub fn run_clean_exit(app: &mut App, transitions: &[LifecycleEvent]) -> CleanExitReport {
    run_clean_exit_with(app, transitions, StuckDrop::Warn)
}

/// The platform runner's clean exit: [`run_clean_exit`], and, when the host set
/// [`CleanExitSettings::world_drop_deadline`], the process ends with a failure code when the
/// world's teardown passes it.
pub(crate) fn run_clean_exit_at_process_end(
    app: &mut App,
    transitions: &[LifecycleEvent],
) -> CleanExitReport {
    run_clean_exit_with(app, transitions, StuckDrop::EndProcess)
}

/// A test's stand-in for the end of the process: called with the drop running at the deadline
/// and its time so far.
#[cfg(test)]
type StuckCall = Box<dyn FnOnce(&str, Duration) + Send>;

/// What the world teardown's watch does when the teardown passes its deadline.
enum StuckDrop {
    /// Log it (in-process callers: a test, a custom host).
    Warn,
    /// Log it, then end the process (the platform runner, at the end of the process).
    EndProcess,
    /// Tests: called with the drop running at the deadline and its time so far.
    #[cfg(test)]
    Call(StuckCall),
}

/// The clean exit paused after the surfaces, with the OS windows already dropped (ADR-16433).
/// [`finish_clean_exit`] runs the GPU teardown. The desktop runner holds this while the event
/// loop pumps window destruction, so that teardown does not run on a thread that still owns a window.
pub(crate) struct CleanExitResume {
    job: ExitJob,
}

struct ExitJob {
    start: Instant,
    settings: CleanExitSettings,
    hooks: ExitHooks,
    report: CleanExitReport,
    stuck: Option<StuckDrop>,
    prepared: bool,
}

impl ExitJob {
    fn fresh(stuck: StuckDrop) -> Self {
        Self {
            start: Instant::now(),
            settings: CleanExitSettings::default(),
            hooks: ExitHooks::default(),
            report: CleanExitReport::default(),
            stuck: Some(stuck),
            prepared: false,
        }
    }
}

enum Drive {
    Done(CleanExitReport),
    // The resume owns the rest of the exit job. Boxed so this variant does not set the enum's size.
    Paused(Box<CleanExitResume>),
}

fn run_clean_exit_with(app: &mut App, transitions: &[LifecycleEvent], stuck: StuckDrop) -> CleanExitReport {
    match drive(app, transitions, ExitJob::fresh(stuck), false) {
        Drive::Done(report) => report,
        Drive::Paused(resume) => finish_clean_exit(app, *resume),
    }
}

/// Drops the OS windows after [`ExitStep::DropSurfaces`] and returns the rest of the exit.
/// The caller pumps the event loop, then [`finish_clean_exit`]. User-data resources are still
/// in the world: only the window handles are gone.
pub(crate) fn release_os_windows(app: &mut App, transitions: &[LifecycleEvent]) -> CleanExitResume {
    match drive(app, transitions, ExitJob::fresh(StuckDrop::Warn), true) {
        Drive::Paused(resume) => *resume,
        Drive::Done(report) => CleanExitResume {
            job: ExitJob {
                start: Instant::now(),
                settings: CleanExitSettings::default(),
                hooks: ExitHooks::default(),
                report,
                stuck: None,
                prepared: true,
            },
        },
    }
}

/// Runs the steps a [`release_os_windows`] pause left: GPU resources, the device and the cache save.
pub(crate) fn finish_clean_exit(app: &mut App, resume: CleanExitResume) -> CleanExitReport {
    if resume.job.report.steps.len() == ExitStep::ALL.len() {
        return resume.job.report;
    }
    match drive(app, &[], resume.job, false) {
        Drive::Done(report) => report,
        Drive::Paused(resume) => resume.job.report,
    }
}

fn drop_os_windows(app: &mut App) {
    let world = app.world_mut();
    let _ = world.remove_resource::<WindowHandles>();
    let _ = world.remove_resource::<DisplayHandle>();
}

fn drive(app: &mut App, transitions: &[LifecycleEvent], mut job: ExitJob, release_windows: bool) -> Drive {
    if !job.prepared {
        job.settings = app
            .world()
            .get_resource::<CleanExitSettings>()
            .cloned()
            .unwrap_or_default();
        PROGRESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        tracing::info!(target: "regia_platform", "regia exit: clean exit started");
        crate::lifeline::begin_exit(
            app.world(),
            job.settings.watchdog,
            job.settings.watchdog_exit_code,
        );
        if let Some(deadline) = job.settings.watchdog {
            // The handle is dropped, never disarmed: the watchdog also covers the exit handlers.
            let _ = arm_exit_watchdog(deadline, interrupted_exit_code(job.settings.watchdog_exit_code));
        }
        // Pipeline compiles in flight are not waited for past this (ADR-10990).
        crate::gpu_worker_registry::abandon_compiles_at_exit(job.settings.compile_wait);
        job.hooks = app.world_mut().remove_resource::<ExitHooks>().unwrap_or_default();
        app.world_mut().insert_resource(CleanExitInProgress);
        // Off screen at once (ADR-11044): back to windowed first (a fullscreen window must not lose
        // its swapchain or its visibility while fullscreen), then hidden; the steps below may take
        // seconds and are not interrupted.
        if let Some(handles) = app.world().get_resource::<WindowHandles>() {
            let windows: Vec<&winit::window::Window> = handles.iter().map(|(_, w)| &**w).collect();
            let (left, how) = leave_fullscreen_and_hide(&windows, job.settings.hide_windows);
            job.report.left_fullscreen += left;
            job.report.windows_hidden = how.len();
            if !how.is_empty() {
                tracing::info!(
                    target: "regia_platform",
                    "regia exit: {} window(s) hidden [{}]",
                    how.len(),
                    how.join(", ")
                );
            }
        }
        job.prepared = true;
    }
    let settings = job.settings.clone();
    // Kept only on the full path. The release path drops them before the GPU teardown.
    let mut kept_windows: Option<(Option<WindowHandles>, Option<DisplayHandle>)> = None;
    for step in ExitStep::ALL {
        if job.report.steps.iter().any(|timing| timing.step == step) {
            continue;
        }
        let t = Instant::now();
        let _surface = (step == ExitStep::DropSurfaces).then(|| GpuStageTimer::enter(GPU_STAGE_SURFACE));
        match step {
            ExitStep::LeaveFullscreen => {
                if let Some(handles) = app.world().get_resource::<WindowHandles>() {
                    job.report.left_fullscreen +=
                        leave_fullscreen(handles.iter().map(|(_, w)| &**w as &dyn FullscreenWindow));
                }
            }
            ExitStep::DropSurfaces => {
                for &event in transitions {
                    apply_transition(app, event);
                }
            }
            _ => {}
        }
        for (_, name, hook) in job.hooks.hooks.iter_mut().filter(|(s, _, _)| *s == step) {
            let th = Instant::now();
            hook(app.world_mut());
            tracing::debug!(
                target: "regia_platform",
                "regia exit: {} / {name}: {:.1} ms",
                step.label(),
                th.elapsed().as_secs_f64() * 1e3
            );
        }
        if step == ExitStep::DropGpuResources {
            let world = app.world_mut();
            kept_windows = Some((
                world.remove_resource::<WindowHandles>(),
                world.remove_resource::<DisplayHandle>(),
            ));
            job.report.entities_dropped = world.query::<Entity>().iter(world).count();
            // The whole world goes, replaced by an empty one (`World::clear_all` would leave
            // bevy's resource cache pointing at despawned entities): its resources one by one,
            // timed and watched, then the rest. Non-send data drops here, on the event-loop
            // thread.
            let taken = std::mem::take(world);
            let watch = DropWatch::start(&settings, job.stuck.take().unwrap_or(StuckDrop::Warn));
            job.report.slow_drops = drop_world_timed(taken, &watch);
            watch.finish();
            // The later steps' hooks still read their budgets.
            world.insert_resource(settings.clone());
        }
        let timing = ExitStepTiming {
            step,
            elapsed: t.elapsed(),
            budget: settings.budget(step),
        };
        let ms = timing.elapsed.as_secs_f64() * 1e3;
        if timing.over_budget() {
            tracing::warn!(
                target: "regia_platform",
                "regia exit: {} took {ms:.1} ms, over its {} ms budget; continuing",
                step.label(),
                timing.budget.as_millis()
            );
        } else {
            tracing::info!(target: "regia_platform", "regia exit: {} took {ms:.1} ms", step.label());
        }
        PROGRESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((step, ms));
        job.report.steps.push(timing);
        if release_windows && step == ExitStep::DropSurfaces {
            drop(_surface);
            drop_os_windows(app);
            tracing::info!(
                target: "regia_platform",
                "regia exit: OS windows released; GPU teardown waits for the event loop to pump destruction"
            );
            return Drive::Paused(Box::new(CleanExitResume { job }));
        }
    }
    drop(kept_windows);
    job.report.total = job.start.elapsed();
    let slowest: Vec<String> = job
        .report
        .slow_drops
        .iter()
        .map(|(name, t)| format!("{name} {:.1} ms", t.as_secs_f64() * 1e3))
        .collect();
    tracing::info!(
        target: "regia_platform",
        "regia exit: done in {:.1} ms ({} fullscreen window(s) restored, {} window(s) hidden, {} entities dropped; slowest drops: {})",
        job.report.total.as_secs_f64() * 1e3,
        job.report.left_fullscreen,
        job.report.windows_hidden,
        job.report.entities_dropped,
        if slowest.is_empty() { "-".to_owned() } else { slowest.join(", ") }
    );
    let data = exit_data_json(&job.report);
    tracing::info!(
        target: "regia::exit",
        total_ms = job.report.total.as_secs_f64() * 1e3,
        data = %data,
        "regia exit: {:.0} ms ({} steps)",
        job.report.total.as_secs_f64() * 1e3,
        job.report.steps.len()
    );
    for hook in job.hooks.done.drain(..) {
        hook(&job.report);
    }
    Drive::Done(job.report)
}

/// The start of the clean exit (ADR-11044): every fullscreen window in `windows` goes back to
/// windowed, then, with `hide`, every window is hidden. Returns how many left fullscreen and how
/// each hide went, in order.
fn leave_fullscreen_and_hide<W: FullscreenWindow + crate::fast_exit::HideableWindow>(
    windows: &[&W],
    hide: bool,
) -> (usize, Vec<&'static str>) {
    let left = leave_fullscreen(windows.iter().map(|w| *w as &dyn FullscreenWindow));
    let how = if hide {
        crate::fast_exit::hide_windows(
            windows
                .iter()
                .map(|w| *w as &dyn crate::fast_exit::HideableWindow),
        )
    } else {
        Vec::new()
    };
    (left, how)
}

/// The exit code an interrupted teardown ends the process with: `code`, or
/// [`crate::FAST_EXIT_DEADLINE_CODE`] when `code` would report success (ADR-11044).
pub(crate) fn interrupted_exit_code(code: i32) -> i32 {
    if code == 0 {
        crate::FAST_EXIT_DEADLINE_CODE
    } else {
        code
    }
}

/// A resource's name for the drop log: the name [`regia_app::App`] noted, its reflected type
/// path, the ECS's debug name, or `resource #<index>`.
fn resource_name(world: &World, id: ComponentId) -> String {
    let Some(info) = world.components().get_info(id) else {
        return format!("resource #{}", id.index());
    };
    if let Some(type_id) = info.type_id() {
        if let Some(name) = regia_app::resource_type_name(type_id) {
            return name.to_owned();
        }
        if let Some(registry) = world.get_resource::<regia_ecs::reflect::AppTypeRegistry>()
            && let Some(type_info) = registry.read().get_type_info(type_id)
        {
            return type_info.type_path().to_owned();
        }
    }
    let name = info.name().to_string();
    // Without the ECS's debug names this is a placeholder in angle brackets.
    if name.is_empty() || name.starts_with('<') {
        format!("resource #{}", id.index())
    } else {
        name
    }
}

/// Drops `world` as the clean exit's `DropGpuResources` step does (each resource timed and
/// watched), ending the process with a failure code when the teardown passes
/// [`CleanExitSettings::world_drop_deadline`] (a stage change, ADR-11184). Returns the slowest
/// drops, slowest first.
pub(crate) fn drop_world_with_deadline(
    world: World,
    settings: &CleanExitSettings,
) -> Vec<(String, Duration)> {
    let watch = DropWatch::start(settings, StuckDrop::EndProcess);
    let slow = drop_world_timed(world, &watch);
    watch.finish();
    slow
}

/// Drops `world`: every resource on its own, timed and announced to `watch`, then the rest (the
/// entities and the non-send data) as [`WORLD_REST_DROP`]. Returns the slowest drops, slowest
/// first (at most [`SLOW_DROPS_KEPT`]).
fn drop_world_timed(mut world: World, watch: &DropWatch) -> Vec<(String, Duration)> {
    let resources: Vec<(ComponentId, String)> = world
        .iter_resources()
        .map(|(id, _, _)| id)
        .collect::<Vec<_>>()
        .into_iter()
        .map(|id| (id, resource_name(&world, id)))
        .collect();
    let mut times = Vec::with_capacity(resources.len() + 1);
    for (id, name) in resources {
        watch.begin(&name);
        let t = Instant::now();
        world.remove_resource_by_id(id);
        times.push((name, t.elapsed()));
    }
    watch.begin(WORLD_REST_DROP);
    let t = Instant::now();
    drop(world);
    times.push((WORLD_REST_DROP.to_owned(), t.elapsed()));
    watch.end();
    times.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
    times.truncate(SLOW_DROPS_KEPT);
    times
}

/// The drop the world's teardown is in, shared with its watch thread.
#[derive(Default)]
struct DropState {
    /// The running drop: its sequence number, name and start.
    current: Option<(u64, String, Instant)>,
    next: u64,
    finished: bool,
}

#[derive(Default)]
struct DropShared {
    state: std::sync::Mutex<DropState>,
    changed: std::sync::Condvar,
}

impl DropShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, DropState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Watches the world's teardown from a helper thread (ADR-10973): names a drop that runs past
/// [`CleanExitSettings::slow_drop_warning`] while it runs, and acts on a teardown still running at
/// [`CleanExitSettings::world_drop_deadline`]. Without a thread (none could start) the teardown
/// is only timed.
struct DropWatch {
    shared: Arc<DropShared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DropWatch {
    fn start(settings: &CleanExitSettings, stuck: StuckDrop) -> Self {
        let shared = Arc::new(DropShared::default());
        let theirs = shared.clone();
        let warn_after = settings.slow_drop_warning;
        let deadline = settings.world_drop_deadline;
        let code = settings.watchdog_exit_code;
        let started = Instant::now();
        let thread = std::thread::Builder::new()
            .name("regia-exit-drop-watch".into())
            .spawn(move || {
                crate::stack_sampling::protect_current_thread();
                watch_drops(&theirs, started, warn_after, deadline, code, stuck)
            });
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(err) => {
                tracing::warn!(target: "regia_platform", "regia exit: no drop watch ({err}); the teardown is only timed");
                None
            }
        };
        Self { shared, thread }
    }

    /// A drop named `name` starts now.
    fn begin(&self, name: &str) {
        let mut state = self.shared.lock();
        let seq = state.next;
        state.next += 1;
        state.current = Some((seq, name.to_owned(), Instant::now()));
        self.shared.changed.notify_all();
    }

    /// No drop is running.
    fn end(&self) {
        self.shared.lock().current = None;
    }

    /// The teardown is over: the watch thread ends.
    fn finish(mut self) {
        self.shared.lock().finished = true;
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The watch thread's loop (see [`DropWatch`]).
fn watch_drops(
    shared: &DropShared,
    started: Instant,
    warn_after: Duration,
    deadline: Option<Duration>,
    code: i32,
    stuck: StuckDrop,
) {
    let deadline_at = deadline.and_then(|d| started.checked_add(d));
    let mut stuck = Some(stuck);
    let mut warned: Option<u64> = None;
    let mut state = shared.lock();
    loop {
        if state.finished {
            return;
        }
        let now = Instant::now();
        let mut wake: Option<Instant> = None;
        if let Some((seq, name, since)) = &state.current
            && warned != Some(*seq)
        {
            match since.checked_add(warn_after) {
                Some(at) if now >= at => {
                    tracing::warn!(
                        target: "regia_platform",
                        "regia exit: still dropping {name} after {:.0} ms (the exit waits for it)",
                        since.elapsed().as_secs_f64() * 1e3
                    );
                    warned = Some(*seq);
                }
                Some(at) => wake = Some(at),
                None => {}
            }
        }
        if let Some(at) = deadline_at
            && stuck.is_some()
        {
            // Past the deadline it acts inside the next drop that runs (between two drops the
            // teardown is moving; the next `begin` wakes this thread).
            if now >= at
                && let Some((_, name, since)) = state.current.as_ref()
            {
                let (name, ran) = (name.clone(), since.elapsed());
                drop(state);
                if let Some(action) = stuck.take() {
                    world_drop_stuck(action, &name, ran, started.elapsed(), code);
                }
                state = shared.lock();
                continue;
            }
            if now < at {
                wake = Some(wake.map_or(at, |w| w.min(at)));
            }
        }
        state = match wake {
            Some(at) => {
                shared
                    .changed
                    .wait_timeout(state, at.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0
            }
            None => shared
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        };
    }
}

/// The world's teardown passed [`CleanExitSettings::world_drop_deadline`], inside the drop of
/// `name` (running for `ran`).
fn world_drop_stuck(action: StuckDrop, name: &str, ran: Duration, total: Duration, code: i32) {
    tracing::warn!(
        target: "regia_platform",
        "regia exit: the world's teardown is still running after {:.0} ms, in the drop of {name} ({:.0} ms so far)",
        total.as_secs_f64() * 1e3,
        ran.as_secs_f64() * 1e3
    );
    match action {
        StuckDrop::Warn => {}
        StuckDrop::EndProcess => {
            // The interrupted drop may be writing user data: never a success code (ADR-11044).
            let code = interrupted_exit_code(code);
            tracing::warn!(
                target: "regia_platform",
                "regia exit: ending the process with failure code {code} without the rest of the teardown \
                 (CleanExitSettings::world_drop_deadline, ADR-10973, ADR-11044)"
            );
            crate::begin_deliberate_exit(code);
            // Begun: no wait for GPU workers (the immediate exit runs no exit handler under them),
            // stdio flushed, then `_exit` / `TerminateProcess`.
            crate::finish_deliberate_exit(|| {});
        }
        #[cfg(test)]
        StuckDrop::Call(call) => call(name, ran),
    }
}

/// A last-resort exit timer ([`arm_exit_watchdog`]). Dropping the handle leaves it armed.
#[derive(Debug, Clone)]
pub struct ExitWatchdog {
    disarmed: Arc<AtomicBool>,
}

impl ExitWatchdog {
    /// The watchdog will not fire.
    pub fn disarm(&self) {
        self.disarmed.store(true, Ordering::Release);
    }
}

/// The watchdog thread's wait: `false` when `flag` (disarmed) is set before `deadline`, or during
/// `grace`, which runs once the deadline has passed (the message and a short pause before the
/// exit). A disarm in the grace used to be ignored (audit v033b).
fn watchdog_should_fire(flag: &AtomicBool, deadline: Duration, grace: impl FnOnce()) -> bool {
    // A deadline too large for `Instant` waits in slices until disarmed.
    let until = Instant::now().checked_add(deadline);
    loop {
        if flag.load(Ordering::Acquire) {
            return false;
        }
        let left = until.map_or(Duration::MAX, |u| u.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
    grace();
    !flag.load(Ordering::Acquire)
}

/// Ends the process with `code` after `deadline` unless disarmed, without running exit handlers
/// (`_exit` on Linux and Android, `TerminateProcess` on Windows): the last resort when a driver
/// blocks in a destructor or an exit handler. Arm it when the quit starts; it keeps running
/// after `main` returns, so it covers the process's exit handlers too.
pub fn arm_exit_watchdog(deadline: Duration, code: i32) -> ExitWatchdog {
    let disarmed = Arc::new(AtomicBool::new(false));
    let flag = disarmed.clone();
    let spawned = std::thread::Builder::new()
        .name("regia-exit-wd".into())
        .spawn(move || {
            crate::stack_sampling::protect_current_thread();
            let fire = watchdog_should_fire(&flag, deadline, || {
                // The diagnostic goes out on its own thread: a blocked stderr must not stop the exit.
                let _ = std::thread::Builder::new()
                    .name("regia-exit-wd-msg".into())
                    .spawn(move || {
                        eprintln!(
                            "regia exit: watchdog fired after {deadline:?}; ending the process (code {code})"
                        );
                    });
                std::thread::sleep(Duration::from_millis(200));
            });
            if fire {
                // The log's queued console lines and file tail, briefly: something is already
                // stuck (v08-po-windows-log-flush).
                regia_core::log::flush_within(regia_core::log::CONSOLE_FLUSH_TIMEOUT);
                crate::platform::exit_immediately(code)
            }
        });
    match spawned {
        Ok(_) => tracing::info!(target: "regia_platform", "regia exit: watchdog armed ({deadline:?})"),
        Err(err) => {
            tracing::warn!(target: "regia_platform", "regia exit: cannot start the watchdog: {err}")
        }
    }
    ExitWatchdog { disarmed }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Mutex;

    use super::*;
    use crate::lifecycle::AppLifecycle;

    #[test]
    fn an_unrepresentable_watchdog_deadline_does_not_overflow() {
        assert!(Instant::now().checked_add(Duration::MAX).is_none());
        // Arming with it must not panic the watchdog thread; disarming stops it.
        let watchdog = arm_exit_watchdog(Duration::MAX, 0);
        watchdog.disarm();
    }

    type Log = Arc<Mutex<Vec<String>>>;

    fn push(log: &Log, line: &str) {
        log.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line.to_owned());
    }

    struct MockWindow {
        fullscreen: Cell<bool>,
        log: Log,
    }

    impl FullscreenWindow for MockWindow {
        fn is_fullscreen(&self) -> bool {
            self.fullscreen.get()
        }
        fn leave_fullscreen(&self) {
            self.fullscreen.set(false);
            push(&self.log, "window left fullscreen");
        }
    }

    #[derive(Resource)]
    struct SurfaceLog(Log);

    #[derive(Resource)]
    struct Gpu(#[allow(dead_code)] Arc<()>);

    fn app(log: &Log) -> App {
        let mut app = App::new();
        app.init_resource::<AppLifecycle>()
            .add_message::<LifecycleEvent>()
            .insert_resource(SurfaceLog(log.clone()));
        // A stand-in for the renderer's surface handling.
        app.add_systems(Lifecycle, |l: Res<AppLifecycle>, s: Res<SurfaceLog>| {
            match l.last_event {
                Some(LifecycleEvent::Suspended) => push(&s.0, "surfaces dropped"),
                Some(LifecycleEvent::WillTerminate) => push(&s.0, "will terminate"),
                _ => {}
            }
        });
        app
    }

    #[test]
    fn fullscreen_is_left_before_the_surfaces_drop_and_steps_run_in_order() {
        let log: Log = Arc::default();
        let mut app = app(&log);
        let gpu = Arc::new(());
        app.insert_resource(Gpu(gpu.clone()));
        let device = Arc::downgrade(&gpu);
        drop(gpu);
        let mut hooks = ExitHooks::default();
        for step in ExitStep::ALL {
            let log = log.clone();
            hooks.add(step, "probe", move |_| push(&log, step.label()));
        }
        let window_log = log.clone();
        hooks.add(ExitStep::LeaveFullscreen, "mock window", move |_| {
            let window = MockWindow {
                fullscreen: Cell::new(true),
                log: window_log.clone(),
            };
            assert_eq!(leave_fullscreen([&window as &dyn FullscreenWindow]), 1);
            assert!(!window.is_fullscreen());
        });
        let in_progress = log.clone();
        hooks.add(ExitStep::DropSurfaces, "in progress", move |world| {
            if world.contains_resource::<CleanExitInProgress>() {
                push(&in_progress, "in progress");
            }
        });
        app.insert_resource(hooks);
        app.world_mut().spawn_empty();

        let report = run_clean_exit(
            &mut app,
            &[LifecycleEvent::Suspended, LifecycleEvent::WillTerminate],
        );

        let steps: Vec<ExitStep> = report.steps.iter().map(|t| t.step).collect();
        assert_eq!(steps, ExitStep::ALL);
        let lines = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let at = |line: &str| {
            lines
                .iter()
                .position(|l| l == line)
                .unwrap_or_else(|| panic!("{line:?} missing from {lines:?}"))
        };
        assert!(at("window left fullscreen") < at("surfaces dropped"), "{lines:?}");
        assert!(at("stop background work") < at("window left fullscreen"));
        assert!(at("window left fullscreen") < at("wait for GPU idle"));
        assert!(at("wait for GPU idle") < at("surfaces dropped"));
        assert!(at("surfaces dropped") < at("will terminate"));
        assert!(at("will terminate") < at("in progress"));
        assert!(at("in progress") < at("drop renderers and GPU resources"));
        assert!(at("drop device") < at("save caches"));
        assert!(report.entities_dropped >= 1, "{report:?}");
        assert!(device.upgrade().is_none(), "the world's GPU stand-in is dropped");
        assert!(
            !app.world().contains_resource::<SurfaceLog>(),
            "the world is cleared"
        );
    }

    #[test]
    fn a_slow_step_is_logged_and_the_sequence_goes_on() {
        let log: Log = Arc::default();
        let mut app = app(&log);
        app.insert_resource(CleanExitSettings {
            gpu_idle_timeout: Duration::ZERO,
            ..CleanExitSettings::default()
        });
        let mut hooks = ExitHooks::default();
        hooks.add(ExitStep::WaitGpuIdle, "slow", |_| {
            std::thread::sleep(Duration::from_millis(300));
        });
        let after = log.clone();
        hooks.add(ExitStep::SaveCaches, "last", move |world| {
            push(&after, "last step ran");
            let kept = world.get_resource::<CleanExitSettings>();
            assert_eq!(
                kept.map(|s| s.gpu_idle_timeout),
                Some(Duration::ZERO),
                "the host's settings survive the clear"
            );
        });
        app.insert_resource(hooks);
        let report = run_clean_exit(&mut app, &[LifecycleEvent::WillTerminate]);
        let idle = report.steps[2];
        assert_eq!(idle.step, ExitStep::WaitGpuIdle);
        assert!(idle.over_budget(), "{idle:?}");
        assert_eq!(report.steps.len(), ExitStep::ALL.len());
        assert!(
            log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|l| l == "last step ran")
        );
    }

    #[test]
    fn leave_fullscreen_touches_only_fullscreen_windows() {
        let log: Log = Arc::default();
        let windowed = MockWindow {
            fullscreen: Cell::new(false),
            log: log.clone(),
        };
        let full = MockWindow {
            fullscreen: Cell::new(true),
            log: log.clone(),
        };
        assert_eq!(
            leave_fullscreen([&windowed as &dyn FullscreenWindow, &full as &dyn FullscreenWindow]),
            1
        );
        assert!(!full.is_fullscreen());
        assert_eq!(log.lock().map(|l| l.len()).unwrap_or(0), 1);
    }

    #[test]
    fn a_disarmed_watchdog_never_fires() {
        let wd = arm_exit_watchdog(Duration::from_millis(100), 7);
        wd.disarm();
        // Wait well past the deadline plus the 200 ms grace (audit-v035-flaky M5: 300 ms ended right
        // at the fire time, so a late-starting watchdog thread fired during a later test instead).
        // A broken disarm ends this test binary with code 7 here, inside this test.
        std::thread::sleep(Duration::from_millis(1500));
        // Still here: the process was not ended.
    }

    /// Audit v033b: a disarm after the deadline but inside the 200 ms grace before the exit was
    /// ignored. The grace here disarms; the watchdog must not fire.
    #[test]
    fn a_disarm_in_the_grace_still_wins() {
        let flag = AtomicBool::new(false);
        assert!(!watchdog_should_fire(&flag, Duration::ZERO, || flag.store(true, Ordering::Release)));
        let armed = AtomicBool::new(false);
        assert!(
            watchdog_should_fire(&armed, Duration::ZERO, || {}),
            "no disarm: it fires"
        );
        let disarmed = AtomicBool::new(true);
        assert!(
            !watchdog_should_fire(&disarmed, Duration::MAX, || {}),
            "disarmed before the deadline"
        );
    }

    #[test]
    fn the_exit_event_data_is_json_with_every_step() {
        let report = CleanExitReport {
            steps: ExitStep::ALL
                .iter()
                .map(|&step| ExitStepTiming {
                    step,
                    elapsed: Duration::from_millis(12),
                    budget: Duration::from_millis(10),
                })
                .collect(),
            left_fullscreen: 1,
            entities_dropped: 5,
            total: Duration::from_millis(90),
            windows_hidden: 2,
            slow_drops: vec![
                ("game::Loader<\"x\">".to_owned(), Duration::from_millis(40)),
                (WORLD_REST_DROP.to_owned(), Duration::from_millis(3)),
            ],
        };
        let text = exit_data_json(&report);
        assert!(text.starts_with("{\"total_ms\":90.0"), "{text}");
        assert!(text.contains("\"windows_hidden\":2,"), "{text}");
        assert!(
            text.contains("\"slow_drops\":[{\"name\":\"game::Loader<\\\"x\\\">\",\"ms\":40.0},{\"name\":\"entities and non-send data\",\"ms\":3.0}]"),
            "{text}"
        );
        assert_eq!(text.matches("\"over_budget\":true").count(), 7, "{text}");
        assert!(text.contains("\"step\":\"drop_device\""), "{text}");
    }

    /// A resource whose drop waits for the test's release, then counts itself dropped. The
    /// release is sent before the world drops (a buffered channel), or by the watch's action.
    #[derive(Resource)]
    struct StuckOnDrop(Mutex<std::sync::mpsc::Receiver<()>>, Arc<AtomicBool>);

    impl Drop for StuckOnDrop {
        fn drop(&mut self) {
            let held = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = held.recv();
            self.1.store(true, Ordering::SeqCst);
        }
    }

    /// The watch's action records the name it was called with.
    fn recording_action(
        named: &Arc<Mutex<Option<String>>>,
        release: std::sync::mpsc::Sender<()>,
    ) -> StuckDrop {
        let seen = named.clone();
        StuckDrop::Call(Box::new(move |name: &str, _ran: Duration| {
            *seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name.to_owned());
            let _ = release.send(());
        }))
    }

    /// ADR-10973: a drop still running at the teardown's deadline is named to the watch's action
    /// (the platform runner ends the process there). The drop cannot end before the action runs:
    /// only the action releases it. Past the deadline between two drops, the watch waits for the
    /// next one.
    #[test]
    fn a_drop_past_the_deadline_is_named_to_the_watch_action() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let named = Arc::new(Mutex::new(None));
        let settings = CleanExitSettings {
            world_drop_deadline: Some(Duration::ZERO),
            ..CleanExitSettings::default()
        };
        let watch = DropWatch::start(&settings, recording_action(&named, release));
        watch.begin("my_game::Loader");
        held.recv().expect("only the watch's action releases the drop");
        watch.end();
        watch.finish();
        let named = named
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(named.as_deref(), Some("my_game::Loader"));
    }

    /// The timed teardown drops every resource and the rest of the world, whatever order the
    /// world keeps them in, and reports at most `SLOW_DROPS_KEPT`, slowest first. Here the
    /// deadline acts in the first drop (any of them), and that releases the waiting one.
    #[test]
    fn the_timed_teardown_drops_everything_and_names_its_drops() {
        // The world first: if an assert unwinds, the sender (declared later) drops before the
        // world, so the waiting drop sees the channel closed instead of waiting forever.
        let mut world = World::new();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let dropped = Arc::new(AtomicBool::new(false));
        world.insert_resource(StuckOnDrop(Mutex::new(held), dropped.clone()));
        regia_app::note_resource_name::<StuckOnDrop>();
        let mut names: Vec<String> = world
            .iter_resources()
            .map(|(id, _, _)| id)
            .collect::<Vec<_>>()
            .into_iter()
            .map(|id| resource_name(&world, id))
            .collect();
        assert!(
            names.iter().any(|n| n == std::any::type_name::<StuckOnDrop>()),
            "{names:?}"
        );
        names.push(WORLD_REST_DROP.to_owned());
        let named = Arc::new(Mutex::new(None));
        let settings = CleanExitSettings {
            world_drop_deadline: Some(Duration::ZERO),
            ..CleanExitSettings::default()
        };
        let watch = DropWatch::start(&settings, recording_action(&named, release));
        let slow = drop_world_timed(world, &watch);
        watch.finish();
        assert!(dropped.load(Ordering::SeqCst), "the waiting resource dropped");
        let named = named
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("the deadline acted");
        assert!(names.contains(&named), "{named} not in {names:?}");
        assert!(!slow.is_empty() && slow.len() <= SLOW_DROPS_KEPT, "{slow:?}");
        assert!(
            slow.windows(2).all(|w| w[0].1 >= w[1].1),
            "slowest first: {slow:?}"
        );
        assert!(
            slow.iter().all(|(n, _)| names.contains(n)),
            "{slow:?} vs {names:?}"
        );
    }

    /// Without a deadline the watch never acts; the teardown waits for every drop.
    #[test]
    fn without_a_deadline_the_watch_never_acts() {
        let mut world = World::new();
        let (release, held) = std::sync::mpsc::channel();
        release.send(()).expect("buffered release");
        let dropped = Arc::new(AtomicBool::new(false));
        world.insert_resource(StuckOnDrop(Mutex::new(held), dropped.clone()));
        let settings = CleanExitSettings {
            world_drop_deadline: None,
            ..CleanExitSettings::default()
        };
        let watch = DropWatch::start(
            &settings,
            StuckDrop::Call(Box::new(|name: &str, _: Duration| {
                panic!("no deadline, yet the watch acted in {name}")
            })),
        );
        let slow = drop_world_timed(world, &watch);
        watch.finish();
        assert!(dropped.load(Ordering::SeqCst));
        assert!(!slow.is_empty());
    }

    /// Review ADR-10985: a normal clean exit must not arm an unconditional process kill
    /// while arbitrary user-data destructors (including NetRecorder's writer join) run.
    #[test]
    fn review_default_clean_exit_preserves_pending_saves() {
        let settings = CleanExitSettings::default();
        assert!(
            settings.world_drop_deadline.is_none(),
            "default clean exit can terminate a save/flush destructor after {:?}; \
             a destructive deadline must require explicit opt-in or a completed data-safety barrier",
            settings.world_drop_deadline
        );
    }

    /// Exercise the actual process-end action without a wall-clock wait: the watched save
    /// has already consumed its deadline. The child is killed while its file is incomplete.
    #[test]
    fn review_process_end_deadline_finishes_save_before_success() {
        const CHILD: &str = "REGIA_REVIEW_PENDING_SAVE";
        if let Some(path) = std::env::var_os(CHILD) {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, b"save header;").expect("start the save");
            let shared = DropShared::default();
            shared.lock().current = Some((0, "user::SaveWriter".into(), Instant::now()));
            let settings = CleanExitSettings::default();
            let Some(deadline) = settings.world_drop_deadline else {
                std::fs::write(path, b"save header; complete payload").expect("finish the save");
                return;
            };
            // Only the clock origin changes: production's watch loop and EndProcess action run.
            watch_drops(
                &shared,
                Instant::now()
                    .checked_sub(deadline)
                    .expect("representable deadline"),
                settings.slow_drop_warning,
                settings.world_drop_deadline,
                settings.watchdog_exit_code,
                StuckDrop::EndProcess,
            );
            std::fs::write(path, b"save header; complete payload").expect("finish the save");
            return;
        }
        let dir = regia_test_utils::temp::TempDir::new("review-clean-exit-save");
        let path = dir.path().join("save.bin");
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "exit::tests::review_process_end_deadline_finishes_save_before_success",
                "--nocapture",
            ])
            .env(CHILD, &path)
            .output()
            .expect("run process-end probe");
        assert!(output.status.success(), "child status: {:?}", output.status);
        assert_eq!(
            std::fs::read(path).expect("save file"),
            b"save header; complete payload",
            "clean exit returned success while the save file still held only its header"
        );
    }

    /// ADR-11044: an opted-in world-drop deadline still ends the process, but never with a
    /// success code, even when the host asked for 0: the drop it interrupts may be a save.
    #[test]
    fn an_opted_in_world_drop_deadline_reports_failure() {
        const CHILD: &str = "REGIA_OPTED_IN_DEADLINE_SAVE";
        if let Some(path) = std::env::var_os(CHILD) {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, b"save header;").expect("start the save");
            let shared = DropShared::default();
            shared.lock().current = Some((0, "user::SaveWriter".into(), Instant::now()));
            let settings = CleanExitSettings {
                world_drop_deadline: Some(Duration::from_secs(2)),
                watchdog_exit_code: 0,
                ..CleanExitSettings::default()
            };
            let deadline = settings.world_drop_deadline.expect("opted in");
            // The clock origin is the only stand-in: the deadline has already passed.
            watch_drops(
                &shared,
                Instant::now()
                    .checked_sub(deadline)
                    .expect("representable deadline"),
                settings.slow_drop_warning,
                settings.world_drop_deadline,
                settings.watchdog_exit_code,
                StuckDrop::EndProcess,
            );
            std::fs::write(path, b"save header; complete payload").expect("finish the save");
            return;
        }
        let dir = regia_test_utils::temp::TempDir::new("opted-in-deadline-save");
        let path = dir.path().join("save.bin");
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "exit::tests::an_opted_in_world_drop_deadline_reports_failure",
                "--nocapture",
            ])
            .env(CHILD, &path)
            .output()
            .expect("run process-end probe");
        assert_eq!(
            output.status.code(),
            Some(crate::FAST_EXIT_DEADLINE_CODE),
            "the interrupted exit must report failure: {:?}",
            output.status
        );
        assert_eq!(
            std::fs::read(path).expect("save file"),
            b"save header;",
            "the deadline did interrupt the save (that is why it is a failure)"
        );
    }

    #[test]
    fn an_interrupted_teardown_never_exits_with_success() {
        assert_eq!(interrupted_exit_code(0), crate::FAST_EXIT_DEADLINE_CODE);
        assert_eq!(interrupted_exit_code(7), 7);
        let defaults = CleanExitSettings::default();
        assert_ne!(defaults.watchdog_exit_code, 0, "the watchdog reports failure");
        assert!(defaults.watchdog.is_none() && defaults.world_drop_deadline.is_none());
        assert!(defaults.hide_windows);
    }

    struct MockScreenWindow {
        fullscreen: Cell<bool>,
        log: Log,
    }

    impl FullscreenWindow for MockScreenWindow {
        fn is_fullscreen(&self) -> bool {
            self.fullscreen.get()
        }
        fn leave_fullscreen(&self) {
            self.fullscreen.set(false);
            push(&self.log, "left fullscreen");
        }
    }

    impl crate::fast_exit::HideableWindow for MockScreenWindow {
        fn hide_now(&self) -> &'static str {
            push(
                &self.log,
                if self.fullscreen.get() {
                    "hidden while fullscreen"
                } else {
                    "hidden"
                },
            );
            "mock: hidden"
        }
    }

    /// ADR-11044: the exit's first act leaves fullscreen, then hides every window; with
    /// `hide_windows` off it only leaves fullscreen.
    #[test]
    fn the_exit_leaves_fullscreen_then_hides_every_window_at_once() {
        let log: Log = Arc::default();
        let full = MockScreenWindow {
            fullscreen: Cell::new(true),
            log: log.clone(),
        };
        let windowed = MockScreenWindow {
            fullscreen: Cell::new(false),
            log: log.clone(),
        };
        let (left, how) = leave_fullscreen_and_hide(&[&full, &windowed], true);
        assert_eq!(left, 1);
        assert_eq!(how, ["mock: hidden", "mock: hidden"]);
        let lines = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(lines, ["left fullscreen", "hidden", "hidden"]);

        let log: Log = Arc::default();
        let full = MockScreenWindow {
            fullscreen: Cell::new(true),
            log: log.clone(),
        };
        let (left, how) = leave_fullscreen_and_hide(&[&full], false);
        assert_eq!((left, how.len()), (1, 0));
        assert_eq!(
            log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            ["left fullscreen"]
        );
    }

    #[derive(Resource, Default)]
    struct NamedByTheApp;

    /// The drop log names a resource the app inserted by its type, though the ECS keeps no names.
    #[test]
    fn a_resource_the_app_inserted_is_named_by_its_type() {
        let mut app = App::new();
        app.init_resource::<NamedByTheApp>();
        let world = app.world();
        let id = world
            .iter_resources()
            .find(|(_, info, _)| info.type_id() == Some(std::any::TypeId::of::<NamedByTheApp>()))
            .map(|(id, _, _)| id)
            .expect("registered");
        assert_eq!(resource_name(world, id), std::any::type_name::<NamedByTheApp>());
    }

    /// The whole sequence reports its slowest drops, the rest of the world among them, and hides
    /// no window when there is none.
    #[test]
    fn the_report_lists_the_slowest_drops() {
        let log: Log = Arc::default();
        let mut app = app(&log);
        app.world_mut().spawn_empty();
        let report = run_clean_exit(&mut app, &[LifecycleEvent::WillTerminate]);
        assert_eq!(report.windows_hidden, 0);
        assert!(!report.slow_drops.is_empty() && report.slow_drops.len() <= SLOW_DROPS_KEPT);
        assert!(
            report.slow_drops.windows(2).all(|w| w[0].1 >= w[1].1),
            "slowest first: {:?}",
            report.slow_drops
        );
    }

    #[test]
    fn request_clean_exit_writes_app_exit() {
        let mut app = App::new();
        request_clean_exit(app.world_mut());
        assert_eq!(app.should_exit(), Some(AppExit::Success));
    }

    /// ADR-16433: the desktop runner drops the OS windows after the surfaces and before the GPU
    /// teardown. A user-data resource is still in the world at the pause, and is dropped when
    /// the teardown finishes. The surface stage is recorded before that teardown.
    #[test]
    fn the_window_release_finishes_before_the_gpu_teardown() {
        let capture = StageCapture::start();
        let log: Log = Arc::default();
        let mut app = app(&log);
        app.init_resource::<WindowHandles>();
        let saved = Arc::new(AtomicBool::new(false));
        #[derive(Resource)]
        struct Saved(Arc<AtomicBool>);
        impl Drop for Saved {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        app.insert_resource(Saved(saved.clone()));

        let resume = release_os_windows(
            &mut app,
            &[LifecycleEvent::Suspended, LifecycleEvent::WillTerminate],
        );

        assert!(
            !app.world().contains_resource::<WindowHandles>(),
            "the OS windows are already released"
        );
        assert!(
            app.world().contains_resource::<SurfaceLog>(),
            "user data is still alive during the drain"
        );
        assert!(
            app.world().contains_resource::<Saved>(),
            "a save has not been dropped yet"
        );
        assert!(!saved.load(Ordering::SeqCst));
        let mid = capture.names();
        assert_eq!(
            mid.iter().filter(|name| **name == GPU_STAGE_SURFACE).count(),
            1,
            "the surface stage ran once before the GPU teardown: {mid:?}"
        );
        assert!(
            !mid.iter()
                .any(|name| *name == GPU_STAGE_DEVICE || *name == GPU_STAGE_PIPELINES),
            "GPU stages wait until the drain ends: {mid:?}"
        );

        let report = finish_clean_exit(&mut app, resume);
        let steps: Vec<ExitStep> = report.steps.iter().map(|timing| timing.step).collect();
        assert_eq!(steps, ExitStep::ALL.to_vec());
        assert!(
            !app.world().contains_resource::<SurfaceLog>(),
            "the world is cleared by the second phase"
        );
        assert!(saved.load(Ordering::SeqCst), "user data still drops");
        drop(capture);
    }

    /// ADR-16433: skipping GPU destruction does not skip a resource destructor.
    #[test]
    fn skip_gpu_teardown_still_drops_user_data() {
        let log: Log = Arc::default();
        let mut app = app(&log);
        app.insert_resource(CleanExitSettings {
            skip_gpu_teardown: true,
            ..CleanExitSettings::default()
        });
        let saved = Arc::new(AtomicBool::new(false));
        #[derive(Resource)]
        struct Saved(Arc<AtomicBool>);
        impl Drop for Saved {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        app.insert_resource(Saved(saved.clone()));
        let _report = run_clean_exit(&mut app, &[LifecycleEvent::WillTerminate]);
        assert!(saved.load(Ordering::SeqCst), "the save still runs");
        assert!(!app.world().contains_resource::<Saved>());
    }
}
