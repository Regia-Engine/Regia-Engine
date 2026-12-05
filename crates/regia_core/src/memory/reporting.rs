// SPDX-License-Identifier: MPL-2.0
//! The reporting global allocator: forwards every call to its inner allocator and runs the
//! allocation-failure hook when the inner allocator returns null (ADR-11031).

#![allow(unsafe_code)] // a GlobalAlloc impl is unsafe by definition (ADR-11031); see each SAFETY note

use std::alloc::{GlobalAlloc, Layout, System};

/// A global allocator for shipped games: no header and no ledger, only the failure path of
/// [`super::set_alloc_failure_hook`]. Every call goes to `A` unchanged; a null result first runs
/// `alloc_failed` (the counters of [`super::alloc_failures`] and the hook).
///
/// ```no_run
/// #[global_allocator]
/// static ALLOC: regia_core::memory::ReportingAllocator = regia_core::memory::ReportingAllocator::system();
/// ```
///
/// [`super::TaggingAllocator`] runs the same hook, with per-subsystem accounting on top.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReportingAllocator<A = System> {
    inner: A,
}

impl ReportingAllocator<System> {
    /// Wraps the system allocator.
    #[must_use]
    pub const fn system() -> Self {
        Self { inner: System }
    }
}

impl<A> ReportingAllocator<A> {
    /// Wraps `inner` (another global allocator).
    #[must_use]
    pub const fn new(inner: A) -> Self {
        Self { inner }
    }
}

// SAFETY: every method forwards to `inner` with the caller's own arguments and returns its result
// unchanged, so `inner`'s guarantees are the caller's. The failure path only reads the layout.
unsafe impl<A: GlobalAlloc> GlobalAlloc for ReportingAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let ptr = unsafe { self.inner.alloc(layout) };
        if ptr.is_null() {
            super::alloc_failure::alloc_failed(layout);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let ptr = unsafe { self.inner.alloc_zeroed(layout) };
        if ptr.is_null() {
            super::alloc_failure::alloc_failed(layout);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract, passed on.
        unsafe { self.inner.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let moved = unsafe { self.inner.realloc(ptr, layout, new_size) };
        if moved.is_null() {
            super::alloc_failure::alloc_failed(super::tagging::failed_layout(new_size, layout.align()));
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::alloc_failure::tests::HOOK_TESTS;
    use crate::memory::{alloc_failures, fallible, set_alloc_failure_hook, take_alloc_failure_hook};
    use std::sync::PoisonError;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// System, or null for every allocation while `refuse` is set (an exhausted heap).
    #[derive(Default)]
    struct Refusing {
        refuse: AtomicBool,
    }

    // SAFETY: forwards to `System` with the same arguments, or returns null (always allowed).
    unsafe impl GlobalAlloc for Refusing {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if self.refuse.load(Ordering::Relaxed) {
                return std::ptr::null_mut();
            }
            // SAFETY: the caller's contract, passed on.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: the caller's contract, passed on.
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if self.refuse.load(Ordering::Relaxed) {
                return std::ptr::null_mut();
            }
            // SAFETY: the caller's contract, passed on.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    static LAST: AtomicUsize = AtomicUsize::new(0);

    fn note(layout: Layout) {
        LAST.store(layout.size(), Ordering::SeqCst);
    }

    #[test]
    fn a_refused_request_runs_the_hook_once_with_the_requested_size() {
        let _guard = HOOK_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = set_alloc_failure_hook(note);
        let alloc = ReportingAllocator::new(Refusing::default());
        let layout = Layout::from_size_align(48, 16).expect("valid test layout");
        // SAFETY: non-zero size; freed below with the size it has by then.
        let block = unsafe { alloc.alloc(layout) };
        assert!(!block.is_null());
        assert!((block as usize).is_multiple_of(16));
        let before = alloc_failures();
        alloc.inner.refuse.store(true, Ordering::Relaxed);
        // SAFETY: non-zero sizes; refused, so nothing is allocated.
        unsafe {
            assert!(
                alloc
                    .alloc(Layout::from_size_align(1 << 20, 8).expect("valid"))
                    .is_null()
            );
            assert_eq!(LAST.load(Ordering::SeqCst), 1 << 20);
            assert!(
                alloc
                    .alloc_zeroed(Layout::from_size_align(4096, 8).expect("valid"))
                    .is_null()
            );
            assert_eq!(LAST.load(Ordering::SeqCst), 4096);
        }
        // SAFETY: `block` is live with `layout`; refused, it stays live.
        assert!(unsafe { alloc.realloc(block, layout, 9000) }.is_null());
        assert_eq!(LAST.load(Ordering::SeqCst), 9000);
        // A refusal the caller handles counts but does not reach the hook.
        LAST.store(0, Ordering::SeqCst);
        // SAFETY: non-zero size; refused.
        let handled = fallible(|| unsafe { alloc.alloc(Layout::from_size_align(5, 1).expect("valid")) });
        assert!(handled.is_null());
        assert_eq!(LAST.load(Ordering::SeqCst), 0);
        let after = alloc_failures();
        assert_eq!(after.failures, before.failures + 4);
        assert_eq!(after.handled, before.handled + 1);
        assert_eq!(after.hook_calls, before.hook_calls + 3);
        alloc.inner.refuse.store(false, Ordering::Relaxed);
        // SAFETY: `block` is still live with `layout`.
        unsafe { alloc.dealloc(block, layout) };
        take_alloc_failure_hook();
        if let Some(p) = previous {
            set_alloc_failure_hook(p);
        }
    }
}
