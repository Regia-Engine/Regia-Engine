// SPDX-License-Identifier: MPL-2.0
//! The tagging global allocator behind [`super`]'s per-subsystem ledger.
//!
//! Every block gets a header in front of the caller's bytes: `prefix = max(16, align)` bytes, a
//! multiple of the caller's alignment, so `raw + prefix` keeps it. The last header byte holds the
//! [`super::Subsystem`] tag of the thread that allocated the block, the byte before it the
//! thread's [`super::MemoryOwner`] row (0: none), and the byte 11 before the caller's bytes
//! (`COUNTED_BACK`) whether the block was counted at all; a free reads them back, so the bytes
//! leave the ledger of the subsystem and owner that took them, whichever thread frees them. A
//! reallocation keeps the header (the block's contents move with it) and so stays with its owner.
//!
//! The 8 header bytes before the owner byte hold the block's allocation-trace key (0: not traced;
//! see `trace.rs`), written on every allocation so a free never reads uninitialized bytes.
//!
//! Counting can be off ([`TaggingAllocator::counting_off`], [`super::disable_counting`]). An
//! uncounted block gets the same header with the counted byte clear and a trace key of 0, and its
//! allocation, resize and free touch no ledger counter and no trace record: the per-allocation
//! cost is then one relaxed load of the read-mostly switch, with no read-modify-write on a shared
//! cache line (ADR-14509).
//!
//! Provenance (ADR-16223): the block a caller gets is, to the compiler, a new allocation of exactly
//! `layout.size()` bytes (the `GlobalAlloc` contract), and `__rust_alloc` carries LLVM's allocator
//! attributes. The caller's pointer therefore cannot reach the header: `ptr.sub(prefix)` is an
//! out-of-bounds in-bounds offset, poison to LLVM. Once LTO inlines `dealloc` into a function that
//! also holds the `__rust_alloc` call for the same block, LLVM sees `free(poison)` and turns the
//! rest of the function into a trap. So `alloc` exposes the inner block's provenance and
//! `dealloc`/`realloc` rebuild the header pointer from the address with that exposed provenance
//! (`header_block`), and every outer layout is computed with checked arithmetic.

#![allow(unsafe_code)] // a GlobalAlloc impl is unsafe by definition; see each SAFETY note

use std::alloc::{GlobalAlloc, Layout, System};

/// Smallest header: enough for the tag, owner and counted bytes and the trace key, and keeps
/// 16-byte alignment of the caller's bytes.
const MIN_PREFIX: usize = 16;

/// Offset of the 8-byte trace key from the caller's bytes (it ends at the owner byte).
const KEY_BACK: usize = 10;

/// A global allocator that forwards to `A` and counts each allocation against the allocating
/// thread's [`super::Subsystem`] ([`super::enter`]).
///
/// ```ignore
/// #[global_allocator]
/// static ALLOC: regia_core::memory::TaggingAllocator = regia_core::memory::TaggingAllocator::system();
/// ```
///
/// Costs a `max(16, align)`-byte header and a few relaxed atomic adds per allocation: meant for
/// dev builds, tests and soaks, not shipped games.
///
/// A many-threaded test binary that wants the ledger only for a few tests can install it with
/// counting off and turn counting on around them ([`super::enable_counting`]):
///
/// ```no_run
/// #[global_allocator]
/// static ALLOC: regia_core::memory::TaggingAllocator =
///     regia_core::memory::TaggingAllocator::system().counting_off();
///
/// fn main() {
///     regia_core::memory::enable_counting();
///     // ... the measured section ...
///     regia_core::memory::disable_counting();
/// }
/// ```
#[derive(Debug, Default, Clone, Copy)]
pub struct TaggingAllocator<A = System> {
    inner: A,
    /// Whether allocations go uncounted while neither [`super::enable_counting`] nor
    /// [`super::disable_counting`] has been called. `false` (counting on) is the derived default.
    starts_off: bool,
}

impl TaggingAllocator<System> {
    /// Wraps the system allocator. Counts every allocation until [`super::disable_counting`].
    #[must_use]
    pub const fn system() -> Self {
        Self {
            inner: System,
            starts_off: false,
        }
    }
}

impl<A> TaggingAllocator<A> {
    /// Wraps `inner` (another global allocator). Counts every allocation until
    /// [`super::disable_counting`].
    #[must_use]
    pub const fn new(inner: A) -> Self {
        Self {
            inner,
            starts_off: false,
        }
    }

    /// The same allocator with counting off until [`super::enable_counting`] is called: blocks
    /// still get their header, but no allocation, resize or free touches the ledger, and
    /// [`super::snapshot`] reports `tracking: false` with every number 0.
    #[must_use]
    pub const fn counting_off(mut self) -> Self {
        self.starts_off = true;
        self
    }
}

/// Header byte values of the counted flag.
const UNCOUNTED: u8 = 0;
const COUNTED: u8 = 1;

/// How far before the caller's bytes the counted flag sits. It is the first byte below the 8
/// bytes that end at the owner byte, so those 8 stay contiguous for a per-block allocation-trace
/// key; `MIN_PREFIX` (16) keeps it inside every header.
const COUNTED_BACK: usize = 11;
const _: () = assert!(COUNTED_BACK <= MIN_PREFIX && COUNTED_BACK == KEY_BACK + 1);

impl<A> TaggingAllocator<A> {
    /// Writes the header of a new block and counts it when counting is on.
    ///
    /// # Safety
    /// `raw` points to at least `pre >= MIN_PREFIX` writable bytes.
    unsafe fn write_header(&self, raw: *mut u8, pre: usize, size: usize) {
        let counted = super::counting_now(!self.starts_off);
        let state = super::current_state();
        let (tag, owner) = (state.tag, state.owner);
        let key = if counted {
            super::record_alloc_at(state, size);
            super::trace::on_alloc(tag, owner, size)
        } else {
            0
        };
        // SAFETY: `pre - 1`, `pre - 2`, `pre - COUNTED_BACK` and the 8 bytes at `pre - KEY_BACK`
        // are in the caller's `pre >= 16` writable bytes.
        unsafe {
            raw.add(pre - 1).write(tag);
            raw.add(pre - 2).write(owner);
            raw.add(pre - COUNTED_BACK)
                .write(if counted { COUNTED } else { UNCOUNTED });
            raw.add(pre - KEY_BACK).cast::<u64>().write_unaligned(key);
        }
    }
}

/// Reads a block's tag, owner row, counted flag and trace key.
///
/// # Safety
/// `raw` is the start of a live block whose header [`TaggingAllocator::write_header`] wrote with
/// this `pre`.
unsafe fn read_header(raw: *mut u8, pre: usize) -> (u8, u8, bool, u64) {
    // SAFETY: the caller's contract: the three header bytes and the trace key were written.
    unsafe {
        (
            raw.add(pre - 1).read(),
            raw.add(pre - 2).read(),
            raw.add(pre - COUNTED_BACK).read() == COUNTED,
            raw.add(pre - KEY_BACK).cast::<u64>().read_unaligned(),
        )
    }
}

/// Header size for a caller alignment.
fn prefix(align: usize) -> usize {
    align.max(MIN_PREFIX)
}

/// The layout a failed reallocation to `new_size` asked for, as the hook sees it. A size that does
/// not form a layout (only possible past `isize::MAX`) is reported as `isize::MAX` rounded down to
/// the alignment.
pub(super) fn failed_layout(new_size: usize, align: usize) -> Layout {
    Layout::from_size_align(new_size, align)
        .or_else(|_| Layout::from_size_align((isize::MAX as usize) & !(align - 1), align))
        .unwrap_or(Layout::new::<u8>())
}

/// The layout actually requested from the inner allocator for `size` caller bytes; `None` when it
/// overflows.
fn outer_layout(size: usize, align: usize) -> Option<Layout> {
    let total = size.checked_add(prefix(align))?;
    Layout::from_size_align(total, align).ok()
}

/// The outer layout of a live block the caller hands back with `layout`. It was valid when the
/// block was allocated, so `None` means the caller broke the `GlobalAlloc` contract (a layout this
/// allocator never handed out); the process aborts rather than pass `inner` a made-up layout.
fn live_outer_layout(layout: Layout) -> Layout {
    match outer_layout(layout.size(), layout.align()) {
        Some(outer) => outer,
        None => foreign_layout(),
    }
}

#[cold]
#[inline(never)]
fn foreign_layout() -> ! {
    std::process::abort()
}

/// The start of the inner block whose caller bytes begin at `ptr`, `pre` bytes after it, with the
/// inner block's provenance. `ptr` only has provenance over the caller's `layout.size()` bytes,
/// so the header address is rebuilt from the provenance `alloc`/`realloc` exposed for the whole
/// inner block (see the module docs).
fn header_block(ptr: *mut u8, pre: usize) -> *mut u8 {
    std::ptr::with_exposed_provenance_mut(ptr.addr().wrapping_sub(pre))
}

/// The caller's pointer into the new inner block `raw`: exposes `raw`'s provenance for
/// `header_block`, then steps over the header.
///
/// # Safety
/// `raw` points to a block of at least `pre` bytes.
unsafe fn caller_ptr(raw: *mut u8, pre: usize) -> *mut u8 {
    let _ = raw.expose_provenance();
    // SAFETY: `pre` is inside the block (the caller's contract).
    unsafe { raw.add(pre) }
}

// SAFETY: every method forwards to `inner` with a layout that is valid for it (the caller's layout
// grown by a header that is a multiple of the caller's alignment, see `outer_layout`) and returns a
// pointer `prefix` bytes into that block, which is aligned to the caller's alignment and has
// `layout.size()` bytes after it. `dealloc` and `realloc` recompute the same header from the
// caller's layout (the `GlobalAlloc` contract hands back the layout the block was allocated with),
// so they pass `inner` the same block and layout it returned. They reach the header through the
// inner block's exposed provenance, never by offsetting the caller's pointer out of its bounds.
unsafe impl<A: GlobalAlloc> GlobalAlloc for TaggingAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(outer) = outer_layout(layout.size(), layout.align()) else {
            super::alloc_failure::alloc_failed(layout);
            return std::ptr::null_mut();
        };
        // SAFETY: `outer` has a non-zero size (it includes the header).
        let raw = unsafe { self.inner.alloc(outer) };
        if raw.is_null() {
            super::alloc_failure::alloc_failed(layout);
            return raw;
        }
        let pre = prefix(layout.align());
        // SAFETY: `raw` points to `outer.size() >= pre >= 16` writable bytes.
        unsafe { self.write_header(raw, pre, layout.size()) };
        // SAFETY: `pre <= outer.size()`, so the result stays inside the block.
        unsafe { caller_ptr(raw, pre) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let Some(outer) = outer_layout(layout.size(), layout.align()) else {
            super::alloc_failure::alloc_failed(layout);
            return std::ptr::null_mut();
        };
        // SAFETY: `outer` has a non-zero size (it includes the header).
        let raw = unsafe { self.inner.alloc_zeroed(outer) };
        if raw.is_null() {
            super::alloc_failure::alloc_failed(layout);
            return raw;
        }
        let pre = prefix(layout.align());
        // SAFETY: as in `alloc`.
        unsafe { self.write_header(raw, pre, layout.size()) };
        // SAFETY: as in `alloc`.
        unsafe { caller_ptr(raw, pre) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let pre = prefix(layout.align());
        let outer = live_outer_layout(layout);
        // `ptr` came from `alloc`/`realloc` with this layout, so it is `pre` bytes into a block of
        // `inner` whose provenance was exposed there.
        let raw = header_block(ptr, pre);
        // SAFETY: the header was written when the block was allocated.
        let (tag, owner, counted, key) = unsafe { read_header(raw, pre) };
        if counted {
            super::record_free(tag, owner, layout.size());
        }
        super::trace::on_free(key);
        // SAFETY: `raw` is the block `inner` returned for `outer` (recomputed, checked, from the
        // layout the block was allocated with).
        unsafe { self.inner.dealloc(raw, outer) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let pre = prefix(layout.align());
        // Refuse sizes whose outer layout would overflow; the old block stays valid.
        let Some(new_outer) = outer_layout(new_size, layout.align()) else {
            super::alloc_failure::alloc_failed(failed_layout(new_size, layout.align()));
            return std::ptr::null_mut();
        };
        let outer = live_outer_layout(layout);
        // As in `dealloc`.
        let raw = header_block(ptr, pre);
        // SAFETY: the header was written when the block was allocated.
        let (tag, owner, counted, key) = unsafe { read_header(raw, pre) };
        // SAFETY: `raw` was allocated by `inner` with `outer`, and `new_outer.size()` was checked
        // above to form a valid layout with the same alignment.
        let moved = unsafe { self.inner.realloc(raw, outer, new_outer.size()) };
        if moved.is_null() {
            super::alloc_failure::alloc_failed(failed_layout(new_size, layout.align()));
            return moved;
        }
        if counted {
            super::record_resize(tag, owner, layout.size(), new_size);
        }
        super::trace::on_resize(key, new_size);
        // SAFETY: the new block has `new_outer.size() = new_size + pre` bytes and kept the header
        // (realloc copies the contents), so `pre` bytes in is the caller's data.
        unsafe { caller_ptr(moved, pre) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{Subsystem, enter, snapshot};

    #[test]
    fn header_keeps_alignment_and_tag_follows_the_block() {
        // Not installed as the global allocator here: driven directly. The Agent slot is used by
        // nothing else in this crate's tests.
        let alloc = TaggingAllocator::system();
        let before = snapshot().subsystem(Subsystem::Agent);
        for align in [1usize, 2, 8, 16, 32, 64, 4096] {
            let layout = Layout::from_size_align(24, align).expect("valid test layout");
            let ptr = {
                let _scope = enter(Subsystem::Agent);
                // SAFETY: non-zero size; freed below with the same layout.
                unsafe { alloc.alloc(layout) }
            };
            assert!(!ptr.is_null());
            assert!((ptr as usize).is_multiple_of(align), "align {align}");
            // SAFETY: 24 writable bytes at `ptr`.
            unsafe { ptr.write_bytes(0xAB, 24) };
            let mid = snapshot().subsystem(Subsystem::Agent);
            assert_eq!(mid.live_bytes, before.live_bytes + 24);
            // Grown from another scope: stays Agent's.
            let grown = {
                let _scope = enter(Subsystem::Render);
                // SAFETY: `ptr` is live with `layout`; 100 is a valid new size.
                unsafe { alloc.realloc(ptr, layout, 100) }
            };
            assert!(!grown.is_null());
            assert!((grown as usize).is_multiple_of(align));
            // SAFETY: the first 24 bytes moved with the block.
            assert_eq!(unsafe { grown.read() }, 0xAB);
            assert_eq!(
                snapshot().subsystem(Subsystem::Agent).live_bytes,
                before.live_bytes + 100
            );
            let grown_layout = Layout::from_size_align(100, align).expect("valid test layout");
            // SAFETY: `grown` is live with `grown_layout`.
            unsafe { alloc.dealloc(grown, grown_layout) };
            assert_eq!(
                snapshot().subsystem(Subsystem::Agent).live_bytes,
                before.live_bytes
            );
        }
        let zeroed_layout = Layout::from_size_align(64, 8).expect("valid test layout");
        let _scope = enter(Subsystem::Agent);
        // SAFETY: non-zero size; freed below with the same layout.
        let zeroed = unsafe { alloc.alloc_zeroed(zeroed_layout) };
        assert!(!zeroed.is_null());
        // SAFETY: 64 readable bytes, not written through `zeroed` while this borrow lives.
        let bytes = unsafe { std::slice::from_raw_parts(zeroed, 64) };
        assert!(bytes.iter().all(|b| *b == 0));
        // SAFETY: `zeroed` is live with `zeroed_layout`.
        unsafe { alloc.dealloc(zeroed, zeroed_layout) };
        assert_eq!(
            snapshot().subsystem(Subsystem::Agent).live_allocations,
            before.live_allocations
        );
    }

    #[test]
    fn the_owner_byte_follows_the_block_through_realloc_and_free() {
        use crate::memory::{MemoryOwner, enter_owner, owner_snapshot};
        static OWNER: MemoryOwner = MemoryOwner::new(Subsystem::Ui, "ui.tagging_test");
        let alloc = TaggingAllocator::system();
        for align in [1usize, 16, 64] {
            let before = owner_snapshot().live_bytes("ui.tagging_test");
            let layout = Layout::from_size_align(40, align).expect("valid test layout");
            let ptr = {
                let _owner = enter_owner(&OWNER);
                // SAFETY: non-zero size; freed below with the size it has by then.
                unsafe { alloc.alloc(layout) }
            };
            assert!(!ptr.is_null());
            assert_eq!(owner_snapshot().live_bytes("ui.tagging_test"), before + 40);
            // Grown and freed outside the owner scope: still the owner's.
            let grown = {
                let _scope = enter(Subsystem::Render);
                // SAFETY: `ptr` is live with `layout`; 400 is a valid new size.
                unsafe { alloc.realloc(ptr, layout, 400) }
            };
            assert!(!grown.is_null());
            assert_eq!(owner_snapshot().live_bytes("ui.tagging_test"), before + 400);
            let grown_layout = Layout::from_size_align(400, align).expect("valid test layout");
            // SAFETY: `grown` is live with `grown_layout`.
            unsafe { alloc.dealloc(grown, grown_layout) };
            assert_eq!(owner_snapshot().live_bytes("ui.tagging_test"), before);
        }
        // A block allocated outside every owner scope never reaches an owner row.
        let before = owner_snapshot();
        let layout = Layout::from_size_align(64, 8).expect("valid test layout");
        // SAFETY: non-zero size; freed right after with the same layout.
        let block = unsafe { alloc.alloc_zeroed(layout) };
        assert_eq!(
            owner_snapshot().live_bytes("ui.tagging_test"),
            before.live_bytes("ui.tagging_test")
        );
        // SAFETY: `block` is live with `layout`.
        unsafe { alloc.dealloc(block, layout) };
    }

    /// An inner allocator that checks what the wrapper hands it: every block comes back with the
    /// layout it went out with, and the pointer it gave out. `refuse` makes the next allocations
    /// fail, as an exhausted heap does.
    #[derive(Default)]
    struct Checking {
        live: std::sync::Mutex<Vec<(usize, Layout)>>,
        refuse: std::sync::atomic::AtomicBool,
    }

    impl Checking {
        fn take(&self, ptr: *mut u8, layout: Layout) {
            let mut live = self.live.lock().expect("no panic while held");
            let at = live
                .iter()
                .position(|(addr, _)| *addr == ptr.addr())
                .expect("the wrapper freed a pointer the inner allocator never gave out");
            assert_eq!(live.remove(at).1, layout, "a block came back with another layout");
        }
    }

    // SAFETY: forwards to `System` with the same arguments; the list only records them.
    unsafe impl GlobalAlloc for Checking {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if self.refuse.load(std::sync::atomic::Ordering::Relaxed) {
                return std::ptr::null_mut();
            }
            // SAFETY: the caller's contract, passed on.
            let ptr = unsafe { System.alloc(layout) };
            self.live
                .lock()
                .expect("no panic while held")
                .push((ptr.addr(), layout));
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            self.take(ptr, layout);
            // SAFETY: the caller's contract, passed on.
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if self.refuse.load(std::sync::atomic::Ordering::Relaxed) {
                return std::ptr::null_mut();
            }
            self.take(ptr, layout);
            // SAFETY: the caller's contract, passed on.
            let moved = unsafe { System.realloc(ptr, layout, new_size) };
            let grown = Layout::from_size_align(new_size, layout.align()).expect("a valid new layout");
            self.live
                .lock()
                .expect("no panic while held")
                .push((moved.addr(), grown));
            moved
        }
    }

    #[test]
    fn the_inner_allocator_gets_back_the_layouts_it_handed_out() {
        let alloc = TaggingAllocator::new(Checking::default());
        for align in [1usize, 8, 16, 64, 4096] {
            for size in [1usize, 15, 16, 17, 4096] {
                let layout = Layout::from_size_align(size, align).expect("valid test layout");
                // SAFETY: non-zero size; freed below with the layout it has by then.
                let ptr = unsafe { alloc.alloc(layout) };
                assert!((ptr as usize).is_multiple_of(align), "align {align}");
                // SAFETY: `size` writable bytes.
                unsafe { ptr.write_bytes(0x5A, size) };
                // Shrink and grow: the bytes that stay in range move with the block.
                let small = (size / 2).max(1);
                // SAFETY: `ptr` is live with `layout`; `small` is non-zero.
                let shrunk = unsafe { alloc.realloc(ptr, layout, small) };
                assert!((shrunk as usize).is_multiple_of(align));
                // SAFETY: `small` readable bytes.
                assert_eq!(unsafe { shrunk.add(small - 1).read() }, 0x5A);
                let small_layout = Layout::from_size_align(small, align).expect("valid test layout");
                // SAFETY: `shrunk` is live with `small_layout`; freed with it right after.
                unsafe { alloc.dealloc(shrunk, small_layout) };
            }
        }
        assert!(alloc.inner.live.lock().expect("no panic while held").is_empty());
    }

    /// A failed allocation is a null and no ledger change; a failed reallocation leaves the old
    /// block valid and its bytes counted, as `GlobalAlloc` promises its caller.
    #[test]
    fn a_refused_allocation_changes_nothing() {
        let _hooks = crate::memory::alloc_failure::tests::HOOK_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failures = crate::memory::alloc_failures().failures;
        let alloc = TaggingAllocator::new(Checking::default());
        let layout = Layout::from_size_align(32, 8).expect("valid test layout");
        let _scope = enter(Subsystem::Audio);
        // SAFETY: non-zero size; freed below.
        let block = unsafe { alloc.alloc(layout) };
        // SAFETY: 32 writable bytes.
        unsafe { block.write_bytes(0x7E, 32) };
        let before = snapshot().subsystem(Subsystem::Audio);
        alloc
            .inner
            .refuse
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: non-zero sizes; both calls are refused, so nothing is allocated.
        unsafe {
            assert!(alloc.alloc(layout).is_null());
            assert!(alloc.alloc_zeroed(layout).is_null());
        }
        // SAFETY: `block` is live with `layout`, and stays so when the call fails.
        assert!(unsafe { alloc.realloc(block, layout, 64) }.is_null());
        alloc
            .inner
            .refuse
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            snapshot().subsystem(Subsystem::Audio).live_bytes,
            before.live_bytes
        );
        // Each refusal reached the failure counters (and the hook, when one is set).
        assert_eq!(crate::memory::alloc_failures().failures, failures + 3);
        // SAFETY: the old block is still live, 32 readable bytes.
        assert_eq!(unsafe { block.add(31).read() }, 0x7E);
        // SAFETY: `block` is live with `layout`.
        unsafe { alloc.dealloc(block, layout) };
    }

    /// A size whose outer layout would overflow is refused before the inner allocator sees it, and
    /// the old block stays valid.
    #[test]
    fn a_reallocation_too_large_for_the_header_is_refused() {
        let _hooks = crate::memory::alloc_failure::tests::HOOK_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let alloc = TaggingAllocator::new(Checking::default());
        let layout = Layout::from_size_align(8, 8).expect("valid test layout");
        // SAFETY: non-zero size; freed below.
        let block = unsafe { alloc.alloc(layout) };
        // SAFETY: 8 writable bytes.
        unsafe { block.write_bytes(0x11, 8) };
        let too_large = isize::MAX as usize - 3;
        // SAFETY: `block` is live with `layout`. `too_large` is a valid size for `layout`'s align by
        // `GlobalAlloc::realloc`'s rule (it does not overflow `isize` when rounded up), and the
        // header is what pushes it over.
        assert!(unsafe { alloc.realloc(block, layout, too_large - 8) }.is_null());
        // SAFETY: the old block is still live.
        assert_eq!(unsafe { block.read() }, 0x11);
        // SAFETY: `block` is live with `layout`.
        unsafe { alloc.dealloc(block, layout) };
    }

    /// Allocates, grows and frees `rounds` blocks through `alloc` and returns how many ledger
    /// updates this thread made meanwhile.
    fn ledger_updates_for(alloc: &TaggingAllocator, rounds: usize) -> u64 {
        let before = crate::memory::ledger_updates();
        for round in 0..rounds {
            let layout = Layout::from_size_align(24 + round % 40, 8).expect("a valid layout");
            // SAFETY: a nonzero layout; the block is checked for null, grown with its own layout
            // and freed with the grown one.
            unsafe {
                let p = alloc.alloc(layout);
                assert!(!p.is_null());
                p.write(7);
                let grown = alloc.realloc(p, layout, layout.size() * 3);
                assert!(!grown.is_null());
                assert_eq!(grown.read(), 7);
                let grown_layout = Layout::from_size_align(layout.size() * 3, 8).expect("a valid layout");
                alloc.dealloc(grown, grown_layout);
            }
        }
        crate::memory::ledger_updates() - before
    }

    #[test]
    fn an_allocator_with_counting_off_touches_no_ledger_counter() {
        // The witness is a per-thread count of ledger updates, so tests running in parallel do
        // not disturb it. Counting is the only thing that differs between the two allocators.
        let off = TaggingAllocator::system().counting_off();
        assert_eq!(ledger_updates_for(&off, 64), 0);
        let on = TaggingAllocator::system();
        assert_eq!(ledger_updates_for(&on, 64), 64 * 3);
    }

    #[test]
    fn a_block_keeps_the_counting_of_its_allocation() {
        // Counted when allocated, so its free leaves the ledger; uncounted, so its free does not.
        let on = TaggingAllocator::system();
        let off = on.counting_off();
        let layout = Layout::from_size_align(48, 16).expect("a valid layout");
        let before = crate::memory::ledger_updates();
        // SAFETY: nonzero layout, freed with the layout it was allocated with. Both wrappers
        // share the system allocator and the header layout, so either may free the block.
        unsafe {
            let counted = on.alloc(layout);
            assert!(!counted.is_null());
            off.dealloc(counted, layout);
            let uncounted = off.alloc(layout);
            assert!(!uncounted.is_null());
            on.dealloc(uncounted, layout);
        }
        assert_eq!(crate::memory::ledger_updates() - before, 2);
    }

    #[test]
    fn overflowing_layouts_fail_cleanly() {
        assert!(outer_layout(usize::MAX - 4, 8).is_none());
        assert!(outer_layout(isize::MAX as usize, 8).is_none());
        assert_eq!(outer_layout(10, 4).map(|l| l.size()), Some(26));
        assert_eq!(
            outer_layout(10, 64).map(|l| (l.size(), l.align())),
            Some((74, 64))
        );
    }

    use crate::memory::{
        AllocationTrace, CallFrame, TraceConfig, arm_trace, disarm_trace, frame, scoped_frame, trace_mark,
        trace_snapshot, trace_status, untraced,
    };

    #[test]
    fn the_trace_holds_the_live_sampled_blocks_with_their_paths() {
        let _serial = crate::memory::trace::tests::TRACE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        static KEPT: CallFrame = CallFrame::new("trace_test.kept");
        static FREED: CallFrame = CallFrame::new("trace_test.freed");
        let alloc = TaggingAllocator::system();
        arm_trace(TraceConfig::default());
        let mark = trace_mark();
        let layout = Layout::from_size_align(48, 8).expect("valid test layout");
        let kept = scoped_frame(&KEPT, || {
            let _scope = enter(Subsystem::Audio);
            // SAFETY: non-zero size; freed below.
            unsafe { alloc.alloc(layout) }
        });
        let freed = scoped_frame(&FREED, || {
            // SAFETY: non-zero size; freed right after.
            unsafe { alloc.alloc_zeroed(layout) }
        });
        // SAFETY: `freed` is live with `layout`.
        unsafe { alloc.dealloc(freed, layout) };
        let find = |trace: &AllocationTrace, name: &str| {
            trace
                .records
                .iter()
                .filter(|r| r.seq > mark && r.path.names().any(|n| n == name))
                .copied()
                .collect::<Vec<_>>()
        };
        let trace = trace_snapshot();
        assert!(trace.armed);
        assert!(trace.mark > mark);
        let rows = find(&trace, "trace_test.kept");
        assert_eq!(rows.len(), 1, "{trace:?}");
        assert_eq!(rows[0].bytes, 48);
        assert_eq!(rows[0].subsystem, Subsystem::Audio);
        assert!(rows[0].path.names().any(|n| n == "audio"));
        assert!(
            find(&trace, "trace_test.freed").is_empty(),
            "a freed block is gone"
        );
        // A reallocation keeps the record and updates its size.
        // SAFETY: `kept` is live with `layout`; 300 is a valid new size.
        let grown = unsafe { alloc.realloc(kept, layout, 300) };
        assert!(!grown.is_null());
        let rows = find(&trace_snapshot(), "trace_test.kept");
        assert_eq!((rows.len(), rows[0].bytes), (1, 300));
        // Disarmed: the table is gone and a free of a traced block is harmless.
        disarm_trace();
        assert!(trace_snapshot().records.is_empty());
        assert!(!trace_status().armed);
        let grown_layout = Layout::from_size_align(300, 8).expect("valid test layout");
        // SAFETY: `grown` is live with `grown_layout`.
        unsafe { alloc.dealloc(grown, grown_layout) };
    }

    #[test]
    fn size_floor_sampling_and_capacity_bound_the_table() {
        let _serial = crate::memory::trace::tests::TRACE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        static BIG: CallFrame = CallFrame::new("trace_test.big");
        // Only this test allocates blocks this large through a tagging allocator.
        const FLOOR: u64 = 3 << 20;
        let alloc = TaggingAllocator::system();
        let big = Layout::from_size_align(FLOOR as usize, 16).expect("valid test layout");
        let small = Layout::from_size_align(64, 16).expect("valid test layout");
        let _frame = frame(&BIG);
        let armed = arm_trace(TraceConfig {
            capacity: 2,
            min_bytes: FLOOR,
            sample_every: 1,
        });
        assert_eq!(armed.capacity, 2);
        let mark = trace_mark();
        // SAFETY: non-zero sizes; all freed below with the same layouts.
        let blocks = unsafe { [alloc.alloc(big), alloc.alloc(big), alloc.alloc(big)] };
        // SAFETY: as above.
        let below = unsafe { alloc.alloc(small) };
        let mine = |t: &AllocationTrace| {
            t.records
                .iter()
                .filter(|r| r.seq > mark && r.path.names().any(|n| n == "trace_test.big"))
                .count()
        };
        let status = trace_status();
        assert_eq!((status.records, status.dropped), (2, 1), "{status:?}");
        assert_eq!(mine(&trace_snapshot()), 2);
        // A freed slot is reused.
        // SAFETY: `blocks[0]` is live with `big`.
        unsafe { alloc.dealloc(blocks[0], big) };
        // SAFETY: non-zero size; freed below.
        let again = unsafe { alloc.alloc(big) };
        assert_eq!(mine(&trace_snapshot()), 2);
        // Sampling every second eligible allocation.
        arm_trace(TraceConfig {
            capacity: 16,
            min_bytes: FLOOR,
            sample_every: 2,
        });
        let mark2 = trace_mark();
        // SAFETY: non-zero sizes; freed below.
        let sampled = unsafe {
            [
                alloc.alloc(big),
                alloc.alloc(big),
                alloc.alloc(big),
                alloc.alloc(big),
            ]
        };
        let count = trace_snapshot().records.iter().filter(|r| r.seq > mark2).count();
        assert_eq!(count, 2);
        disarm_trace();
        // SAFETY: every block is live with its layout.
        unsafe {
            for block in [blocks[1], blocks[2], again].into_iter().chain(sampled) {
                alloc.dealloc(block, big);
            }
            alloc.dealloc(below, small);
        }
    }

    #[test]
    fn untraced_work_is_left_out_but_its_frees_are_seen() {
        let _serial = crate::memory::trace::tests::TRACE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        static QUIET: CallFrame = CallFrame::new("trace_test.quiet");
        let alloc = TaggingAllocator::system();
        arm_trace(TraceConfig::default());
        let layout = Layout::from_size_align(72, 8).expect("valid test layout");
        let _frame = frame(&QUIET);
        // SAFETY: non-zero size; freed below.
        let traced = unsafe { alloc.alloc(layout) };
        // SAFETY: non-zero size; freed below.
        let quiet = untraced(|| unsafe { alloc.alloc(layout) });
        let count = || {
            trace_snapshot()
                .records
                .iter()
                .filter(|r| r.path.names().any(|n| n == "trace_test.quiet"))
                .count()
        };
        assert_eq!(count(), 1);
        // SAFETY: `traced` is live with `layout`.
        untraced(|| unsafe { alloc.dealloc(traced, layout) });
        assert_eq!(count(), 0);
        disarm_trace();
        // SAFETY: `quiet` is live with `layout`.
        unsafe { alloc.dealloc(quiet, layout) };
    }
}
