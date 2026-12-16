// SPDX-License-Identifier: MPL-2.0
//! Disjoint-access raw slice handle for parallel solver stages.
//!
//! Parallel solver stages operate on non-overlapping indices of shared arrays:
//! - body integration and finalization touch disjoint contiguous ranges `start..end`;
//! - each graph color's constraints touch disjoint dynamic body indices (non-dynamic bodies are
//!   never written);
//! - wide prepare and store touch disjoint constraint and contact indices.
//!
//! Sharing a `*mut T` wrapper instead of `&mut [T]` avoids creating overlapping mutable slice
//! references across threads (sound under Stacked Borrows and Tree Borrows).

#![allow(unsafe_code)] // Disjoint multi-threaded writes into pre-allocated slices require raw pointers.

use core::marker::PhantomData;
use core::ops::Range;

use crate::contact::Contact;
use crate::linalg::Vec3;
use crate::solver::{BODY_STATE_DYNAMIC, BodyState};

/// A raw mutable slice handle that can be shared across scoped worker threads when the caller
/// guarantees disjoint element access.
pub(crate) struct SyncSlice<'a, T> {
    ptr: *mut T,
    len: usize,
    _marker: PhantomData<&'a mut [T]>,
}

impl<T> Clone for SyncSlice<'_, T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for SyncSlice<'_, T> {}

// SAFETY: `SyncSlice` is only constructed inside scoped parallel stages where the caller guarantees
// that concurrent workers access strictly disjoint indices (or read-only elements).
unsafe impl<T: Send> Send for SyncSlice<'_, T> {}
// SAFETY: same disjoint-access invariant across scoped threads.
unsafe impl<T: Send> Sync for SyncSlice<'_, T> {}

impl<'a, T> SyncSlice<'a, T> {
    /// Wrap a mutable slice for disjoint parallel access within its borrow lifetime `'a`.
    #[inline(always)]
    pub fn from_slice(slice: &'a mut [T]) -> Self {
        Self {
            ptr: slice.as_mut_ptr(),
            len: slice.len(),
            _marker: PhantomData,
        }
    }

    /// Number of elements in the backing slice.
    #[inline(always)]
    pub fn len(self) -> usize {
        self.len
    }

    /// Raw const pointer to the backing buffer.
    #[inline(always)]
    pub fn as_ptr(self) -> *const T {
        self.ptr
    }

    /// Raw mut pointer to the backing buffer.
    #[inline(always)]
    pub fn as_mut_ptr(self) -> *mut T {
        self.ptr
    }

    /// Borrow a shared contiguous subslice `range`.
    ///
    /// # Safety
    /// `range` must lie within `0..self.len()`, and no thread may mutably access any element in
    /// `range` for the duration of the returned borrow.
    #[inline(always)]
    pub unsafe fn subslice_ref(self, range: Range<usize>) -> &'a [T] {
        debug_assert!(range.start <= range.end && range.end <= self.len);
        // SAFETY: caller upholds bounds and immutability during the shared borrow.
        unsafe { core::slice::from_raw_parts(self.ptr.add(range.start), range.end - range.start) }
    }

    /// Borrow a disjoint contiguous subslice `range`.
    ///
    /// # Safety
    /// `range` must lie within `0..self.len()`, and no other thread may access any element in
    /// `range` for the duration of the returned borrow.
    #[inline(always)]
    pub unsafe fn subslice_mut(self, range: Range<usize>) -> &'a mut [T] {
        debug_assert!(range.start <= range.end && range.end <= self.len);
        // SAFETY: caller upholds bounds and disjointness.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.add(range.start), range.end - range.start) }
    }

    /// Borrow a single disjoint element at `index`.
    ///
    /// # Safety
    /// `index < self.len()`, and no other thread may access element `index` concurrently.
    #[inline(always)]
    pub unsafe fn elem_mut(self, index: usize) -> &'a mut T {
        debug_assert!(index < self.len);
        // SAFETY: caller upholds bounds and disjointness.
        unsafe { &mut *self.ptr.add(index) }
    }
}

impl SyncSlice<'_, BodyState> {
    /// Read one body state by 1-based awake index (`0` returns [`BodyState::IDENTITY`]).
    ///
    /// Used by scalar-lane wide gather inside a single graph color where no concurrent thread
    /// writes any body read by this contact.
    #[inline(always)]
    pub fn read_body_1based(self, index_1based: i32) -> BodyState {
        let source = if index_1based == 0 {
            core::ptr::from_ref(&BodyState::IDENTITY)
        } else {
            let idx = (index_1based - 1) as usize;
            debug_assert!(idx < self.len);
            self.as_ptr().wrapping_add(idx)
        };
        // SAFETY: the identity is immutable. Coloring excludes writers to the selected
        // dynamic body, and all workers read non-dynamic bodies without writing them.
        unsafe { source.read() }
    }

    /// Read linear and angular velocities for one body by 1-based awake index (`0` returns zero).
    ///
    /// Avoids loading `dp` and `dq` in velocity-only stages.
    #[inline(always)]
    pub fn read_body_vel_1based(self, index_1based: i32) -> (Vec3, Vec3) {
        if index_1based == 0 {
            return (Vec3::ZERO, Vec3::ZERO);
        }
        let idx = (index_1based - 1) as usize;
        debug_assert!(idx < self.len);
        // SAFETY: coloring excludes writers to the selected dynamic body, and all workers read
        // non-dynamic bodies without writing them.
        unsafe {
            let p = self.ptr.add(idx);
            (
                core::ptr::addr_of!((*p).v).read(),
                core::ptr::addr_of!((*p).w).read(),
            )
        }
    }

    /// Write `v` and `w` back to one dynamic body state by 1-based awake index (`0` or non-dynamic
    /// is ignored).
    #[inline(always)]
    pub fn write_body_vel_1based(self, index_1based: i32, v: Vec3, w: Vec3) {
        if index_1based == 0 {
            return;
        }
        let idx = (index_1based - 1) as usize;
        debug_assert!(idx < self.len);
        // SAFETY: `flags` is immutable during the velocity solve; if `BODY_STATE_DYNAMIC` is set,
        // graph coloring guarantees this thread has exclusive access to `states[idx]`.
        unsafe {
            let p = self.ptr.add(idx);
            let flags = core::ptr::addr_of!((*p).flags).read();
            if (flags & BODY_STATE_DYNAMIC) != 0 {
                core::ptr::addr_of_mut!((*p).v).write(v);
                core::ptr::addr_of_mut!((*p).w).write(w);
            }
        }
    }
}

impl SyncSlice<'_, Contact> {
    /// Hint the CPU to pull the hot manifold lines of `contact_id` into L1 before impulse store.
    #[inline(always)]
    pub fn prefetch_contact(self, contact_id: i32) {
        let idx = contact_id as usize;
        if idx < self.len {
            // SAFETY: pointer is in-bounds of the backing contact slice; prefetch only hints cache.
            unsafe {
                let p = self.ptr.add(idx).cast::<u8>();
                super::wide::lanes::prefetch_read(p);
                super::wide::lanes::prefetch_read(p.add(128));
            }
        }
    }

    /// Store accumulated impulses at `(contact_id, manifold_index)`.
    ///
    /// Safe when each live contact id is written by at most one work branch worker during the store stage
    /// (guaranteed because every touching contact appears in exactly one graph color at most once).
    #[inline(always)]
    pub fn store_manifold_impulses(
        self,
        (contact_id, manifold_index): (i32, usize),
        friction_impulse: Vec3,
        twist_impulse: f32,
        rolling_impulse: Vec3,
        point_impulses: &[[f32; 3]; crate::constants::MAX_MANIFOLD_POINTS],
    ) {
        let idx = contact_id as usize;
        debug_assert!(idx < self.len);
        // SAFETY: each touching contact id appears once in the constraint graph, so concurrent
        // stores touch strictly disjoint `Contact` slots.
        unsafe {
            let sim = &mut (*self.ptr.add(idx)).sim;
            let m = if manifold_index == 0 && sim.manifold_count <= 1 {
                &mut sim.manifold
            } else {
                sim.manifold_mut(manifold_index)
            };
            m.friction_impulse = friction_impulse;
            m.twist_impulse = twist_impulse;
            m.rolling_impulse = rolling_impulse;
            for (point, &[normal, support, total]) in m.points[..m.point_count].iter_mut().zip(point_impulses)
            {
                point.normal_impulse = normal;
                point.support_impulse = support;
                point.total_normal_impulse = total;
                // Hit-event contacts use scalar storage; grouped rows clear the approach speed.
                point.normal_velocity = 0.0;
            }
        }
    }
}
