// SPDX-License-Identifier: MPL-2.0
//! Hyprland XWayland preference policy and explicit overrides (ADR-11296).
use regia_platform::window_backend::prefer_xwayland;

#[test]
fn hyprland_prefers_xwayland_only_with_a_display_and_no_native_override() {
    assert!(prefer_xwayland(None, Some("Hyprland"), true));
    assert!(prefer_xwayland(None, Some("wayland:HYPRLAND"), true));
    assert!(!prefer_xwayland(None, Some("Hyprland"), false));
    assert!(!prefer_xwayland(Some("native"), Some("Hyprland"), true));
    assert!(!prefer_xwayland(Some("wayland"), Some("Hyprland"), true));
    assert!(!prefer_xwayland(None, Some("KDE"), true));
    assert!(prefer_xwayland(Some("x11"), Some("KDE"), true));
    assert!(!prefer_xwayland(Some("x11"), Some("KDE"), false));
}
