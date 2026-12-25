// SPDX-License-Identifier: MPL-2.0
//! What happens when the global allocator returns null (ADR-11031).
//!
//! A [`super::TaggingAllocator`] or [`super::ReportingAllocator`] installed as the global
//! allocator calls `alloc_failed` for every request its inner allocator refuses (and for a size
//! too large to add the tagging header to). That records the failure in lock-free counters
//! ([`alloc_failures`]) and, unless the allocating thread is inside [`fallible`], runs the hook
//! set with [`set_alloc_failure_hook`] before the null goes back to the caller. For an
//! infallible allocation (`Box::new`, `Vec::push`, ...) Rust then calls
//! `std::alloc::handle_alloc_error`, which prints `memory allocation of N bytes failed` and
//! aborts: the hook is the last code that runs with the process still whole. The crash reporter
//! (`regia_platform::crash::install_alloc_failure_report`) installs a hook that writes one
//! `out_of_memory` crash report.
//!
//! The allocator cannot tell whether its caller will abort: a `Vec::try_reserve` that fails gets
//! the same null. Engine code that handles a failed allocation itself (a size read from a file)
//! wraps the attempt in [`fallible`]; failures inside it are counted as handled and never reach
//! the hook.
//!
//! Rules for a hook: it runs on the allocating thread, inside the allocator. It may allocate
//! (a small allocation usually succeeds after a large one failed); an allocation that fails while
//! the same thread is inside the hook does not run the hook again. It must not panic: a panic is
//! caught and dropped (unwinding out of a global allocator is undefined behaviour), and under
//! `panic = "abort"` it ends the process at once.

use std::alloc::Layout;
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{PoisonError, RwLock};

/// A function run when an allocation fails, with the caller's [`Layout`] (the bytes the program
/// asked for, without any allocator header). See the module docs for what it may do.
pub type AllocFailureHook = fn(Layout);

static HOOK: RwLock<Option<AllocFailureHook>> = RwLock::new(None);
static FAILURES: AtomicU64 = AtomicU64::new(0);
static HANDLED: AtomicU64 = AtomicU64::new(0);
static HOOK_CALLS: AtomicU64 = AtomicU64::new(0);
static LAST_SIZE: AtomicUsize = AtomicUsize::new(0);
static LAST_ALIGN: AtomicUsize = AtomicUsize::new(0);
static LARGEST_SIZE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Depth of [`fallible`] scopes on this thread. Const-initialized, no destructor (read from
    /// inside the allocator, also during thread teardown).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static FALLIBLE_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// Whether this thread is running the hook now (a failure inside it does not re-enter).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
    /// Depth of [`capturing_backtrace`] scopes on this thread.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static BACKTRACE_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Runs `f`, which captures or formats a `std::backtrace::Backtrace`, marked on this thread. std
/// holds a process-wide, non-reentrant lock while it captures and symbolizes, and allocates
/// under it: a hook that captures a backtrace of its own after such an allocation failed would
/// wait on that lock forever, so it checks [`capturing_backtrace_now`] first. Scopes nest.
pub fn capturing_backtrace<R>(f: impl FnOnce() -> R) -> R {
    struct Exit;
    impl Drop for Exit {
        fn drop(&mut self) {
            let _ = BACKTRACE_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    let _ = BACKTRACE_DEPTH.try_with(|d| d.set(d.get().saturating_add(1)));
    let _exit = Exit;
    f()
}

/// Whether this thread is inside [`capturing_backtrace`] (and may hold std's backtrace lock).
#[must_use]
pub fn capturing_backtrace_now() -> bool {
    BACKTRACE_DEPTH.try_with(|d| d.get() > 0).unwrap_or(false)
}

/// Sets the hook run when an allocation fails (replacing any earlier one) and returns the one it
/// replaced. Takes effect only when a [`super::TaggingAllocator`] or
/// [`super::ReportingAllocator`] is the global allocator.
pub fn set_alloc_failure_hook(hook: AllocFailureHook) -> Option<AllocFailureHook> {
    HOOK.write().unwrap_or_else(PoisonError::into_inner).replace(hook)
}

/// Sets `hook` only when no hook is set; returns whether it was set. The crash reporter uses
/// this, so a hook the host set first stays.
pub fn set_alloc_failure_hook_if_unset(hook: AllocFailureHook) -> bool {
    let mut slot = HOOK.write().unwrap_or_else(PoisonError::into_inner);
    if slot.is_some() {
        return false;
    }
    *slot = Some(hook);
    true
}

/// Removes the hook and returns it.
pub fn take_alloc_failure_hook() -> Option<AllocFailureHook> {
    HOOK.write().unwrap_or_else(PoisonError::into_inner).take()
}

/// Whether a hook is set.
#[must_use]
pub fn alloc_failure_hook_set() -> bool {
    HOOK.read().unwrap_or_else(PoisonError::into_inner).is_some()
}

/// Runs `f` with allocation failures on this thread counted as handled: they never reach the
/// hook. Wrap an attempt whose failure the code handles itself
/// (`memory::fallible(|| buf.try_reserve(len))`). Scopes nest.
pub fn fallible<R>(f: impl FnOnce() -> R) -> R {
    struct Exit;
    impl Drop for Exit {
        fn drop(&mut self) {
            let _ = FALLIBLE_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    let _ = FALLIBLE_DEPTH.try_with(|d| d.set(d.get().saturating_add(1)));
    let _exit = Exit;
    f()
}

/// Counters of failed allocations since the process started (lock-free; read at any time).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocFailureStats {
    /// Allocation requests the global allocator refused, handled ones included.
    pub failures: u64,
    /// Of those, the ones made inside [`fallible`] (the caller handled them).
    pub handled: u64,
    /// Times the hook ran.
    pub hook_calls: u64,
    /// Size in bytes of the most recent failed request (0: none yet).
    pub last_size: usize,
    /// Alignment of the most recent failed request (0: none yet).
    pub last_align: usize,
    /// The largest failed request, bytes.
    pub largest_size: usize,
}

/// The failed-allocation counters ([`AllocFailureStats`]). All zero while no failure happened,
/// and always zero when neither engine allocator is the global allocator.
#[must_use]
pub fn alloc_failures() -> AllocFailureStats {
    AllocFailureStats {
        failures: FAILURES.load(Ordering::Relaxed),
        handled: HANDLED.load(Ordering::Relaxed),
        hook_calls: HOOK_CALLS.load(Ordering::Relaxed),
        last_size: LAST_SIZE.load(Ordering::Relaxed),
        last_align: LAST_ALIGN.load(Ordering::Relaxed),
        largest_size: LARGEST_SIZE.load(Ordering::Relaxed),
    }
}

/// Called by the engine allocators when a request for `layout` failed, before they return null.
/// Never panics and never unwinds.
pub(crate) fn alloc_failed(layout: Layout) {
    FAILURES.fetch_add(1, Ordering::Relaxed);
    LAST_SIZE.store(layout.size(), Ordering::Relaxed);
    LAST_ALIGN.store(layout.align(), Ordering::Relaxed);
    LARGEST_SIZE.fetch_max(layout.size(), Ordering::Relaxed);
    if FALLIBLE_DEPTH.try_with(Cell::get).unwrap_or(0) > 0 {
        HANDLED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // Torn-down thread-locals count as "inside the hook": no hook during thread exit.
    if IN_HOOK.try_with(Cell::get).unwrap_or(true) {
        return;
    }
    // `try_read`: a writer holding the lock (setting a hook) must not deadlock a failure on its
    // own thread; then the hook is skipped for this one failure.
    let hook = match HOOK.try_read() {
        Ok(slot) => *slot,
        Err(std::sync::TryLockError::Poisoned(p)) => *p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    let Some(hook) = hook else { return };
    let _ = IN_HOOK.try_with(|h| h.set(true));
    HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
    // A panic in the hook must not unwind through the allocator.
    let _ = std::panic::catch_unwind(move || hook(layout));
    let _ = IN_HOOK.try_with(|h| h.set(false));
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialises the tests that set the process-wide hook.
    pub(crate) static HOOK_TESTS: Mutex<()> = Mutex::new(());

    static SEEN: AtomicUsize = AtomicUsize::new(0);

    fn record(layout: Layout) {
        SEEN.store(layout.size(), Ordering::SeqCst);
    }

    /// The capture marker is per thread, nests, and ends with its scope (also on unwind).
    #[test]
    fn the_backtrace_capture_marker_nests_and_ends_with_its_scope() {
        assert!(!capturing_backtrace_now());
        capturing_backtrace(|| {
            capturing_backtrace(|| assert!(capturing_backtrace_now()));
            assert!(capturing_backtrace_now());
            let other = std::thread::spawn(capturing_backtrace_now)
                .join()
                .expect("thread");
            assert!(!other, "another thread is not marked");
        });
        assert!(!capturing_backtrace_now());
        let unwound = std::panic::catch_unwind(|| capturing_backtrace(|| panic!("inside")));
        assert!(unwound.is_err());
        assert!(!capturing_backtrace_now());
    }

    #[test]
    fn a_failure_runs_the_hook_with_the_callers_layout_and_counts() {
        let _guard = HOOK_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = set_alloc_failure_hook(record);
        let before = alloc_failures();
        let layout = Layout::from_size_align(12_345, 8).expect("valid test layout");
        alloc_failed(layout);
        let after = alloc_failures();
        assert_eq!(SEEN.load(Ordering::SeqCst), 12_345);
        assert_eq!(after.failures, before.failures + 1);
        assert_eq!(after.hook_calls, before.hook_calls + 1);
        assert_eq!(after.handled, before.handled);
        assert_eq!((after.last_size, after.last_align), (12_345, 8));
        assert!(after.largest_size >= 12_345);
        // Restore whatever was there.
        take_alloc_failure_hook();
        if let Some(p) = previous {
            set_alloc_failure_hook(p);
        }
    }

    #[test]
    fn a_failure_inside_fallible_is_handled_and_skips_the_hook() {
        let _guard = HOOK_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = set_alloc_failure_hook(record);
        SEEN.store(0, Ordering::SeqCst);
        let before = alloc_failures();
        let layout = Layout::from_size_align(777, 4).expect("valid test layout");
        let nested = fallible(|| fallible(|| 5) + 1);
        assert_eq!(nested, 6);
        fallible(|| alloc_failed(layout));
        let after = alloc_failures();
        assert_eq!(SEEN.load(Ordering::SeqCst), 0, "the hook did not run");
        assert_eq!(after.handled, before.handled + 1);
        assert_eq!(after.hook_calls, before.hook_calls);
        // Outside the scope again: the hook runs.
        alloc_failed(layout);
        assert_eq!(SEEN.load(Ordering::SeqCst), 777);
        take_alloc_failure_hook();
        if let Some(p) = previous {
            set_alloc_failure_hook(p);
        }
    }

    fn reenter(layout: Layout) {
        SEEN.fetch_add(1, Ordering::SeqCst);
        // A failure inside the hook does not run it again.
        alloc_failed(layout);
    }

    fn panics(_: Layout) {
        panic!("hook panicked on purpose");
    }

    #[test]
    fn the_hook_does_not_reenter_and_a_panic_stays_inside_it() {
        let _guard = HOOK_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = set_alloc_failure_hook(reenter);
        SEEN.store(0, Ordering::SeqCst);
        let layout = Layout::from_size_align(64, 8).expect("valid test layout");
        alloc_failed(layout);
        assert_eq!(SEEN.load(Ordering::SeqCst), 1);
        set_alloc_failure_hook(panics);
        let before = alloc_failures();
        alloc_failed(layout); // returns: the panic was caught
        assert_eq!(alloc_failures().hook_calls, before.hook_calls + 1);
        // The in-hook flag was cleared after the panic: the next failure runs the hook again.
        set_alloc_failure_hook(reenter);
        alloc_failed(layout);
        assert_eq!(SEEN.load(Ordering::SeqCst), 2);
        take_alloc_failure_hook();
        if let Some(p) = previous {
            set_alloc_failure_hook(p);
        }
    }

    #[test]
    fn if_unset_keeps_the_first_hook() {
        let _guard = HOOK_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = take_alloc_failure_hook();
        assert!(!alloc_failure_hook_set());
        assert!(set_alloc_failure_hook_if_unset(record));
        assert!(!set_alloc_failure_hook_if_unset(panics));
        assert!(alloc_failure_hook_set());
        let kept = take_alloc_failure_hook().expect("a hook is set");
        SEEN.store(0, Ordering::SeqCst);
        kept(Layout::from_size_align(99, 1).expect("valid test layout"));
        assert_eq!(SEEN.load(Ordering::SeqCst), 99, "the first hook stayed");
        if let Some(p) = previous {
            set_alloc_failure_hook(p);
        }
    }
}
