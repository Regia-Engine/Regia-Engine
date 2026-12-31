// SPDX-License-Identifier: MPL-2.0
//! Windowing, event loop, surface lifecycle, VFS, Android glue.
//!
//! Specification: `docs/specs/11-platform-and-input.md` §§ 1–5. [`PlatformPlugin`] installs the winit
//! runner, which creates the primary window on the first resume, turns OS callbacks into
//! [`LifecycleEvent`]s (running the `Lifecycle` schedule synchronously, ADR-012 § 2) and window/input
//! messages, and runs one frame per redraw. It also provides the [`Vfs`] and the platform services
//! ([`OsInfo`], [`Clipboard`], [`SafeArea`], [`Haptics`], [`KeepScreenOn`], [`PowerState`],
//! [`open_url`], [`system_locale`]).
//!
//! The default feature `window` owns winit, the runner and the clipboard backend. Without it (the
//! `server` build, spec 76 § 2.1) [`PlatformPlugin`] installs the [`Vfs`], the services and crash
//! handling and leaves the app's runner alone; Android always has the window half.
//!
//! # Getting started
//!
//! A game reads and writes files through [`VfsPath`]s such as `user://saves/slot1.sav`, never host
//! paths. [`PlatformPlugin`] mounts the platform's directories; a test or tool mounts its own. This
//! example mounts a temporary directory as `user://` and saves a file atomically:
//!
//! ```
//! use regia_platform::{DirMount, MountPoint, Vfs, VfsPath};
//!
//! let dir = std::env::temp_dir().join(format!("regia-platform-doc-{}", std::process::id()));
//! let mut vfs = Vfs::new();
//! vfs.mount(MountPoint::User, DirMount::writable(&dir));
//!
//! let save = VfsPath::parse("user://saves/slot1.sav")?;
//! assert!(!vfs.exists(&save));
//! vfs.write_atomic(&save, b"level=3")?;
//! assert_eq!(&*vfs.read_sync(&save)?, b"level=3");
//!
//! // Packaged content is read-only: writing there is refused.
//! assert!(!MountPoint::Assets.is_writable());
//! # std::fs::remove_dir_all(&dir)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! With a window, the game adds the plugin to an `App` (`app.add_plugins(PlatformPlugin)`) and the
//! runner owns the event loop; that path needs a display, so it is not run here.

// Listed in docs/04-conventions.md § 5: Android JNI / AAssetManager and Win32 calls. Every `unsafe`
// block carries a `// SAFETY:` comment.
#![allow(unsafe_code)]

pub mod asset_packs;
pub mod background;
pub mod bonjour;
#[doc(hidden)]
#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
pub mod build_jobs;
/// Byte cap for the user disk cache (ADR-8011).
pub mod cache_cap;
/// Android companion handoff JNI bridge (spec 146, ADR-16558).
pub mod handoff;
// Child processes that end with their parent (play-in-editor separate processes, ADR-2682).
pub mod child_bind;
pub mod console_ctrl;
pub mod crash;
mod deliberate_exit;
// Game controllers as evdev devices: the FreeBSD gamepad source (ADR-15360).
pub mod evdev;
mod events;
#[cfg(has_window)]
mod exit;
pub mod frame_pacing;
mod gamepad;
mod gpu_worker_registry;
#[cfg(not(target_os = "android"))]
pub mod hid;
mod lifecycle;
pub mod lifecycle_drill;
mod locale_hints;
#[cfg(any(target_os = "ios", test))]
mod mobile_screen;
pub mod native_crash;
pub mod paths;
mod platform;
#[cfg(has_window)]
mod runner;
mod services;
pub mod sleep;
// Stage changes inside the runner (ADR-11184).
#[cfg(has_window)]
pub mod stages;
mod vfs;
#[cfg(any(windows, test))]
mod wide;
mod window;
#[cfg(has_window)]
mod window_os;
// Custom OS cursor images: the runner-side queue, cache and OS calls (ADR-16514).
#[cfg(has_window)]
mod cursor_image;
pub mod xr;
// The screen-reader OS bridge, platform half (ADR-1998); documented by its inner docs.
#[cfg(feature = "accesskit-adapters")]
pub mod accessibility;
// Resident memory from the OS, Windows included (n150-minspec-pass, ADR-3288).
mod process_memory;
// File identity and hard link count behind the platform seam (ADR-16773).
mod file_facts;
// Whether the active network is metered (spec 40 § 2.5, ADR-7236).
pub mod network;
// High contrast, text size and reduced motion as the OS reports them (ADR-16831).
mod os_accessibility;
// File drops the windowing layer misses: Wayland data device (ADR-14937).
pub mod os_drop;

pub mod alt_menu;
pub mod stack_sampling;
// One running instance per user and app (ADR-8833).
mod single_instance;
// Hide, bounded flush, `_exit` (ADR-8833).
#[cfg(has_window)]
mod fast_exit;
// Monitors, video modes and exclusive fullscreen (ADR-10274).
mod display_modes;
// The size of the next fullscreen or exclusive switch, per monitor (ADR-20134).
mod output_size;
// Cursor-grab fallback table, typed errors and effective state (ADR-11565).
mod cursor_grab;
// Close-on-exec for backend handles before spawn and exec (ADR-11031).
pub mod lifeline;
pub mod process;
pub mod procfs;
/// Linux window-backend preference before event-loop creation.
pub mod window_backend;
// Browser page lifecycle: hidden tabs, freeze, pagehide and the back/forward cache (spec 141 § 8, ADR-11335).
pub mod web_lifecycle;
// The active OS keyboard layout as a physical-to-logical table (ADR-14602).
pub mod keymap;
// Launch arguments from the Android launching intent (ADR-14499).
pub mod launch_args;
pub mod launch_refusal;
pub mod open_files;
// Skip acquire and present while a window is occluded or minimized (ADR-16437).
mod present_skip;
// Native OS color-scheme feed (Linux XDG Desktop Portal Settings).
#[cfg(any(has_window, test))]
mod system_theme;
// The ICC color profiles installed on the machine (ADR-16019).
pub mod icc;

pub use process_memory::{
    MemoryFootprint, ProcessMemory, VmAccounting, memory_footprint, private_commit_bytes, process_memory,
    release_free_heap, vm_accounting,
};

use regia_app::prelude::*;

pub use file_facts::{FileFacts, FileIdentity, file_facts, path_facts, refuse_final_link};

pub use deliberate_exit::{
    DeliberateExit, begin_deliberate_exit, deliberate_exit_code, finish_deliberate_exit, finish_exit,
};
pub use events::{
    BackPressed, ButtonState, ClosePolicy, CursorMoved, FileDropped, FocusWindow, ImeEvent, InputTimestamp,
    InputTiming, InputTimingPlugin, KeySynthetic, KeyboardInput, MouseButton, MouseButtonInput, MouseMotion,
    MouseWheel, NativeKeyCode, NativeKeyInput, QuitRequest, SystemThemeChanged, TextTyped, TouchForce,
    TouchInput, TouchPhase, WheelUnit, WindowCloseRequested, WindowFocused, WindowOccluded, WindowResized,
    WindowScaleFactorChanged, input_epoch, request_quit,
};
#[cfg(has_window)]
pub use exit::{
    CleanExitReport, CleanExitSettings, DoneHook, ExitHook, ExitHooks, ExitStep, ExitStepTiming,
    ExitWatchdog, FullscreenWindow, GpuStageTimer, StageCapture, arm_exit_watchdog, clean_exit_progress,
    leave_fullscreen, request_clean_exit, run_clean_exit,
};
#[cfg(has_window)]
pub use exit::{
    GPU_SHUTDOWN_STAGES, GPU_STAGE_BUFFERS, GPU_STAGE_DEVICE, GPU_STAGE_PIPELINES, GPU_STAGE_SURFACE,
};
#[cfg(has_window)]
pub use exit::{set_shutdown_stage_recording, shutdown_stage_recording};
// The clean exit's timed teardown (ADR-10973).
#[cfg(has_window)]
pub use exit::{SLOW_DROPS_KEPT, WORLD_REST_DROP};
// The exit abandons pipeline compiles in flight (ADR-10990).
#[cfg(has_window)]
pub use exit::DEFAULT_COMPILE_WAIT;
#[cfg(has_window)]
pub use fast_exit::{
    ExitMode, FAST_EXIT_DEADLINE_CODE, FastExitReport, FastExitRequest, FastExitSettings, FastHideHook,
    FlushHook, FlushJob, FlushOutcome, HideableWindow, exit_mode, fast_exit_due, fast_exit_requested,
    finish_fast_exit, hide_windows, keep_file_on_fast_exit, poll_fast_exit, request_fast_exit, run_bounded,
    run_fast_exit_flush, run_headless_with_fast_exit,
};
pub use gpu_worker_registry::abandon_compiles_at_exit;
pub use single_instance::{
    ALLOW_MULTI_INSTANCE_ENV, EXIT_ALREADY_RUNNING, SingleInstanceError, SingleInstanceLock,
    instance_lock_path, multi_instance_allowed,
};
/// Present while [`run_clean_exit`] runs (until the world is cleared): the lifecycle systems can
/// tell an exit sequence's `WillTerminate` from a bare one and leave the GPU teardown to the
/// sequence's later steps.
///
/// Defined outside the `has_window` gate (the marker has no window dependency) so headless
/// consumers of this crate — a dedicated server reading its client's exit state — see it too
/// (ADR-5789).
#[derive(Resource, Debug, Clone, Copy, Default)]
pub struct CleanExitInProgress;
pub use gamepad::{
    GamepadAxis, GamepadAxisChanged, GamepadButton, GamepadButtonChanged, GamepadConnected,
    GamepadDisconnected, GamepadMotion, NATIVE_PAD_AXES, NativePadAxes, RumbleRequest,
};
// GPU worker threads the end of the process waits for (ADR-287).
pub use gpu_worker_registry::{
    DriverCall, EXIT_WORKER_WAIT, EXIT_WORKER_WAIT_ENV, GpuWorker, GpuWorkerBuilder, GpuWorkers, LeftWorker,
    gpu_workers, note_exit_started, parse_exit_worker_wait,
};
pub use lifecycle::{
    AppLifecycle, LifecycleEvent, LifecycleState, LifecycleTracker, PlatformCaps, apply_transition,
    gpu_suspended, note_gpu_submit, set_gpu_suspended, submits_while_suspended,
};
pub use lifecycle_drill::{LifecycleDrill, SurfaceAudit, SurfaceObservation, record_surface_observation};
pub use locale_hints::{LOCALE_ENV, LOCALE_FLAG, LocaleHints, flag_from_args};
#[cfg(has_window)]
pub use os_accessibility::OsAccessibilityWatcher;
pub use os_accessibility::{
    MAX_OS_TEXT_SCALE, MIN_OS_TEXT_SCALE, OsAccessibility, OsAccessibilityChanged, OsAccessibilitySettings,
    report_os_accessibility, simulate_os_accessibility,
};
/// The launching intent's string extras (the editor's dev launch options, ADR-8472).
#[cfg(target_os = "android")]
pub use platform::launch_intent_string_extra;
/// Windows volume serial and file index for an open handle.
#[cfg(windows)]
pub use platform::open_file_identity;
/// Moves a file to a name only when that name is free (`MoveFileExW` without replace): the
/// Windows way to publish a new file atomically without a hard link (ADR-8504).
#[cfg(windows)]
pub use platform::rename_no_replace;
// Linux-only physical-key transport; no runtime dependency on the CLI or agent (ADR-12145).
#[cfg(target_os = "linux")]
pub use platform::WaylandPhysicalKeyboard;
#[cfg(target_os = "android")]
pub use platform::{AndroidApp, AndroidAppHandle, ApkAssetMount, exit_process};
/// Gamepad device discovery and rumble through the platform seam (Android: `InputManager` JNI;
/// desktop: `regia_input`'s own backend handles it).
pub use platform::{GamepadDeviceInfo, enumerate_gamepads, gamepad_rumble, native_pad_axes};
#[cfg(has_window)]
pub use runner::{FocusedWindow, RunnerSettings, SoftwareRenderer, SurfacesHidden, SystemSleepStats};
#[cfg(has_window)]
pub use runner::{OCCLUDED_ACQUIRES_HIDE, OccludedAcquires};
pub use services::local_utc_offset_seconds;
#[cfg(not(target_os = "android"))]
pub use services::open_path;
pub use services::{
    ActivityState, Clipboard, DisplayLuminance, Haptics, KeepScreenOn, LINUX_POWER_SUPPLY_CLASS,
    LOW_POWER_BELOW_PERCENT, OsInfo, PauseOnFocusLoss, PowerSource, PowerState, SafeArea, SafeAreaOverride,
    ServiceError, SystemTextScale, ThermalOverride, ThermalState, ThermalStatus, display_luminance,
    locale_from_env, open_url, power_state, read_power_supply_dir, system_captions, system_locale,
};
pub use services::{
    MicrophonePermission, microphone_permission, request_microphone_permission, resolve_microphone_permission,
};
pub use services::{PickRequest, PickResult, pick_document};
pub use vfs::{
    DirMount, MountPoint, Vfs, VfsDirEntry, VfsError, VfsMount, VfsPath, VfsPathError, VfsReader,
    is_reserved_device_name,
};
// `.fpak` mounts: the opener `regia_asset` installs (ADR-7232).
pub use vfs::{PakMountOpener, install_pak_mount_opener, pak_mounts_available};
// VFS access trace observer installed by `regia_asset::access_trace` (ADR-11555).
pub use vfs::{VfsAccessObserver, set_access_observer};
// File work through the VFS, read by `app.startup_work` (ADR-2987).
pub use vfs::{VfsStats, stats::stats as vfs_stats};
pub use window::{
    CursorGrab, ImeCursorArea, PresentMode, PrimaryWindow, Window, WindowMode, WindowSettings, default_app_id,
};
// When the primary window is shown: at creation, after its first frame, or on request (ADR-11184).
pub use window::{PrimaryWindowPresented, WindowReveal};
// Mobile screen options: orientation, deferred edge gestures, home indicator (spec 140 § 4, § 6.1).
pub use window::{MANIFEST_IOS_ORIENTATION, MobileScreen, MobileScreenApplied, ScreenOrientation};
// The cursor hand-over to a system overlay and its call counts (ADR-7349).
pub use window::{CursorCalls, CursorRelease};
// A custom OS cursor image on a window (ADR-16514).
pub use window::{CursorImage, CursorImageError, MAX_CURSOR_IMAGE_SIZE};
#[cfg(has_window)]
pub use window::{DisplayHandle, WindowHandles};
/// The OS window behind a [`Window`] entity (see [`WindowHandles`]).
#[cfg(has_window)]
pub use winit::window::Window as OsWindow;

// Window size and mode requests: the monitor clamp, refusals and their codes (ADR-7880).
pub use window::{
    MIN_WINDOW_LOGICAL_SIZE, MonitorExtent, WINDOW_MODE_FIXED, WINDOW_SIZE_FIXED, WINDOW_SIZE_INVALID,
    WINDOW_SIZE_TOO_SMALL, WindowRefusal, WindowStatus, orient_monitor, plan_window_mode, plan_window_size,
};
// Non-primary windows a platform or the OS refused (ADR-14074).
pub use window::{
    ExtraWindowRefusal, ExtraWindowRefused, WINDOW_EXTRA_CREATE_FAILED, WINDOW_EXTRA_FIXED_PLATFORM,
};
// The OS's last occlusion report for a window.
pub use window::WindowOcclusion;
// Present skip while occluded or minimized, and the skipped-frame counter (ADR-16437).
pub use present_skip::{RenderFramesSkipped, WindowMinimized, WindowPresent, apply_present_skip};
// Monitors, video modes, exclusive fullscreen and its fallbacks (ADR-10274).
pub use display_modes::{
    EXCLUSIVE_MODE_REFUSED, EXCLUSIVE_NO_MONITOR, EXCLUSIVE_NO_VIDEO_MODES,
    EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW, EXCLUSIVE_UNAVAILABLE_WAYLAND, FullscreenPlan, MONITOR_NOT_FOUND,
    MonitorInfo, Monitors, VideoModeInfo, VideoModeRequest, choose_video_mode, choose_video_mode_on,
    exclusive_yields_on_focus_loss, plan_fullscreen, refresh_period_from_millihertz,
};
// Monitor selection for fullscreen windows; no fullscreen request goes out without an output.
pub use display_modes::{FULLSCREEN_NO_MONITOR, MonitorSelector, resolve_monitor};
// The size of the next fullscreen or exclusive switch, per monitor (ADR-20134).
pub use output_size::{
    FullscreenOutputs, OUTPUT_SIZE_UNKNOWN, OUTPUT_SIZE_WINDOWED, OutputSize, wayland_fullscreen_extent,
};
// Cursor-grab fallback table, typed errors and effective state (ADR-11565).
#[cfg(has_window)]
pub use cursor_grab::apply_cursor_grab;
pub use cursor_grab::{
    CURSOR_GRAB_CONFINED_FALLBACK_LOCKED, CURSOR_GRAB_IGNORED, CURSOR_GRAB_LOCKED_FALLBACK_CONFINED,
    CURSOR_GRAB_NOT_SUPPORTED, CURSOR_GRAB_OS_ERROR, CursorGrabApplied, CursorGrabBackend, CursorGrabError,
    CursorGrabErrorKind, CursorGrabPlan, CursorGrabState, cursor_grab_fallback_code, plan_cursor_grab,
    resolve_cursor_grab,
};

// The OS keyboard layout's table and name (ADR-14602).
pub use keymap::{KeymapEntry, OsKeymap, keyboard_layout_name, read_os_keymap};

/// Installs the winit runner, lifecycle handling, window/input messages, the [`Vfs`] and the
/// platform service resources.
///
/// A [`Vfs`] inserted before this plugin is kept; otherwise the platform's default mounts are used.
#[derive(Default)]
pub struct PlatformPlugin;

impl Plugin for PlatformPlugin {
    fn build(&self, app: &mut App) {
        platform::init(app.world());
        // `--no-update-check` on the command line or in the launch intent (ADR-16006).
        regia_core::update_check::apply_launch_args(std::env::args().chain(launch_args::launch_args()));
        // The soft open-files limit toward the hard limit; a limit still too low ends the start
        // with one sentence instead of failing later on some file open (ADR-16006).
        if let Some(refusal) = open_files::raise_at_start().refusal() {
            refusal.report();
            regia_core::log::flush_installed();
            std::process::exit(launch_refusal::EXIT_LAUNCH_REFUSED);
        }
        if !app.world().contains_resource::<Vfs>() {
            let vfs = Vfs::with_default_mounts(app.world());
            tracing::info!(target: "regia_platform", "vfs mounts: {vfs:?}");
            app.insert_resource(vfs);
        }
        let os_info = OsInfo::detect();
        let locale = system_locale().unwrap_or_else(|| "unknown".into());
        tracing::info!(
            target: "regia_platform",
            "os: {} {} | device: {} | ram: {} MiB | cpus: {} | locale: {}",
            os_info.os,
            os_info.version,
            os_info.device_model,
            os_info.total_ram_bytes / (1024 * 1024),
            os_info.cpu_count,
            locale,
        );

        // Crash reporting (specs/21 § 5): point the panic hook at `logs://` and record the OS
        // facts, then keep the frame count fresh for any later report.
        crash::configure(
            app.world()
                .get_resource::<Vfs>()
                .and_then(|vfs| vfs.host_path(&VfsPath::root(MountPoint::Logs))),
            crash::BuildInfo::detect(),
            os_info.clone(),
        );
        // Before the input and audio plugins open their backends: what is open now came from
        // the launcher and stays inheritable (ADR-11031, ADR-11760).
        if let Err(error) = process::record_startup_handles() {
            tracing::debug!(target: "regia_platform", "startup handle scan deferred: {error}");
        }
        crash::install_panic_hook();
        // An allocation the global allocator refuses writes an `out_of_memory` report before the
        // abort, when the game installed `TaggingAllocator` or `ReportingAllocator` (ADR-11031).
        crash::install_alloc_failure_report();
        platform::log_previous_exits();

        events::register(app);
        gamepad::register(app);
        app.init_resource::<AppTypeRegistry>();
        app.init_resource::<frame_pacing::FramePacingSettings>();
        app.init_resource::<frame_pacing::FramePacingReport>();
        app.init_resource::<frame_pacing::FramePacingTrace>();
        app.init_resource::<frame_pacing::FramePerfHint>();
        app.init_resource::<frame_pacing::FrameWakeAhead>();
        app.init_resource::<frame_pacing::FrameSteadyStart>();
        {
            let registry = app.world().resource::<AppTypeRegistry>().clone();
            let mut registry = registry.write();
            registry.register::<Window>();
            registry.register::<PrimaryWindow>();
            registry.register::<Name>();
            registry.register::<MobileScreen>();
        }
        // The window outlives a stage change, so what it was asked for does too.
        regia_app::stage::carry_resource::<MobileScreen>(app);
        let initial_safe_area_override = SafeAreaOverride::from_env();
        let initial_safe_area = initial_safe_area_override.0.unwrap_or_default();
        app.add_message::<LifecycleEvent>()
            .insert_resource(os_info)
            .init_resource::<AppLifecycle>()
            .init_resource::<LifecycleDrill>()
            .init_resource::<SurfaceAudit>()
            .init_resource::<PlatformCaps>()
            .init_resource::<MobileScreen>()
            .init_resource::<MobileScreenApplied>()
            .init_resource::<WindowSettings>()
            .init_resource::<CursorRelease>()
            .init_resource::<CursorCalls>()
            .init_resource::<Monitors>()
            .init_resource::<FullscreenOutputs>()
            .init_resource::<Clipboard>()
            .insert_resource(initial_safe_area)
            .insert_resource(initial_safe_area_override)
            .init_resource::<Haptics>()
            .init_resource::<KeepScreenOn>()
            .init_resource::<PauseOnFocusLoss>()
            .init_resource::<ImeCursorArea>()
            .init_resource::<ThermalState>()
            .init_resource::<ThermalOverride>()
            .init_resource::<ActivityState>()
            .add_systems(Lifecycle, services::refresh_safe_area_on_resume)
            .add_systems(
                PreUpdate,
                (
                    services::refresh_safe_area_on_change,
                    services::poll_thermal,
                    services::poll_activity,
                    // `pause_on_focus_loss` (spec 11 § 2, ADR-7070).
                    services::pause_on_focus_loss,
                ),
            )
            .add_systems(
                PostUpdate,
                (services::apply_keep_screen_on, crash::update_frame_count),
            )
            .add_systems(Last, events::handle_close_requests)
            // Backend handles get close-on-exec once the backends opened them (ADR-11031).
            .add_systems(Last, process::seal_after_backend_opens);
        // The window half: without it a headless host drives the app itself.
        #[cfg(has_window)]
        app.init_resource::<WindowHandles>()
            .init_resource::<cursor_image::PendingCursorImages>()
            .init_resource::<PrimaryWindowPresented>()
            .init_resource::<RunnerSettings>()
            .init_resource::<SurfacesHidden>()
            .init_resource::<OccludedAcquires>()
            .init_resource::<FocusedWindow>()
            .add_systems(PreUpdate, present_skip::poll_minimized)
            .add_systems(
                PostUpdate,
                (
                    window::apply_window_changes,
                    services::sync_soft_input.after(window::apply_window_changes),
                    window::apply_ime_cursor_area.after(window::apply_window_changes),
                    // ADR-10274: the monitor list, and the exclusive window's focus hand-back.
                    window::refresh_monitors.after(window::apply_window_changes),
                    window::exclusive_focus.after(window::apply_window_changes),
                    // `FocusWindow` requests, after the frame's mode and size changes.
                    window::focus_windows::<WindowHandles>.after(window::apply_window_changes),
                ),
            )
            .set_runner(runner::run);
        // What a stage change keeps (ADR-11184).
        #[cfg(has_window)]
        stages::register_carry(app);
        // The screen-reader bridge's OS adapter (ADR-1998); nothing runs without a bridge resource.
        #[cfg(feature = "accesskit")]
        app.add_systems(Last, accessibility::drive_accesskit_adapter);
    }
}

/// Remaining time in the process-wide exit worker budget.
pub use gpu_worker_registry::exit_worker_wait_left;

/// Requests best-effort return of free stage scratch pages to the OS (ADR-11304).
///
/// Linux/glibc releases whole free allocator pages. Other platforms keep their normal
/// allocator policy. Live allocations, GPU pipeline caches and diagnostic history remain.
/// Custom stage runners can call this after resource destruction or completed startup work;
/// ordinary frames should retain their reusable scratch.
pub fn reclaim_stage_memory() {
    platform::reclaim_stage_memory();
}

/// The visible OS memory ceiling in bytes for the current process. Linux checks the cgroup v2
/// hierarchy. Windows checks the process/system commit ceiling and enabled process and aggregate
/// limits of the immediate job. Returns `None` when the OS exposes no ceiling.
#[must_use]
pub fn process_memory_limit_bytes() -> Option<u64> {
    platform::process_memory_limit_bytes()
}

/// Chooses the canvas for the next browser window (ADR-11302).
#[cfg(target_arch = "wasm32")]
pub use platform::set_web_canvas;

/// Asynchronous browser platform sources (ADR-11302).
#[cfg(target_arch = "wasm32")]
pub mod web {
    pub use crate::platform::{WebFetchError, preload_web_assets, web_same_origin_dir};
    // Streaming fetch and the Cache API store of game content (ADR-17446).
    pub use crate::platform::{
        WebContentEvent, WebContentFailure, WebContentSink, WebContentStore, WebFetchAbort,
        web_fetch_content, web_page_origin,
    };
    // Page lifecycle listeners (ADR-11335).
    pub use crate::platform::{
        install_web_page_listeners, push_web_page_event, remove_web_page_listeners, take_web_page_events,
        web_page_hidden,
    };
}

/// Read-only preloaded bytes for asynchronous platform sources (ADR-11302).
pub use vfs::PreloadedMount;

/// Returns the local operating system's host name when available.
#[must_use]
pub fn local_host_name() -> Option<String> {
    platform::local_host_name()
}

/// Whether a PID exists on this host. An indeterminate result cannot establish a stale project lock.
#[must_use]
pub fn local_process_alive(pid: u32) -> Option<bool> {
    platform::process_alive(pid)
}

#[cfg(test)]
#[path = "kib_ios_lifecycle_platform/tests.rs"]
mod kib_ios_lifecycle_platform_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_registers_vfs_and_services() {
        let mut app = App::new();
        app.add_plugins(PlatformPlugin);
        let world = app.world();
        for resource in [
            world.contains_resource::<Vfs>(),
            world.contains_resource::<OsInfo>(),
            world.contains_resource::<Clipboard>(),
            world.contains_resource::<SafeArea>(),
            world.contains_resource::<Haptics>(),
            world.contains_resource::<KeepScreenOn>(),
        ] {
            assert!(resource);
        }
        // The runner writes these on window events (`resource_mut`), so the plugin must add them.
        #[cfg(has_window)]
        for resource in [
            world.contains_resource::<WindowHandles>(),
            world.contains_resource::<RunnerSettings>(),
            world.contains_resource::<SurfacesHidden>(),
            world.contains_resource::<OccludedAcquires>(),
            world.contains_resource::<FocusedWindow>(),
        ] {
            assert!(resource);
        }
        let vfs = world.resource::<Vfs>();
        assert!(vfs.is_mounted(MountPoint::User) && vfs.is_mounted(MountPoint::Cache));
        assert!(vfs.is_mounted(MountPoint::Logs));
        assert_eq!(world.resource::<OsInfo>().os, std::env::consts::OS);
        // Systems run headless: keep-screen-on, soft input and safe-area refresh are inert on desktop.
        app.world_mut().spawn((Window::default(), PrimaryWindow));
        app.world_mut().resource_mut::<KeepScreenOn>().0 = true;
        app.update();
        app.update();
        assert_eq!(*app.world().resource::<SafeArea>(), SafeArea::default());
    }

    #[test]
    fn plugin_keeps_a_preinserted_vfs() {
        let mut app = App::new();
        app.insert_resource(Vfs::new());
        app.add_plugins(PlatformPlugin);
        assert!(!app.world().resource::<Vfs>().is_mounted(MountPoint::User));
    }
}
