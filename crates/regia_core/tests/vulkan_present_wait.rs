// SPDX-License-Identifier: MPL-2.0
//! Portable check of the vendored wgpu-hal's present id and present wait rules (ADR-14604): when a
//! device opens with `VK_KHR_present_id` and `VK_KHR_present_wait`, and how a
//! `vkWaitForPresentKHR` result reads as a poll.

#[path = "../../../vendor/wgpu-hal/src/vulkan/regia_present_wait.rs"]
mod regia_present_wait;

use regia_present_wait::{
    PresentWaitPoll, classify_wait_result, enable_present_wait, present_wait_wanted, set_present_wait_wanted,
};

/// Both extensions are enabled only when the host asked, the device enables the swapchain, the
/// adapter lists both extensions and reports both features.
#[test]
fn present_wait_needs_every_condition() {
    assert!(enable_present_wait(true, true, true, true));
    assert!(!enable_present_wait(false, true, true, true));
    assert!(!enable_present_wait(true, false, true, true));
    assert!(!enable_present_wait(true, true, false, true));
    assert!(!enable_present_wait(true, true, true, false));
}

/// The host's request is off until set, and follows the last call.
#[test]
fn the_request_is_off_until_set() {
    assert!(!present_wait_wanted());
    set_present_wait_wanted(true);
    assert!(present_wait_wanted());
    set_present_wait_wanted(false);
    assert!(!present_wait_wanted());
}

/// `VK_SUCCESS` and `VK_SUBOPTIMAL_KHR` mean shown, `VK_TIMEOUT` not yet; every other code
/// (`VK_ERROR_OUT_OF_DATE_KHR`, `VK_ERROR_DEVICE_LOST`, ...) is an error the caller sees.
#[test]
fn wait_results_read_as_polls() {
    assert_eq!(classify_wait_result(0), Ok(PresentWaitPoll::Presented));
    assert_eq!(
        classify_wait_result(1_000_001_003),
        Ok(PresentWaitPoll::Presented)
    );
    assert_eq!(classify_wait_result(2), Ok(PresentWaitPoll::Pending));
    assert_eq!(classify_wait_result(-1_000_001_004), Err(-1_000_001_004));
    assert_eq!(classify_wait_result(-4), Err(-4));
}
