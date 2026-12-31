// SPDX-License-Identifier: MPL-2.0
//! Browser services (ADR-11302). Native-only services refuse access explicitly.
//! This seam does not supply a browser frame host or synchronous fetch-backed mounts.

use std::time::Duration;

use regia_app::prelude::World;
#[cfg(has_window)]
use winit::event_loop::EventLoop;

#[cfg(has_window)]
use super::EventLoopSetupError;
use crate::services::{DisplayLuminance, SafeArea, ServiceError};
use crate::vfs::Vfs;

/// The browser has no file identity or link count.
pub(crate) fn file_facts(_file: &std::fs::File) -> std::io::Result<crate::file_facts::FileFacts> {
    Ok(crate::file_facts::FileFacts::UNKNOWN)
}

/// The browser has no file identity or link count.
pub(crate) fn path_facts(_path: &std::path::Path) -> std::io::Result<crate::file_facts::FileFacts> {
    Ok(crate::file_facts::FileFacts::UNKNOWN)
}

/// The browser opens no files.
pub(crate) fn refuse_final_link(_options: &mut std::fs::OpenOptions) {}

/// Opens a browser tab only if the current user activation permits it.
pub(crate) fn open_url(url: &str) -> Result<(), ServiceError> {
    let window = web_sys::window().ok_or(ServiceError::Unsupported("browser window unavailable"))?;
    let opened = window
        .open_with_url_and_target_and_features(url, "_blank", "noopener,noreferrer")
        .map_err(|error| ServiceError::Os {
            operation: "open_url",
            message: format!("{error:?}"),
        })?;
    // With noopener the browser may deliberately return null even on success.
    drop(opened);
    Ok(())
}

/// Browser language preference; no locale is inferred from the user agent.
pub(crate) fn system_locale() -> Option<String> {
    web_sys::window()?.navigator().language()
}

/// Browser runtime identity; physical hardware details are intentionally unknown.
pub(crate) fn os_info() -> crate::services::OsInfo {
    let mut info = crate::services::OsInfo::unknown();
    info.os = "web".into();
    info
}

/// No browser caption preference is exposed through this service.
#[cfg(not(windows))]
pub(crate) fn system_captions() -> Option<bool> {
    None
}

#[cfg(has_window)]
pub(crate) fn build_event_loop(_world: &mut World) -> Result<EventLoop<()>, EventLoopSetupError> {
    Ok(EventLoop::builder().build()?)
}

/// No native service threads are created in a browser.
pub(crate) fn init(_world: &World) {}

/// Desktop development mounts (see the table in `crate::vfs`).
pub(crate) fn default_vfs(_world: &World) -> Vfs {
    // Fetch and persistent browser storage require asynchronous sources, not host directories.
    Vfs::new()
}

/// The synchronous native clipboard API cannot wait for the browser permission promise.
#[derive(Default)]
pub(crate) struct ClipboardBackend;

impl ClipboardBackend {
    pub(crate) fn get_text(&self) -> Result<String, ServiceError> {
        Err(ServiceError::Unsupported(
            "browser clipboard requires an asynchronous user gesture",
        ))
    }

    pub(crate) fn set_text(&self, _text: &str) -> Result<(), ServiceError> {
        Err(ServiceError::Unsupported(
            "browser clipboard requires an asynchronous user gesture",
        ))
    }
}

/// CSS safe-area integration is not installed yet.
pub(crate) fn query_safe_area() -> Option<SafeArea> {
    None
}

/// Browser vibration is not connected to the synchronous native API.
pub(crate) fn vibrate(_duration: Duration, _amplitude: f32) -> Result<(), ServiceError> {
    Err(ServiceError::Unsupported("browser vibration is unavailable"))
}

/// Browser canvas dimensions are controlled by the page and resize callbacks.
#[cfg(has_window)]
pub(crate) const FIXED_WINDOW: bool = false;

/// Wake Lock is not requested implicitly.
#[cfg(not(target_os = "ios"))]
pub(crate) fn set_keep_screen_on(_on: bool) {}

/// Microphone capture is unavailable until an explicit browser permission bridge exists.
pub(crate) fn microphone_permission() -> crate::services::MicrophonePermission {
    crate::services::MicrophonePermission::Denied { can_prompt: false }
}

pub(crate) fn request_microphone_permission() {}

/// The system document picker is Android only.
pub(crate) fn start_document_pick(_mimes: &str) -> Result<(), crate::services::ServiceError> {
    Err(crate::services::ServiceError::Unsupported(
        "pick_document: the system document picker is Android only",
    ))
}

/// Never reached: [`start_document_pick`] always fails here.
pub(crate) fn poll_document_pick() -> Option<crate::services::PickResult> {
    None
}

/// Browser text input overlays are not installed yet.
#[cfg(has_window)]
pub(crate) fn set_soft_input_visible(_visible: bool) {}

/// Places the input method's candidate window next to `rect` (`[x, y, w, h]`, physical px from
/// the window's top-left; ADR-7208).
#[cfg(has_window)]
pub(crate) fn set_ime_cursor_area(_window: &winit::window::Window, _rect: [f32; 4]) {}

/// Device identity returned by the platform enumeration API.
pub struct GamepadDeviceInfo {
    /// Backend device id.
    pub id: i32,
    /// Device name.
    pub name: String,
}

/// Gamepad discovery is delegated to the input backend.
pub fn enumerate_gamepads() -> Vec<GamepadDeviceInfo> {
    Vec::new()
}

/// `None` in the browser: controller axes belong to the input backend.
pub fn native_pad_axes() -> Option<Vec<crate::NativePadAxes>> {
    None
}

/// Rumble requires a browser input backend with actuator support.
pub fn gamepad_rumble(_device_id: i32, _strength: f32, _duration: Duration) -> Result<(), ServiceError> {
    Err(ServiceError::Unsupported("browser rumble is unavailable"))
}

/// Browser appearance is not queried here.
#[cfg(has_window)]
pub(crate) fn system_dark_appearance() -> Option<bool> {
    None
}

/// Browser display luminance is unknown.
pub(crate) fn display_luminance() -> DisplayLuminance {
    DisplayLuminance::default()
}

/// Browser thermal pressure is unknown.
pub(crate) fn thermal_state() -> Option<crate::services::ThermalState> {
    None
}

/// Browser frames must be driven by requestAnimationFrame, never a native vsync thread.
#[cfg(has_window)]
pub(crate) struct VsyncThread;

#[cfg(has_window)]
impl VsyncThread {
    /// Never called: [`start_vsync_thread`] makes none.
    pub(crate) fn set_active(&self, _active: bool) {}

    /// Never called: [`start_vsync_thread`] makes none.
    pub(crate) fn thread_id(&self) -> Option<i32> {
        None
    }
}

/// No performance hint API on the browser (ADR-11302): [`PerfHintSession::open`] gives `None`.
#[cfg(has_window)]
pub(crate) struct PerfHintSession;

#[cfg(has_window)]
impl PerfHintSession {
    /// Always `None` here.
    pub(crate) fn open(_threads: &[i32], _target_ns: i64) -> Option<Self> {
        None
    }

    /// Never called: [`Self::open`] makes none.
    pub(crate) fn set_target(&mut self, _target_ns: i64) -> bool {
        false
    }

    /// Never called: [`Self::open`] makes none.
    pub(crate) fn report(&mut self, _actual_ns: i64) -> bool {
        false
    }
}

/// No thread ids are needed without a performance hint API.
#[cfg(has_window)]
pub(crate) fn current_thread_id() -> i32 {
    0
}

/// No scheduler counters in the pacing trace here (ADR-5946): `None`.
#[cfg(has_window)]
pub(crate) fn thread_sched_sample() -> Option<crate::frame_pacing::SchedSample> {
    None
}

/// Browser frame callbacks do not create a native tick-source thread.
#[cfg(has_window)]
pub(crate) fn start_vsync_thread(
    _ticks: std::sync::Arc<crate::frame_pacing::VsyncTicks>,
) -> Option<VsyncThread> {
    None
}

/// Unused without a tick source.
#[cfg(has_window)]
pub(crate) fn monotonic_ns() -> u64 {
    0
}

/// Browser frame cadence is controlled by the browser.
#[cfg(all(has_window, not(target_os = "ios")))]
pub(crate) fn set_frame_rate_hint(_window: &winit::window::Window, _fps: f32) {}

/// Browser visibility integration is owned by the browser frame host.
pub(crate) fn activity_state() -> Option<(bool, bool)> {
    None
}

/// No native previous-process crash report to read.
pub(crate) fn log_previous_exits() {}

/// A browser tab has no native process exit. Throw to its host instead of exiting the page.
pub(crate) fn exit_immediately(code: i32) -> ! {
    wasm_bindgen::throw_str(&format!("web_process_exit_unsupported: {code}"))
}

/// Tabs do not participate in native per-user process locks.
pub(crate) fn instance_lock_dir() -> Option<(std::path::PathBuf, String)> {
    None
}

/// Browser processes cannot inspect host process ids.
pub(crate) fn process_alive(_pid: u32) -> Option<bool> {
    None
}

/// The page cannot raise another tab by native process id.
pub(crate) fn raise_instance_window(_pid: u32) -> bool {
    false
}

/// Hides only this window's canvas; never closes the browser or other tabs.
#[cfg(has_window)]
pub(crate) fn hide_window_now(window: &winit::window::Window) -> &'static str {
    use winit::platform::web::WindowExtWebSys;
    if let Some(canvas) = window.canvas()
        && canvas.style().set_property("display", "none").is_ok()
    {
        return "web: canvas hidden";
    }
    "web: canvas hide unavailable"
}

thread_local! {
    static GAME_CANVAS: std::cell::RefCell<Option<web_sys::HtmlCanvasElement>> = const { std::cell::RefCell::new(None) };
}

/// Selects the canvas for the next browser window. Set it before starting the app's event loop.
/// Pass `None` after stopping the app to release the host's retained canvas reference.
pub fn set_web_canvas(canvas: Option<web_sys::HtmlCanvasElement>) {
    GAME_CANVAS.with_borrow_mut(|slot| *slot = canvas);
}

#[cfg(has_window)]
pub(crate) fn with_canvas(attrs: winit::window::WindowAttributes) -> winit::window::WindowAttributes {
    use winit::platform::web::WindowAttributesExtWebSys;
    GAME_CANVAS.with_borrow(|canvas| attrs.with_canvas(canvas.clone()))
}

/// Notifies an embedding host after winit has ended the browser event loop.
#[cfg(has_window)]
pub(crate) fn notify_web_loop_stopped() -> Result<(), ServiceError> {
    let window = web_sys::window().ok_or(ServiceError::Unsupported("browser window unavailable"))?;
    let failed = |error| ServiceError::Os {
        operation: "notify_web_loop_stopped",
        message: format!("{error:?}"),
    };
    let event = web_sys::Event::new("regia-web-stopped").map_err(failed)?;
    window.dispatch_event(&event).map_err(failed)?;
    Ok(())
}

#[path = "web_fetch.rs"]
mod fetch;
pub use fetch::{WebFetchError, preload_web_assets, web_same_origin_dir};

#[path = "web_content.rs"]
mod content;
pub use content::{
    WebContentEvent, WebContentFailure, WebContentSink, WebContentStore, WebFetchAbort, web_fetch_content,
    web_page_origin,
};

#[path = "web_page.rs"]
mod page;
pub use page::{
    install_web_page_listeners, push_web_page_event, remove_web_page_listeners, take_web_page_events,
    web_page_hidden,
};

/// Browser wall time for crash diagnostics, independent of simulation/frame time.
pub(crate) fn unix_millis() -> u64 {
    js_sys::Date::now() as u64
}
