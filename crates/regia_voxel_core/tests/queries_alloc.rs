// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 10: the queries never touch the heap. Its own test binary, because it installs a counting global
//! allocator; the count is per thread, so the test harness' other threads do not enter it.

#![allow(unsafe_code)]

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::num::NonZeroUsize;

use common::{VOLUMES, base, gen_log};
use regia_voxel_core::{CrossingBuf, replay};

struct Counting;

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: forwards to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations() -> usize {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn queries_do_not_allocate() {
    // The counter sees this thread's allocations.
    let before = allocations();
    drop(std::hint::black_box(vec![1_u8; 64]));
    assert!(allocations() > before, "the counting allocator is installed");

    let one = NonZeroUsize::new(1).expect("one thread");
    let field = replay(&base(), &gen_log(60), one).expect("every generated op is valid");
    let before = allocations();
    let mut buf = CrossingBuf::new();
    let (mut crossings, mut hits, mut contacts, mut solid) = (0, 0, 0, 0);
    for spec in VOLUMES {
        let o = spec.origin_mm;
        let v = i32::try_from(spec.voxel_mm).expect("a voxel edge");
        for i in 0..200 {
            // Spread over the box, off the lattice.
            let p = [
                o[0] + (i * 37 % 31) * v + 11,
                o[1] + (i * 53 % 23) * v + 7,
                o[2] + (i * 71 % 31) * v + 3,
            ];
            let q = [o[0] + (i * 13 % 31) * v, o[1] + 30 * v, o[2] + (i * 29 % 31) * v];
            solid += usize::from(field.solid_at(spec.id, p) == Ok(true));
            assert_eq!(field.column(spec.id, p[0], p[2], &mut buf), Ok(()));
            crossings += buf.as_slice().len();
            hits += usize::from(matches!(field.segment(spec.id, q, p, None), Ok(Some(_))));
            let push = field.probe_disc(spec.id, p, 3_000, [p[1], p[1] + 1_000], None);
            contacts += push.map_or(0, |push| usize::from(push.contacts));
        }
    }
    let after = allocations();
    assert_eq!(after - before, 0, "allocations in the queries");
    assert!(
        crossings > 0 && hits > 0 && contacts > 0 && solid > 0,
        "the queries did work: {crossings} crossings, {hits} hits, {contacts} contacts, {solid} solid points"
    );
}
