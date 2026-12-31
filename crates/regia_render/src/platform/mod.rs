// SPDX-License-Identifier: MPL-2.0
//! Platform seams of the renderer (`docs/04-conventions.md` § 8).

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    windows,
    target_arch = "wasm32"
)))]
mod other;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "freebsd")]
pub(crate) use freebsd::{
    at_exit, device_allocated_bytes, keeps_vulkan_drivers_loaded, lower_current_thread_priority,
    macos_system_version_plist, monotonic_clock_ns, process_age,
};
#[cfg(target_os = "ios")]
pub(crate) use ios::{
    at_exit, device_allocated_bytes, keeps_vulkan_drivers_loaded, lower_current_thread_priority,
    macos_system_version_plist, process_age,
};
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::{
    at_exit, device_allocated_bytes, keeps_vulkan_drivers_loaded, lower_current_thread_priority,
    macos_system_version_plist, process_age,
};
#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
pub(crate) use linux::{at_exit_with_status, exit_now};
#[cfg(target_os = "macos")]
pub(crate) use macos::{
    at_exit, device_allocated_bytes, keeps_vulkan_drivers_loaded, lower_current_thread_priority,
    macos_system_version_plist, process_age,
};
#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    windows,
    target_arch = "wasm32"
)))]
pub(crate) use other::{
    at_exit, device_allocated_bytes, keeps_vulkan_drivers_loaded, lower_current_thread_priority,
    macos_system_version_plist, process_age,
};
#[cfg(windows)]
pub(crate) use windows::dynamic_dxc_loaded;
#[cfg(windows)]
pub(crate) use windows::{
    at_exit, device_allocated_bytes, keeps_vulkan_drivers_loaded, lower_current_thread_priority,
    macos_system_version_plist, process_age,
};

#[cfg(target_os = "ios")]
pub(crate) use ios::release_stale_metal_layers;

// The clock driver present times are reported in (ADR-14604): only Linux, Android and FreeBSD
// (`freebsd.rs`) map it to `std::time::Instant` (all read `CLOCK_MONOTONIC`), so only their present
// timing reads driver timestamps; elsewhere present timing keeps its CPU stamps and needs no clock.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::monotonic_clock_ns;

/// Removes the layers earlier surfaces left in `window`'s view (ADR-10913): only iOS adds a new
/// `CAMetalLayer` to the view for each surface, so elsewhere there is nothing to remove.
#[cfg(not(target_os = "ios"))]
pub(crate) fn release_stale_metal_layers(_window: &regia_platform::OsWindow) -> usize {
    0
}

/// Whether this process has `dxcompiler.dll` loaded (ADR-10121): never off Windows (no DX12).
#[cfg(not(windows))]
pub(crate) fn dynamic_dxc_loaded() -> bool {
    false
}
#[cfg(target_os = "macos")]
pub(crate) use macos::CALLS_PRE_PRESENT_NOTIFY;

/// Whether a present calls winit's `pre_present_notify` (ADR-8784, ADR-10907). Only Wayland
/// implements it (its frame callback is how the runner sees a hidden workspace); iOS, which has no
/// platform file of its own, waits for the main thread as macOS does and never calls it.
#[cfg(not(target_os = "macos"))]
pub(crate) const CALLS_PRE_PRESENT_NOTIFY: bool = !cfg!(target_os = "ios");

#[cfg(target_os = "linux")]
pub(crate) use linux::{NativeSubmission, present_native_splash};
#[cfg(not(target_os = "linux"))]
pub(crate) type NativeSubmission = ();
#[cfg(windows)]
pub(crate) use windows::present_native_splash;

/// Submits the CPU frame on a backend that can hand the same native window to a swapchain.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn submit_splash(
    window: &std::sync::Arc<regia_platform::OsWindow>,
    splash: &crate::BootSplash,
) -> Result<NativeSubmission, Box<dyn std::error::Error>> {
    let size = window.inner_size();
    let frame = crate::boot::native::Frame::compose(splash, size.width, size.height)?;
    present_native_splash(window, &frame)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn submit_splash(
    _: &std::sync::Arc<regia_platform::OsWindow>,
    _: &crate::BootSplash,
) -> Result<NativeSubmission, Box<dyn std::error::Error>> {
    Err("native window has no pre-device software presenter".into())
}

// Browser seams (ADR-11302): no native priority, process-age, device-memory or driver calls.
#[cfg(target_arch = "wasm32")]
pub(crate) mod web;
#[cfg(target_arch = "wasm32")]
pub(crate) use web::{
    at_exit, browser_backends, device_allocated_bytes, keeps_vulkan_drivers_loaded,
    lower_current_thread_priority, macos_system_version_plist, process_age,
};

#[cfg(all(target_os = "linux", regia_acquire_poll))]
pub(crate) use linux::arm_acquire_poll;

/// Backends without a bounded acquire keep the last presented image while backgrounded.
#[cfg(not(all(target_os = "linux", regia_acquire_poll)))]
pub(crate) fn arm_acquire_poll(_: &wgpu::Surface<'_>) -> bool {
    false
}
