// SPDX-License-Identifier: MPL-2.0
//! Linux window-backend preference (ADR-11296).

/// Whether to request X11 (XWayland on a Wayland desktop) before creating the event loop.
/// `setting` is `REGIA_WINDOW_BACKEND`: `x11` forces X11 when DISPLAY exists;
/// `native` or `wayland` disables the Hyprland preference; other values mean automatic.
/// `desktop` is XDG_CURRENT_DESKTOP (colon-delimited). No environment is modified.
#[must_use]
pub fn prefer_xwayland(setting: Option<&str>, desktop: Option<&str>, has_display: bool) -> bool {
    if !has_display {
        return false;
    }
    match setting {
        Some("x11") => true,
        Some("native" | "wayland") => false,
        _ => desktop.is_some_and(|d| d.split(':').any(|v| v.eq_ignore_ascii_case("hyprland"))),
    }
}

/// Current process preference, read before event-loop creation. False on other OSes.
#[must_use]
pub fn xwayland_preferred() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let setting = regia_core::brand::env_var("REGIA_WINDOW_BACKEND").ok();
    let desktop = regia_core::brand::env_var("XDG_CURRENT_DESKTOP").ok();
    let has_display = regia_core::brand::env_var("DISPLAY").is_ok_and(|d| !d.is_empty());
    prefer_xwayland(setting.as_deref(), desktop.as_deref(), has_display)
}
