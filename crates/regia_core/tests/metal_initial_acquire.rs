// SPDX-License-Identifier: MPL-2.0
//! Portable review of the Metal hidden-window bootstrap policy (ADR-11342, ADR-11635).

#[path = "../../../vendor/wgpu-hal/src/metal/regia_initial_acquire.rs"]
mod initial_acquire;

use initial_acquire::{HIDDEN_ATTEMPTS, InitialAcquire};

/// ADR-11635: attempts that returned no drawable do not spend the allowance; a hidden window keeps
/// a bounded number of tries.
#[test]
fn a_hidden_window_keeps_bounded_attempts_until_a_drawable_is_returned() {
    let policy = InitialAcquire::default();
    for attempt in 0..HIDDEN_ATTEMPTS {
        assert!(
            policy.permits(false),
            "hidden attempt {attempt} with no drawable yet is allowed"
        );
    }
    // The bound: a covered window with no drawable does not call nextDrawable in a loop.
    for _ in 0..8 {
        assert!(!policy.permits(false));
    }
    assert!(policy.permits(true), "restoring the window resumes acquisition");
}

#[test]
fn a_returned_drawable_ends_the_bootstrap() {
    let policy = InitialAcquire::default();
    assert!(
        policy.permits(false),
        "bootstrap must be able to present before reveal"
    );
    policy.drawn();
    // The drawable exists: the caller must not retry an occluded nextDrawable until it blocks
    // waiting for queued images to present.
    for _ in 0..8 {
        assert!(!policy.permits(false));
    }
    assert!(policy.permits(true), "restoring the window resumes acquisition");
    assert!(
        !policy.permits(false),
        "covering it again grants no new bootstrap"
    );
}

#[test]
fn an_unattached_or_failed_first_acquire_leaves_the_hidden_allowance() {
    // An unattached layer counts as visible; it returned no drawable, so attaching it to a
    // hidden window still allows the bootstrap.
    let policy = InitialAcquire::default();
    for _ in 0..8 {
        assert!(policy.permits(true));
    }
    assert!(policy.permits(false), "no drawable was returned yet");
}

#[test]
fn a_visible_drawable_spends_the_hidden_allowance() {
    let policy = InitialAcquire::default();
    assert!(policy.permits(true));
    policy.drawn();
    assert!(!policy.permits(false));
}

#[test]
fn replacing_a_surface_starts_a_new_bounded_bootstrap() {
    let old = InitialAcquire::default();
    assert!(old.permits(false));
    old.drawn();
    assert!(!old.permits(false));
    let replacement = InitialAcquire::default();
    assert!(replacement.permits(false));
    replacement.drawn();
    assert!(!replacement.permits(false));
    assert!(!old.permits(false));
}

#[test]
fn concurrent_hidden_attempts_share_the_bounded_allowance() {
    let policy = InitialAcquire::default();
    let start = std::sync::Barrier::new(8);
    let granted = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                start.wait();
                if policy.permits(false) {
                    granted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
        }
    });
    assert_eq!(
        granted.load(std::sync::atomic::Ordering::Relaxed),
        HIDDEN_ATTEMPTS as usize
    );
    assert!(!policy.permits(false));
}
