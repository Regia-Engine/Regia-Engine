//! Regia patch (ADR-14604): `VK_KHR_present_id` and `VK_KHR_present_wait` for present timing.
//!
//! Upstream wgpu-hal enables neither extension, so a host cannot learn when a present reached the
//! display on drivers without `VK_GOOGLE_display_timing` (desktop NVIDIA and Mesa expose present
//! wait instead). With [`set_present_wait_wanted`] on, `Adapter::open_with_callback` enables both
//! extensions and their features when the adapter offers them, the native swapchain chains a
//! `VkPresentIdKHR` to the present that [`Surface::regia_set_next_present_id`] tagged, and
//! [`Surface::regia_wait_for_present`] calls `vkWaitForPresentKHR` under the surface's swapchain
//! lock (the specification makes the swapchain externally synchronized for that call, the same
//! lock acquire and present take). Original Regia code; the decision below is plain booleans so
//! `crates/regia_core/tests/vulkan_present_wait.rs` compiles this file on its own.
//!
//! [`Surface::regia_set_next_present_id`]: super::Surface::regia_set_next_present_id
//! [`Surface::regia_wait_for_present`]: super::Surface::regia_wait_for_present

use core::sync::atomic::{AtomicBool, Ordering};

/// Whether devices opened from now on enable present id and present wait when the adapter
/// offers them. Off by default, so a device the host never presents with is created as upstream
/// creates it.
static PRESENT_WAIT_WANTED: AtomicBool = AtomicBool::new(false);

/// Asks devices opened after this call to enable `VK_KHR_present_id` and `VK_KHR_present_wait`
/// (with their `presentId` and `presentWait` features) when the adapter supports both. Devices
/// already open are unchanged.
pub fn set_present_wait_wanted(wanted: bool) {
    PRESENT_WAIT_WANTED.store(wanted, Ordering::Relaxed);
}

/// Whether [`set_present_wait_wanted`] is on.
#[must_use]
pub fn present_wait_wanted() -> bool {
    PRESENT_WAIT_WANTED.load(Ordering::Relaxed)
}

/// Whether a device opens with present id and present wait: the host asked for it, the device
/// enables `VK_KHR_swapchain` (both extensions depend on it), the adapter lists both extensions,
/// and its features report both `presentId` and `presentWait` (an extension may be listed with
/// its feature unsupported).
#[must_use]
pub(crate) const fn enable_present_wait(
    wanted: bool,
    swapchain_enabled: bool,
    extensions_listed: bool,
    features_supported: bool,
) -> bool {
    wanted && swapchain_enabled && extensions_listed && features_supported
}

/// What one `vkWaitForPresentKHR` poll learned about a present id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentWaitPoll {
    /// The present with this id, or a later one, has been shown (`VK_SUCCESS` or
    /// `VK_SUBOPTIMAL_KHR`).
    Presented,
    /// Not shown yet within the timeout (`VK_TIMEOUT`).
    Pending,
}

/// Maps a `vkWaitForPresentKHR` result code (as a raw `VkResult` value) to a poll outcome; any
/// other code is the error the caller returns. `0` is `VK_SUCCESS`, `2` `VK_TIMEOUT` and
/// `1000001003` `VK_SUBOPTIMAL_KHR`.
pub(crate) const fn classify_wait_result(code: i32) -> Result<PresentWaitPoll, i32> {
    match code {
        0 | 1_000_001_003 => Ok(PresentWaitPoll::Presented),
        2 => Ok(PresentWaitPoll::Pending),
        other => Err(other),
    }
}
