// SPDX-License-Identifier: MPL-2.0
//! A worker cannot return CPU shader scratch to a pool released while it was composing.
//! The allocator hook stops a real composition after the public build counter advances;
//! barriers establish the ordering without sleeps, timing assertions or production test hooks.

#![cfg(feature = "client")]

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Barrier, OnceLock};

use regia::render::{compose_source, composer_cache_stats, release_composer_cache};
use regia_test_utils::alloc_counter::{AllocEvent, AllocHook, CountingAlloc};

#[global_allocator]
static ALLOCATOR: CountingAlloc<PauseBuild> = CountingAlloc::with_hook(PauseBuild);
static BUILD_BEFORE: AtomicU64 = AtomicU64::new(0);
static GATES: OnceLock<(Barrier, Barrier)> = OnceLock::new();
thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static BUILD_WORKER: Cell<bool> = const { Cell::new(false) };
}

struct PauseBuild;

impl AllocHook for PauseBuild {
    fn on_request(&self, _event: AllocEvent) {
        if !BUILD_WORKER.try_with(Cell::get).unwrap_or(false)
            || composer_cache_stats().builds <= BUILD_BEFORE.load(Ordering::Relaxed)
        {
            return;
        }
        let _ = BUILD_WORKER.try_with(|flag| flag.set(false));
        if let Some((checked_out, released)) = GATES.get() {
            checked_out.wait();
            released.wait();
        }
    }
}

#[test]
fn a_real_composition_cannot_refill_a_released_empty_pool() {
    const SOURCE: &str = "@compute @workgroup_size(1) fn main() {}";
    const FILE: &str = "stage_composer_generation.wgsl";
    compose_source(SOURCE, FILE, Default::default()).expect("the shader composes");
    assert!(
        composer_cache_stats().pooled > 0,
        "this cache test requires the default enabled cache"
    );
    release_composer_cache();
    BUILD_BEFORE.store(composer_cache_stats().builds, Ordering::Relaxed);
    assert!(GATES.set((Barrier::new(2), Barrier::new(2))).is_ok());
    let worker = std::thread::spawn(|| {
        BUILD_WORKER.with(|flag| flag.set(true));
        compose_source(SOURCE, FILE, Default::default()).expect("the worker composes")
    });
    let (checked_out, released) = GATES.get().expect("gates installed");
    checked_out.wait();
    let pooled_at_release = release_composer_cache();
    released.wait();
    let completed = worker.join().expect("worker completes");
    assert_eq!(pooled_at_release, 0, "the composer was checked out, not pooled");
    assert_eq!(
        composer_cache_stats().pooled,
        0,
        "the old worker must discard its scratch"
    );
    let fresh = compose_source(SOURCE, FILE, Default::default()).expect("a new generation composes");
    assert!(
        composer_cache_stats().pooled > 0,
        "new-generation scratch remains reusable"
    );
    assert_eq!(
        format!("{completed:?}"),
        format!("{fresh:?}"),
        "release cannot change shader output"
    );
}
