// SPDX-License-Identifier: MPL-2.0
//! Portable check of the Vulkan swapchain release rule (ADR-12288): a semaphore an unpresented
//! surface texture still holds is left to it, and the release goes on instead of panicking.

use std::sync::Arc;

#[path = "../../../vendor/wgpu-hal/src/vulkan/swapchain/regia_release.rs"]
mod regia_release;

use regia_release::release_unshared;

/// Device recovery drops the window surfaces: wgpu-core still holds the texture a frame acquired
/// before the loss, so one acquire semaphore is shared when the swapchain is released. The free
/// ones are destroyed, the held one is counted and not destroyed, and nothing panics.
#[test]
fn a_semaphore_a_surface_texture_still_holds_is_left_to_it() {
    let semaphores: Vec<Arc<u32>> = (0..3).map(Arc::new).collect();
    let held_by_texture = Arc::clone(&semaphores[1]);
    let mut destroyed = Vec::new();
    let held = release_unshared(semaphores, Arc::into_inner, |id| destroyed.push(id));
    assert_eq!(held, 1, "the texture's semaphore is still held");
    assert_eq!(destroyed, [0, 2], "the free semaphores are destroyed");
    assert_eq!(
        *held_by_texture, 1,
        "the held semaphore is still alive for its holder"
    );
}

/// The ordinary release (no texture outstanding) destroys every semaphore, as upstream does.
#[test]
fn an_ordinary_release_destroys_every_semaphore() {
    let semaphores: Vec<Arc<u32>> = (0..4).map(Arc::new).collect();
    let mut destroyed = Vec::new();
    assert_eq!(
        release_unshared(semaphores, Arc::into_inner, |id| destroyed.push(id)),
        0
    );
    assert_eq!(destroyed, [0, 1, 2, 3]);
}
