// SPDX-License-Identifier: MPL-2.0
//! Per-OS code behind one seam (`docs/04-conventions.md` § 8).
//!
//! Every platform module provides the same `pub(crate)` items: `build_event_loop`, `init`,
//! `default_vfs`, `display_luminance`, `open_url`, `system_locale`, `system_captions`, `os_info`, `ClipboardBackend`, `query_safe_area`,
//! `thermal_state`, `activity_state`, `vibrate`, `set_keep_screen_on`, `set_soft_input_visible`,
//! `set_ime_cursor_area` (ADR-7208),
//! `system_dark_appearance`, `exit_immediately`, `FIXED_WINDOW` (ADR-7880), and the frame pacing tick source: `VsyncThread`,
//! `start_vsync_thread`, `monotonic_ns` and `set_frame_rate_hint` (ADR-1942); `instance_lock_dir`,
//! `process_alive`, `raise_instance_window` and `hide_window_now` (ADR-8833); `raise_open_files_limit` (ADR-16006);
//! `AccessibilityWatch`, the live OS accessibility settings (ADR-16831); `file_facts` and `path_facts` (ADR-16773).

#[cfg(target_os = "android")]
mod android;
#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
mod desktop;
#[cfg(any(all(target_os = "ios", has_window), test))]
mod display_rate;
/// The system's Bonjour service (`crate::bonjour`).
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) mod dns_sd;
#[cfg(unix)]
#[path = "unix/file_facts.rs"]
mod file_facts;
#[cfg(target_os = "freebsd")]
pub(crate) mod freebsd;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
))]
#[path = "unix/lifeline.rs"]
pub(crate) mod lifeline;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;
/// The open-files limit (`crate::open_files`, ADR-16006): Linux, macOS and FreeBSD.
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
#[path = "unix/open_files.rs"]
mod open_files;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub(crate) use open_files::raise_open_files_limit;

/// No soft open-files limit to raise here (Windows, Android, iOS, the web).
#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
pub(crate) fn raise_open_files_limit(_target: u64) -> crate::open_files::OpenFilesOutcome {
    crate::open_files::OpenFilesOutcome::Unsupported
}
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "android", test))]
pub(crate) mod vsync_worker;
// The OS accessibility settings, followed live (`crate::os_accessibility`, ADR-16831).
#[cfg(all(has_window, any(target_os = "linux", target_os = "freebsd")))]
#[path = "linux/accessibility_watch.rs"]
mod accessibility_watch;
#[cfg(all(has_window, target_os = "macos"))]
#[path = "macos/accessibility_watch.rs"]
mod accessibility_watch;
#[cfg(all(
    has_window,
    any(target_os = "android", target_os = "ios", target_arch = "wasm32")
))]
#[path = "no_accessibility_watch.rs"]
mod accessibility_watch;
#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(windows)]
mod windows;
#[cfg(all(has_window, not(windows)))]
pub(crate) use accessibility_watch::AccessibilityWatch;
#[cfg(all(has_window, windows))]
pub(crate) use windows::AccessibilityWatch;

/// Whether the OS window is the whole screen (ADR-7880): read by the window layer's size and mode
/// planning.
#[cfg(all(target_os = "android", has_window))]
pub(crate) use android::FIXED_WINDOW;
/// The metered-network query (`crate::network`); Android only.
#[cfg(target_os = "android")]
pub(crate) use android::active_network_metered;
#[cfg(target_os = "android")]
pub(crate) use android::battery_power;
/// Android app cache dir (`Context.getCacheDir()` with the internal fallback); Android only.
#[cfg(target_os = "android")]
pub(crate) use android::cache_dir_for;
#[cfg(target_os = "android")]
pub(crate) use android::exit_process as exit_immediately;
/// The host directory of `user://` (`crate::paths::user_dir`); Android only.
#[cfg(target_os = "android")]
pub(crate) use android::internal_data_path;
/// The launching intent's argument list (`crate::launch_args`).
#[cfg(target_os = "android")]
pub(crate) use android::launch_intent_args;
/// The launching intent's string extras (ADR-8472).
#[cfg(target_os = "android")]
pub use android::launch_intent_string_extra;
/// The OS accessibility settings as the activity reports them (ADR-4932, ADR-16831); Android only.
#[cfg(target_os = "android")]
pub(crate) use android::os_accessibility_settings;
/// The display density as a scale factor (ADR-5379); Android only, where winit misses live changes.
#[cfg(target_os = "android")]
pub(crate) use android::system_display_scale;
/// The frame loop's scheduler counters for the pacing trace (ADR-5946).
#[cfg(target_os = "android")]
pub(crate) use android::thread_sched_sample;
#[cfg(target_os = "android")]
pub use android::{AndroidApp, AndroidAppHandle, ApkAssetMount, exit_process};
#[cfg(target_os = "android")]
pub(crate) use android::{
    ClipboardBackend, VsyncThread, activity_state, build_event_loop, default_vfs, display_luminance, init,
    log_previous_exits, microphone_permission, monotonic_ns, open_url, os_info, poll_document_pick,
    query_safe_area, request_microphone_permission, set_frame_rate_hint, set_ime_cursor_area,
    set_keep_screen_on, set_soft_input_visible, start_document_pick, start_vsync_thread, system_captions,
    system_dark_appearance, system_locale, thermal_state, vibrate,
};
#[cfg(target_os = "android")]
pub use android::{GamepadDeviceInfo, enumerate_gamepads, gamepad_rumble, native_pad_axes};
/// The frame loop's performance hint session (ADR-5461).
#[cfg(target_os = "android")]
pub(crate) use android::{PerfHintSession, current_thread_id};
/// Store asset packs (`crate::asset_packs`); Android only.
#[cfg(target_os = "android")]
pub(crate) use android::{asset_pack_call, asset_pack_location, asset_pack_state};
/// Companion handoff JNI bridge (`crate::handoff`); Android only.
#[cfg(target_os = "android")]
pub(crate) use android::{
    handoff_open_content_uri, handoff_reset_scan, handoff_reset_send, handoff_scan_error, handoff_scan_state,
    handoff_send_bundle, handoff_send_error, handoff_send_state, handoff_start_scan,
    handoff_take_import_intent, handoff_take_scan_result,
};
#[cfg(all(not(any(target_os = "android", target_arch = "wasm32")), has_window))]
pub(crate) use desktop::FIXED_WINDOW;
/// Linux and Windows read nothing back at startup (their crash monitor writes the bundle).
#[cfg(not(any(target_os = "android", target_os = "macos", target_arch = "wasm32")))]
pub(crate) use desktop::log_previous_exits;
#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
pub(crate) use desktop::{
    ClipboardBackend, activity_state, default_vfs, display_luminance, init, microphone_permission, open_url,
    os_info, poll_document_pick, query_safe_area, request_microphone_permission, set_keep_screen_on,
    start_document_pick, system_captions, system_locale, thermal_state, vibrate,
};
#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
pub use desktop::{GamepadDeviceInfo, enumerate_gamepads, gamepad_rumble, native_pad_axes};
#[cfg(all(not(any(target_os = "android", target_arch = "wasm32")), has_window))]
pub(crate) use desktop::{
    PerfHintSession, VsyncThread, build_event_loop, current_thread_id, monotonic_ns, set_frame_rate_hint,
    set_ime_cursor_area, set_soft_input_visible, start_vsync_thread, system_dark_appearance,
    thread_sched_sample,
};
/// The evdev event nodes game controllers are read from (`crate::evdev`); FreeBSD only.
#[cfg(target_os = "freebsd")]
pub(crate) use freebsd::EventDirectory as EventSource;
/// The battery and AC state of the `hw.acpi` sysctls.
#[cfg(target_os = "freebsd")]
pub(crate) use freebsd::acpi_power;
#[cfg(target_os = "ios")]
pub(crate) use ios::exit_immediately;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(crate) use linux::exit_immediately;
#[cfg(target_os = "macos")]
pub(crate) use macos::{exit_immediately, log_previous_exits};
#[cfg(target_arch = "wasm32")]
pub(crate) use web::exit_immediately;
#[cfg(windows)]
pub(crate) use windows::{cpu_model, exit_immediately, saved_games_dir};

/// Gamepads come from another backend here, so there are no event nodes to read.
#[cfg(not(target_os = "freebsd"))]
pub(crate) use crate::evdev::NoEventNodes as EventSource;

/// Sets the desktop application id on new windows (Wayland `app_id`, X11 `WM_CLASS`).
#[cfg(all(has_window, any(target_os = "linux", target_os = "freebsd")))]
pub(crate) use linux::with_app_id;

/// Windows, macOS and Android have no per-window application id; the attributes are unchanged.
#[cfg(all(has_window, not(any(target_os = "linux", target_os = "freebsd"))))]
pub(crate) fn with_app_id(
    attrs: winit::window::WindowAttributes,
    _app_id: &str,
) -> winit::window::WindowAttributes {
    #[cfg(not(target_arch = "wasm32"))]
    {
        attrs
    }
    #[cfg(target_arch = "wasm32")]
    {
        use winit::platform::web::WindowAttributesExtWebSys;
        web::with_canvas(attrs).with_append(true)
    }
}

/// TalkBack (ADR-3454). rustfmt sorts this `use` ahead of the desktop adapters.
#[cfg(all(feature = "accesskit-adapters", target_os = "android"))]
pub(crate) use android::accesskit_adapter;
/// The screen-reader bridge's OS adapter (`accesskit` feature, ADR-1998): AT-SPI on Linux, UI
/// Automation on Windows, NSAccessibility on macOS.
#[cfg(all(feature = "accesskit-adapters", target_os = "linux"))]
pub(crate) use linux::accesskit_adapter;
#[cfg(all(feature = "accesskit-adapters", target_os = "macos"))]
pub(crate) use macos::accesskit_adapter;
#[cfg(all(feature = "accesskit-adapters", windows))]
pub(crate) use windows::accesskit_adapter;

/// No OS adapter here (ADR-1998 § 6; Android is ADR-3454): the bridge and its platform tree still
/// work, and the agent reports why nothing reaches the OS.
#[cfg(all(
    feature = "accesskit-adapters",
    not(any(target_os = "linux", target_os = "android", target_os = "macos", windows))
))]
pub(crate) mod accesskit_adapter {
    use crate::accessibility::{AccessKitBridge, OsAccessKitAdapter};

    /// The adapter's name in the agent's report.
    pub(crate) const NAME: &str = "none";
    /// Nothing to attach, so the window is never hidden for it.
    pub(crate) const CREATE_HIDDEN: bool = false;

    /// Always refuses: AccessKit has no adapter wired up for this OS yet.
    pub(crate) fn create(
        _window: &winit::window::Window,
        _bridge: &AccessKitBridge,
    ) -> Result<Box<dyn OsAccessKitAdapter>, String> {
        Err("no AccessKit adapter for this OS yet (ADR-1998)".to_owned())
    }
}

/// Why the event loop could not be created.
#[cfg(has_window)]
#[derive(Debug, thiserror::Error)]
pub(crate) enum EventLoopSetupError {
    /// winit refused.
    #[error(transparent)]
    Winit(#[from] winit::error::EventLoopError),
    /// Android only: the app was not started through `regia::run_android`.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    #[error("AndroidAppHandle resource missing; start the app with regia::run_android")]
    MissingAndroidApp,
    /// macOS only: winit requires the event loop on the main thread, and `REGIA_WINIT_ANY_THREAD`
    /// cannot lift that.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    #[error(
        "on macOS the event loop must be created on the main thread (REGIA_WINIT_ANY_THREAD has no effect)"
    )]
    NotMainThread,
}

// File identity and link count (`crate::file_facts`, ADR-16773).
#[cfg(unix)]
pub(crate) use file_facts::{file_facts, path_facts, refuse_final_link};
#[cfg(target_arch = "wasm32")]
pub(crate) use web::{file_facts, path_facts, refuse_final_link};
/// Stable file identity through an open Windows handle.
#[cfg(windows)]
pub use windows::open_file_identity;
/// No-replace file move (ADR-8504).
#[cfg(windows)]
pub use windows::rename_no_replace;
#[cfg(windows)]
pub(crate) use windows::{file_facts, path_facts, refuse_final_link};

#[cfg(all(windows, has_window))]
pub(crate) use windows::install_alt_menu;

/// Puts the executable's icon resource 1 on a new window (Windows; ADR-14501). Other platforms
/// take the icon from the app bundle (macOS, iOS, Android) or the desktop entry (Linux).
#[cfg(all(windows, has_window))]
pub(crate) fn apply_exe_icon(window: &winit::window::Window) {
    let outcome = windows::apply_exe_icon(window);
    tracing::debug!(target: "regia_platform", ?outcome, "exe icon");
}

/// Puts the executable's icon resource 1 on a new window: nothing to do off Windows.
#[cfg(all(not(windows), has_window))]
pub(crate) fn apply_exe_icon(_window: &winit::window::Window) {}

// The exclusive fullscreen mode test before winit's switch (ADR-10274).
#[cfg(all(windows, has_window))]
pub(crate) use windows::test_exclusive_mode;

/// Exclusive fullscreen mode test (ADR-10274): Windows has a test call that changes nothing
/// (`CDS_TEST`). winit also panics when X11 (`expect` on the XRandR reply) or macOS (`assert` on
/// `CGDisplayCapture` / `CGDisplaySetDisplayMode`) refuses a listed mode, but neither offers a
/// test call, so the mode is passed as listed (a known issue in the ADR).
#[cfg(all(not(windows), has_window))]
pub(crate) fn test_exclusive_mode(_mode: &winit::monitor::VideoModeHandle) -> Result<(), i32> {
    Ok(())
}

// What a borderless window gets on a monitor, before the switch (ADR-20134): Wayland's logical size
// and fractional scale on Linux.
#[cfg(all(
    unix,
    not(any(target_os = "android", target_os = "macos", target_os = "ios")),
    has_window
))]
pub(crate) use linux::{fractional_scaling, fullscreen_extent};

/// What a borderless window gets on `monitor`: its rectangle, in physical pixels. winit sizes the
/// window to this same rectangle on Windows (`GetMonitorInfoW` in a per-monitor DPI aware process)
/// and reports the backing-store size on macOS.
#[cfg(all(
    not(all(unix, not(any(target_os = "android", target_os = "macos", target_os = "ios")))),
    has_window
))]
pub(crate) fn fullscreen_extent(
    monitor: &winit::monitor::MonitorHandle,
    _fractional: bool,
) -> crate::window::MonitorExtent {
    crate::window::MonitorExtent {
        physical_size: monitor.size().into(),
        scale_factor: monitor.scale_factor(),
    }
}

/// Whether a Wayland compositor draws windows at fractional scales: no Wayland here.
#[cfg(all(
    not(all(unix, not(any(target_os = "android", target_os = "macos", target_os = "ios")))),
    has_window
))]
pub(crate) fn fractional_scaling(_event_loop: &winit::event_loop::ActiveEventLoop) -> bool {
    false
}

// The host's UTC offset for wall-clock display (ADR-8586). Windows zone rules (KI-ED-070).
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
))]
mod local_time;
#[cfg(any(windows, test))]
mod tz_rules;
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
))]
pub(crate) use local_time::local_utc_offset_seconds;
#[cfg(windows)]
pub(crate) use windows::local_utc_offset_seconds;

/// No time zone reader on this target: wall times are shown in UTC.
#[cfg(any(target_os = "ios", target_arch = "wasm32"))]
pub(crate) fn local_utc_offset_seconds(_unix_secs: i64) -> Option<i32> {
    None
}

// The single-instance lock and the fast exit's per-OS parts (ADR-8833).
#[cfg(all(target_os = "android", has_window))]
pub(crate) use android::hide_window_now;
#[cfg(target_os = "android")]
pub(crate) use android::{instance_lock_dir, process_alive, raise_instance_window};
#[cfg(all(target_os = "ios", has_window))]
pub(crate) use ios::hide_window_now;
#[cfg(target_os = "ios")]
pub(crate) use ios::{instance_lock_dir, process_alive, raise_instance_window};
#[cfg(all(has_window, any(target_os = "linux", target_os = "freebsd")))]
pub(crate) use linux::hide_window_now;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(crate) use linux::{instance_lock_dir, process_alive, raise_instance_window};
#[cfg(all(target_os = "macos", has_window))]
pub(crate) use macos::hide_window_now;
#[cfg(target_os = "macos")]
pub(crate) use macos::{instance_lock_dir, process_alive, raise_instance_window};
#[cfg(target_arch = "wasm32")]
pub(crate) use web::{instance_lock_dir, process_alive, raise_instance_window};
#[cfg(all(windows, has_window))]
pub(crate) use windows::hide_window_now;
#[cfg(windows)]
pub(crate) use windows::{instance_lock_dir, process_alive, raise_instance_window};

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
))]
pub(crate) fn local_host_name() -> Option<String> {
    let mut name = [0u8; 256];
    // SAFETY: gethostname receives a writable buffer of the stated length.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } != 0 {
        return None;
    }
    let end = name.iter().position(|byte| *byte == 0)?;
    (end != 0).then(|| String::from_utf8_lossy(&name[..end]).into_owned())
}

#[cfg(windows)]
pub(crate) fn local_host_name() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
    let mut name = [0u16; 256];
    let mut length = name.len() as u32;
    // SAFETY: the buffer has length writable UTF-16 units and both pointers remain valid.
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, name.as_mut_ptr(), &mut length) } == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&name[..length as usize]))
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
pub(crate) fn local_host_name() -> Option<String> {
    None
}

/// Scoped Windows timer resolution used by display pacing.
#[cfg(windows)]
pub(crate) use windows::FrameTimerResolution;
// Cursor-grab backend classification and platform fallback seam (ADR-11565).
#[cfg(all(target_os = "android", has_window))]
pub(crate) use android::{apply_cursor_grab, cursor_grab_backend};
#[cfg(all(has_window, any(target_os = "linux", target_os = "freebsd")))]
pub(crate) use linux::{apply_cursor_grab, cursor_grab_backend};
#[cfg(all(target_os = "macos", has_window))]
pub(crate) use macos::{apply_cursor_grab, cursor_grab_backend};
#[cfg(all(windows, has_window))]
pub(crate) use windows::{apply_cursor_grab, cursor_grab_backend};

/// Generic cursor-grab fallback for other OSes with a winit window, iOS included (ADR-11565).
#[cfg(all(has_window, any(target_os = "ios", target_arch = "wasm32")))]
pub(crate) fn cursor_grab_backend(_window: &winit::window::Window) -> crate::cursor_grab::CursorGrabBackend {
    crate::cursor_grab::CursorGrabBackend::Other
}

/// Generic cursor-grab application for other OSes with a winit window, iOS included (ADR-11565).
#[cfg(all(has_window, any(target_os = "ios", target_arch = "wasm32")))]
pub(crate) fn apply_cursor_grab(
    window: &winit::window::Window,
    requested: crate::CursorGrab,
) -> Result<crate::cursor_grab::CursorGrabApplied, crate::cursor_grab::CursorGrabError> {
    crate::cursor_grab::apply_winit_cursor_grab(
        window,
        requested,
        crate::cursor_grab::CursorGrabBackend::Other,
    )
}

/// Returns freed stage-world pages to the OS where the allocator supports it (ADR-11304).
/// Other targets retain their allocator's normal reclamation policy.
pub(crate) fn reclaim_stage_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    linux::reclaim_stage_memory();
}

/// Pins the allocator's trim and mmap thresholds for a stage runner where the allocator
/// supports it (ADR-11415): `true` when applied. Other targets keep their allocator's policy.
#[cfg(has_window)]
pub(crate) fn pin_stage_allocator(policy: crate::stages::StageAllocatorPolicy) -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        linux::pin_stage_allocator(policy)
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        let _ = policy;
        false
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::process_memory_limit_bytes;
/// The test override of the session bus address the theme watcher connects to.
#[cfg(all(test, target_os = "linux", has_window))]
pub(crate) use linux::set_session_bus_override;
/// The native Linux XDG Desktop Portal Settings theme watcher behind `crate::system_theme`.
#[cfg(all(target_os = "linux", has_window))]
pub(crate) use linux::start_linux_theme_feed;
/// The Wayland drop listener behind `crate::os_drop::OsDropListener` (ADR-14937).
#[cfg(all(target_os = "linux", has_window))]
pub(crate) use linux::{WaylandDropWorker, start_wayland_drop};
#[cfg(windows)]
pub(crate) use windows::process_memory_limit_bytes;
#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn process_memory_limit_bytes() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
pub use linux::WaylandPhysicalKeyboard;

// Browser services never fall through to the native desktop implementation (ADR-11302).
#[cfg(target_arch = "wasm32")]
pub(crate) use web::{
    ClipboardBackend, activity_state, default_vfs, display_luminance, init, log_previous_exits,
    microphone_permission, open_url, os_info, poll_document_pick, query_safe_area,
    request_microphone_permission, set_keep_screen_on, start_document_pick, system_captions, system_locale,
    thermal_state, vibrate,
};
#[cfg(all(target_arch = "wasm32", has_window))]
pub(crate) use web::{
    FIXED_WINDOW, PerfHintSession, VsyncThread, build_event_loop, current_thread_id, hide_window_now,
    monotonic_ns, set_frame_rate_hint, set_ime_cursor_area, set_soft_input_visible, start_vsync_thread,
    system_dark_appearance, thread_sched_sample,
};
#[cfg(target_arch = "wasm32")]
pub use web::{GamepadDeviceInfo, enumerate_gamepads, gamepad_rumble, native_pad_axes};

#[cfg(target_arch = "wasm32")]
pub use web::set_web_canvas;

#[cfg(all(target_arch = "wasm32", has_window))]
pub(crate) use web::notify_web_loop_stopped;

#[cfg(target_arch = "wasm32")]
pub use web::{
    WebContentEvent, WebContentFailure, WebContentSink, WebContentStore, WebFetchAbort, WebFetchError,
    preload_web_assets, web_fetch_content, web_page_origin, web_same_origin_dir,
};

#[cfg(target_arch = "wasm32")]
pub use web::{
    install_web_page_listeners, push_web_page_event, remove_web_page_listeners, take_web_page_events,
    web_page_hidden,
};

#[cfg(target_arch = "wasm32")]
pub(crate) use web::unix_millis;

// The active keyboard layout's physical-to-logical table (`crate::keymap`, ADR-14602).
#[cfg(target_os = "linux")]
#[path = "linux/keymap.rs"]
mod linux_keymap;
#[cfg(target_os = "macos")]
#[path = "macos/keymap.rs"]
mod macos_keymap;
#[cfg(windows)]
#[path = "windows/keymap.rs"]
mod windows_keymap;

#[cfg(target_os = "android")]
pub(crate) use android::{keymap_name, read_keymap};
#[cfg(target_os = "linux")]
pub(crate) use linux_keymap::{keymap_from_xkb_text, keymap_name, read_keymap};
#[cfg(target_os = "macos")]
pub(crate) use macos_keymap::{keymap_name, read_keymap};
#[cfg(windows)]
pub(crate) use windows_keymap::{keymap_name, read_keymap};

/// iOS, the web and the BSDs have no keymap query; callers keep their preset.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos", windows)))]
pub(crate) fn read_keymap() -> Option<crate::keymap::OsKeymap> {
    None
}

/// iOS, the web and the BSDs have no keymap query.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos", windows)))]
pub(crate) fn keymap_name() -> Option<String> {
    None
}

// The folders installed ICC profiles live in (`crate::icc`, ADR-16019).
#[cfg(all(unix, not(any(target_os = "android", target_os = "macos", target_os = "ios"))))]
pub(crate) use linux::icc_profile_dirs;
#[cfg(target_os = "macos")]
pub(crate) use macos::icc_profile_dirs;
#[cfg(windows)]
pub(crate) use windows::icc_profile_dirs;

/// Android, iOS and the web have no profile folder an app can read.
#[cfg(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))]
pub(crate) fn icc_profile_dirs() -> Vec<std::path::PathBuf> {
    Vec::new()
}

/// Desktop focus changes can background a running game without a suspend or occlusion event.
#[cfg(has_window)]
pub(crate) const PACE_BACKGROUND_WINDOWS: bool = cfg!(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "macos",
    windows
));

#[cfg(test)]
mod kib_windows_network_cfg_tests {
    /// Collects the contiguous attribute block immediately preceding the first item whose trimmed
    /// line starts with `signature`, stopping at the preceding statement or block delimiter.
    fn leading_attr_block(source: &str, signature: &str) -> Result<String, String> {
        let lines: Vec<&str> = source.lines().collect();
        let idx = lines
            .iter()
            .position(|line| line.trim_start().starts_with(signature))
            .ok_or_else(|| format!("missing item `{signature}`"))?;
        let mut block = Vec::new();
        for line in lines[..idx].iter().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("///") || trimmed.starts_with("//") {
                continue;
            }
            if trimmed.ends_with(';') || trimmed.ends_with('}') || trimmed.ends_with('{') {
                break;
            }
            block.push(trimmed);
        }
        block.reverse();
        Ok(block.join(" "))
    }

    /// Verifies that Windows `exclusive_devmode` is owned by `has_window` (and `test`) without any
    /// `allow(...)` lint suppression, while keeping `test_exclusive_mode` window-gated and the
    /// unit test module active under `#[cfg(test)]`.
    fn validate_exclusive_devmode_cfg(windows_rs: &str) -> Result<(), String> {
        let devmode_attrs = leading_attr_block(windows_rs, "fn exclusive_devmode(")?;
        if devmode_attrs.contains("allow(") {
            return Err(format!(
                "`exclusive_devmode` must not suppress warnings with allow attributes: {devmode_attrs}"
            ));
        }
        let compact: String = devmode_attrs.chars().filter(|c| !c.is_whitespace()).collect();
        let has_window_gate =
            compact.contains("#[cfg(any(has_window,test))]") || compact.contains("#[cfg(has_window)]");
        if !has_window_gate {
            return Err(format!(
                "`exclusive_devmode` must be gated by `has_window` (or `any(has_window, test)`): {devmode_attrs}"
            ));
        }

        let test_mode_attrs = leading_attr_block(windows_rs, "pub(crate) fn test_exclusive_mode(")?;
        if test_mode_attrs.contains("allow(") {
            return Err(format!(
                "`test_exclusive_mode` must not use allow attributes: {test_mode_attrs}"
            ));
        }
        let compact_test_mode: String = test_mode_attrs.chars().filter(|c| !c.is_whitespace()).collect();
        if !compact_test_mode.contains("#[cfg(has_window)]") {
            return Err(format!(
                "`test_exclusive_mode` must remain gated by `#[cfg(has_window)]`: {test_mode_attrs}"
            ));
        }

        let tests_attrs = leading_attr_block(windows_rs, "mod exclusive_devmode_tests")?;
        let compact_tests: String = tests_attrs.chars().filter(|c| !c.is_whitespace()).collect();
        if !compact_tests.contains("#[cfg(test)]") {
            return Err(format!(
                "`exclusive_devmode_tests` must remain `#[cfg(test)]`: {tests_attrs}"
            ));
        }

        if !windows_rs.contains("let devmode = exclusive_devmode(") {
            return Err("`test_exclusive_mode` must call `exclusive_devmode`".into());
        }
        if !windows_rs.contains("fn the_exclusive_request_names_size_depth_and_whole_hertz(") {
            return Err("existing exclusive-mode conversion test must remain intact".into());
        }
        Ok(())
    }

    /// Windows `exclusive_devmode` compiles out in window-less library builds without allow
    /// attributes while preserving the exclusive-mode conversion test module.
    #[test]
    fn kib_windows_network_cfg_exclusive_devmode_ownership_has_no_allow() {
        let windows_rs = include_str!("windows.rs");
        if let Err(err) = validate_exclusive_devmode_cfg(windows_rs) {
            panic!("{err}");
        }
    }

    /// Ungated or `allow(dead_code)`-suppressed `exclusive_devmode` declarations are refused.
    #[test]
    fn kib_windows_network_cfg_refuses_ungated_and_allow_suppressed_devmode() {
        let base = r#"
mod alt_menu_native;
#[cfg(has_window)]
pub(crate) fn test_exclusive_mode() { let devmode = exclusive_devmode(); }
#[cfg(test)]
mod exclusive_devmode_tests {
    fn the_exclusive_request_names_size_depth_and_whole_hertz() {}
}
"#;
        let ungated = format!("mod alt_menu_native;\nfn exclusive_devmode() {{}}\n{base}");
        let err = validate_exclusive_devmode_cfg(&ungated).expect_err("ungated must be refused");
        assert!(err.contains("must be gated by `has_window`"), "{err}");

        let allow_dead = format!(
            "mod alt_menu_native;\n#[allow(dead_code)]\n#[cfg(any(has_window, test))]\nfn exclusive_devmode() {{}}\n{base}"
        );
        let err = validate_exclusive_devmode_cfg(&allow_dead).expect_err("allow(dead_code) must be refused");
        assert!(err.contains("allow attributes"), "{err}");

        let cfg_attr_allow = format!(
            "mod alt_menu_native;\n#[cfg_attr(\n    not(has_window),\n    allow(dead_code)\n)]\nfn exclusive_devmode() {{}}\n{base}"
        );
        let err =
            validate_exclusive_devmode_cfg(&cfg_attr_allow).expect_err("cfg_attr allow must be refused");
        assert!(err.contains("allow attributes"), "{err}");
    }

    /// `has_window` tracks the `window` feature (or Android), so headless Windows builds with
    /// default features disabled omit window-only code.
    #[test]
    fn kib_windows_network_cfg_has_window_matches_feature_configuration() {
        assert_eq!(
            cfg!(has_window),
            cfg!(any(feature = "window", target_os = "android"))
        );
        let build_rs = include_str!("../../build.rs");
        assert!(build_rs.contains("CARGO_FEATURE_WINDOW"));
        assert!(build_rs.contains("cargo::rustc-cfg=has_window"));
    }

    /// Exclusive-mode refusal planning and mode selection remain available in both windowed and
    /// headless (`--no-default-features`) feature branches.
    #[test]
    fn kib_windows_network_cfg_exclusive_mode_planning_works_in_both_feature_branches() {
        use crate::display_modes::{
            EXCLUSIVE_MODE_REFUSED, FULLSCREEN_NO_MONITOR, FullscreenPlan, MonitorInfo, VideoModeInfo,
            VideoModeRequest, choose_video_mode, plan_fullscreen,
        };
        use crate::window::WindowMode;

        let modes = [
            VideoModeInfo {
                size: (1920, 1080),
                refresh_millihertz: 60_000,
                bit_depth: 32,
            },
            VideoModeInfo {
                size: (2560, 1440),
                refresh_millihertz: 143_000,
                bit_depth: 32,
            },
        ];
        let picked = choose_video_mode(&modes, Some((2560, 1440)), Some(143_000));
        assert_eq!(picked, Some(1));

        let monitors = [MonitorInfo {
            name: Some(r"\\.\DISPLAY1".to_owned()),
            physical_size: (2560, 1440),
            position: (0, 0),
            scale_factor: 1.0,
            refresh_millihertz: Some(143_000),
            primary: true,
            current: true,
            video_modes: modes.to_vec(),
        }];
        let req = WindowMode::ExclusiveFullscreen(VideoModeRequest {
            size: Some((2560, 1440)),
            refresh_millihertz: Some(143_000),
            monitor: Some(0),
        });
        assert_eq!(
            plan_fullscreen(req, None, false, None, &monitors, Some(0)),
            Ok(FullscreenPlan::Exclusive {
                monitor: 0,
                mode: 1,
                chosen: modes[1],
                note: None,
            })
        );
        assert_eq!(
            plan_fullscreen(req, None, false, None, &[], None),
            Err(FULLSCREEN_NO_MONITOR)
        );
        assert_eq!(EXCLUSIVE_MODE_REFUSED, "exclusive_mode_refused");
    }
}
