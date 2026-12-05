//! Regia patch (ADR-12288): swapchain semaphores still held at release.
//!
//! After a device loss wgpu-core keeps the acquired surface texture (its `present` and `discard`
//! return on the invalid device before they take it), and drops it only after `unconfigure`. The
//! texture holds its acquire and present semaphores, so `release_resources` met them still shared.
//! Upstream panicked there; a semaphore still held is left to its holder instead (one semaphore of
//! a lost device), and the swapchain itself is destroyed, which frees the native window for a new
//! one. Original Regia code; `crates/regia_core/tests/vulkan_swapchain_release.rs` compiles this
//! file on its own.

/// Destroys each of `semaphores` that `unshare` can take out of its shared handle (no surface
/// texture holds it any more) and returns how many were still held, which are not destroyed.
pub(crate) fn release_unshared<S, T>(
    semaphores: impl IntoIterator<Item = S>,
    unshare: impl Fn(S) -> Option<T>,
    mut destroy: impl FnMut(T),
) -> usize {
    let mut held = 0;
    for semaphore in semaphores {
        match unshare(semaphore) {
            Some(owned) => destroy(owned),
            None => held += 1,
        }
    }
    held
}
