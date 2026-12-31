// SPDX-License-Identifier: MPL-2.0
//! Handled `try_reserve` sites in `regia_net` (`ClientCapture::new`, `recorder::ring::Ring::new`)
//! must run inside `regia_core::memory::fallible` so a refused allocation under
//! `ReportingAllocator` does not trigger the allocation-failure hook or consume the OOM report
//! (ADR-11760).

#![allow(unsafe_code)] // GlobalAlloc test wrapper for ReportingAllocator (ADR-11760)

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_core::memory::{
    ReportingAllocator, alloc_failures, set_alloc_failure_hook, take_alloc_failure_hook,
};
use regia_net::capture::ClientCapture;
use regia_net::recorder::ring::Ring;

thread_local! {
    /// When non-zero, refuse allocations of at least this many bytes on the current thread.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static REFUSE_AT_LEAST: Cell<usize> = const { Cell::new(0) };
}

struct CappedSystem;

// SAFETY: delegates to `System` with identical arguments, or returns null (always permitted by
// `GlobalAlloc`) when the test thread armed `REFUSE_AT_LEAST`.
unsafe impl GlobalAlloc for CappedSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let cap = REFUSE_AT_LEAST.try_with(Cell::get).unwrap_or(0);
        if cap != 0 && layout.size() >= cap {
            return std::ptr::null_mut();
        }
        // SAFETY: caller's contract forwarded to `System`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let cap = REFUSE_AT_LEAST.try_with(Cell::get).unwrap_or(0);
        if cap != 0 && layout.size() >= cap {
            return std::ptr::null_mut();
        }
        // SAFETY: caller's contract forwarded to `System`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: caller's contract forwarded to `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let cap = REFUSE_AT_LEAST.try_with(Cell::get).unwrap_or(0);
        if cap != 0 && new_size >= cap {
            return std::ptr::null_mut();
        }
        // SAFETY: caller's contract forwarded to `System`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: ReportingAllocator<CappedSystem> = ReportingAllocator::new(CappedSystem);

static HOOK_FIRED: AtomicUsize = AtomicUsize::new(0);

fn count_hook(_layout: Layout) {
    HOOK_FIRED.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn handled_net_try_reserve_under_reporting_allocator_writes_no_report() {
    let previous = set_alloc_failure_hook(count_hook);
    HOOK_FIRED.store(0, Ordering::SeqCst);
    let before = alloc_failures();

    REFUSE_AT_LEAST.with(|c| c.set(16 * 1024));
    let capture_res = ClientCapture::new(32 * 1024);
    let ring_res = Ring::new(32 * 1024, 60, 10);
    REFUSE_AT_LEAST.with(|c| c.set(0));

    let after = alloc_failures();
    let fired = HOOK_FIRED.load(Ordering::SeqCst);

    take_alloc_failure_hook();
    if let Some(p) = previous {
        set_alloc_failure_hook(p);
    }

    assert!(capture_res.is_err(), "ClientCapture::new must fail cleanly");
    assert!(ring_res.is_err(), "Ring::new must fail cleanly");
    assert_eq!(
        fired, 0,
        "handled try_reserve_exact must not invoke the OOM report hook (stats before={before:?}, after={after:?})"
    );
    assert!(
        after.handled >= before.handled + 2,
        "both handled try_reserve_exact refusals must count as handled (before={before:?}, after={after:?})"
    );
}
