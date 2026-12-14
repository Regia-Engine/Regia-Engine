// SPDX-License-Identifier: MPL-2.0
//! Deterministic sorted-cell 3D broad phase (`SortedCellBroadphase`) and the shared
//! [`OrderedPairs`] trait implemented by [`SortedCellBroadphase`], [`DetBroadphase`], and
//! [`AllPairs`].
//!
//! No hashing is used: bodies are expanded into `(cell_key, body_index)` entries, sorted with
//! `sort_unstable`, queried by binary search (`partition_point`), filtered by full 3D AABB overlap,
//! and deduplicated into strictly ascending `(a, b)` pairs with `a < b`. Budget overflows never
//! write to global state or stderr; they truncate deterministically and set
//! [`CollisionStats::broadphase_limited`].

use crate::broadphase::{AllPairs, BroadBody, Broadphase as _, DetBroadphase, contact};
use crate::collide::{CollideBody, ColliderShape, CollisionStats, ContactLimits, ContactParams};
use crate::float::det_clamp;
use crate::linalg::Vec3;

/// Pack a 2D integer cell coordinate `(u, v)` into a monotonically sortable `u64` key.
#[inline]
#[must_use]
pub fn cell_key(u: i32, v: i32) -> u64 {
    let bias = i64::from(i32::MAX) + 1;
    (((i64::from(u) + bias) as u64) << 32) | (i64::from(v) + bias) as u64
}

/// Convert a world coordinate `v` to its integer cell index for cell edge `cell`, clamped to
/// `[-1e9, 1e9]` before converting to `i32`.
#[inline]
#[must_use]
pub fn cell_of(v: f32, cell: f32) -> i32 {
    det_clamp((v / cell).floor(), -1.0e9, 1.0e9) as i32
}

/// Return the two horizontal axis indices `(a0, a1)` perpendicular to the dominant component of
/// `up`.
///
/// For `+Y` up (including ties), returns `(0, 2)` (X and Z). For `+Z` up returns `(0, 1)` (X and
/// Y). For `+X` up returns `(1, 2)` (Y and Z).
#[inline]
#[must_use]
pub fn grid_axes(up: Vec3) -> (usize, usize) {
    let (ax, ay, az) = (up.x.abs(), up.y.abs(), up.z.abs());
    if ay >= ax && ay >= az {
        (0, 2)
    } else if az >= ax {
        (0, 1)
    } else {
        (1, 2)
    }
}

/// Count how many 2D grid cells the box `[lo, hi]` spans on the horizontal plane orthogonal to `up`,
/// returning `None` if any bound is non-finite, `cell` is not positive/finite, `hi < lo`, or the
/// cell count exceeds `max_body_cells`.
#[must_use]
pub fn body_cells(lo: [f32; 3], hi: [f32; 3], cell: f32, up: Vec3, max_body_cells: u64) -> Option<usize> {
    if !(cell.is_finite() && cell > 0.0)
        || !lo.into_iter().chain(hi).all(f32::is_finite)
        || (0..3).any(|k| hi[k] < lo[k])
    {
        return None;
    }
    let (a0, a1) = grid_axes(up);
    let width =
        u64::try_from(i64::from(cell_of(hi[a0], cell)) - i64::from(cell_of(lo[a0], cell)) + 1).ok()?;
    let depth =
        u64::try_from(i64::from(cell_of(hi[a1], cell)) - i64::from(cell_of(lo[a1], cell)) + 1).ok()?;
    let count = width.checked_mul(depth)?;
    (count <= max_body_cells).then_some(count as usize)
}

/// Plain 3D bounding box + motion flag input for [`SortedCellBroadphase`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellBounds {
    /// Minimum corner `[x, y, z]`.
    pub lo: [f32; 3],
    /// Maximum corner `[x, y, z]`.
    pub hi: [f32; 3],
    /// Whether the body is moving; pairs of two non-moving bodies are never emitted.
    pub moving: bool,
}

/// Deterministic ordered-pairs broad-phase contract.
///
/// Implementations clear `out` and write candidate body-index pairs `(a, b)` such that:
/// - `a < b` for every emitted pair;
/// - pairs are strictly ascending in lexicographic `(a, b)` order with no duplicates;
/// - no scratch buffer enters a [`crate::Snapshot`] or [`crate::StateHash`]: a fresh index emits
///   the exact same pair list.
///
/// Capacity-limited implementations expose incomplete results separately. After querying
/// [`SortedCellBroadphase`], check [`SortedCellBroadphase::was_limited`] before treating its list
/// as complete. The other implementations always produce complete lists for their predicates.
pub trait OrderedPairs<B> {
    /// Replace `out` with all candidate pairs `(a, b)` (`a < b`) in strictly ascending order.
    fn ordered_pairs(&mut self, bodies: &[B], out: &mut Vec<(u32, u32)>);
}

impl OrderedPairs<BroadBody> for DetBroadphase {
    fn ordered_pairs(&mut self, bodies: &[BroadBody], out: &mut Vec<(u32, u32)>) {
        let mut copy = std::mem::take(&mut self.ordered_bodies);
        copy.clear();
        copy.extend_from_slice(bodies);
        self.pairs(&mut copy, out);
        self.ordered_bodies = copy;
    }
}

impl OrderedPairs<BroadBody> for AllPairs {
    fn ordered_pairs(&mut self, bodies: &[BroadBody], out: &mut Vec<(u32, u32)>) {
        out.clear();
        for a in 0..bodies.len() {
            for b in a + 1..bodies.len() {
                if contact(bodies, a, b, self.floor_rule).is_some() {
                    out.push((a as u32, b as u32));
                }
            }
        }
    }
}

/// Deterministic 3D AABB broad phase backed by a sorted `(cell_key, body_index)` list.
///
/// The internal cell buffer is derived scratch reused across calls and never part of a snapshot or
/// state hash.
#[derive(Clone, Debug)]
pub struct SortedCellBroadphase {
    cell: f32,
    up: Vec3,
    limits: ContactLimits,
    cells: Vec<(u64, u32)>,
    limited: bool,
}

impl Default for SortedCellBroadphase {
    fn default() -> Self {
        Self::from_params(&ContactParams::default())
    }
}

impl SortedCellBroadphase {
    /// Construct a sorted-cell broad phase with explicit cell size, `up` axis, and capacity caps.
    ///
    /// A non-finite or non-positive `cell` falls back to `1.0`.
    #[must_use]
    pub fn new(cell: f32, up: Vec3, limits: ContactLimits) -> Self {
        let cell = if cell.is_finite() && cell > 0.0 { cell } else { 1.0 };
        Self {
            cell,
            up,
            limits,
            cells: Vec::new(),
            limited: false,
        }
    }

    /// Construct a sorted-cell broad phase from [`ContactParams`].
    #[must_use]
    pub fn from_params(params: &ContactParams) -> Self {
        Self::new(params.cell, params.up, params.limits)
    }

    /// Cell edge length in meters.
    #[must_use]
    pub fn cell_size(&self) -> f32 {
        self.cell
    }

    /// Up axis used to choose the 2D grid plane.
    #[must_use]
    pub fn up_axis(&self) -> Vec3 {
        self.up
    }

    /// Capacity limits enforced during pair collection.
    #[must_use]
    pub fn limits(&self) -> ContactLimits {
        self.limits
    }

    /// Whether the most recent pass rejected a body or hit a cell or candidate-pair cap.
    #[must_use]
    pub fn was_limited(&self) -> bool {
        self.limited
    }

    /// Collect candidate overlapping pairs of [`CollideBody`] instances into `out`, updating
    /// `stats.pairs` and `stats.broadphase_limited`.
    pub fn collect_pairs<U>(
        &mut self,
        bodies: &[CollideBody<U>],
        out: &mut Vec<(u32, u32)>,
        stats: &mut CollisionStats,
    ) {
        self.collect_with(
            bodies.len(),
            |i| {
                (bodies[i].shape != ColliderShape::None).then_some((
                    bodies[i].lo,
                    bodies[i].hi,
                    bodies[i].moving,
                ))
            },
            out,
            stats,
        );
    }

    /// Collect candidate overlapping pairs of [`CellBounds`] instances into `out`, updating
    /// `stats.pairs` and `stats.broadphase_limited`.
    pub fn collect_bounds_pairs(
        &mut self,
        bodies: &[CellBounds],
        out: &mut Vec<(u32, u32)>,
        stats: &mut CollisionStats,
    ) {
        self.collect_with(
            bodies.len(),
            |i| Some((bodies[i].lo, bodies[i].hi, bodies[i].moving)),
            out,
            stats,
        );
    }

    /// Pair the bodies `0..count` from their `(lo, hi, moving)` bounds; a body whose bounds are
    /// `None` takes no part and does not set the limited flag.
    pub(crate) fn collect_with<F>(
        &mut self,
        count: usize,
        mut bounds_at: F,
        out: &mut Vec<(u32, u32)>,
        stats: &mut CollisionStats,
    ) where
        F: FnMut(usize) -> Option<([f32; 3], [f32; 3], bool)>,
    {
        let _span = tracing::trace_span!("collide_sorted_cell_broadphase", bodies = count).entered();
        out.clear();
        self.cells.clear();
        self.limited = false;
        stats.broadphase_limited = false;

        let any_moving = (0..count).any(|i| bounds_at(i).is_some_and(|b| b.2));
        if !any_moving {
            stats.pairs = 0;
            return;
        }

        let (a0, a1) = grid_axes(self.up);
        let cell = self.cell;
        let mut indexed_end = 0;

        for i in 0..count {
            let Some((lo, hi, _)) = bounds_at(i) else { continue };
            let Some(n_cells) = body_cells(lo, hi, cell, self.up, self.limits.max_body_cells) else {
                self.limited = true;
                continue;
            };
            if self.cells.len().saturating_add(n_cells) > self.limits.max_grid_cells {
                self.limited = true;
                break;
            }
            let (u0, u1) = (cell_of(lo[a0], cell), cell_of(hi[a0], cell));
            let (v0, v1) = (cell_of(lo[a1], cell), cell_of(hi[a1], cell));
            for u in u0..=u1 {
                for v in v0..=v1 {
                    self.cells.push((cell_key(u, v), i as u32));
                }
            }
            indexed_end = i + 1;
        }
        self.cells.sort_unstable();

        'candidates: for i in 0..indexed_end {
            let Some((b_lo, b_hi, b_moving)) = bounds_at(i) else {
                continue;
            };
            if !b_moving {
                continue;
            }
            if body_cells(b_lo, b_hi, cell, self.up, self.limits.max_body_cells).is_none() {
                continue;
            }
            let (u0, u1) = (cell_of(b_lo[a0], cell), cell_of(b_hi[a0], cell));
            let (v0, v1) = (cell_of(b_lo[a1], cell), cell_of(b_hi[a1], cell));
            for u in u0..=u1 {
                for v in v0..=v1 {
                    let key = cell_key(u, v);
                    let from = self.cells.partition_point(|c| c.0 < key);
                    for &(_, j_u32) in self.cells[from..].iter().take_while(|c| c.0 == key) {
                        let j = j_u32 as usize;
                        if j == i {
                            continue;
                        }
                        let Some((o_lo, o_hi, o_moving)) = bounds_at(j) else {
                            continue;
                        };
                        // Emit only in the first shared cell so duplicate grid visits consume
                        // neither pair capacity nor output storage.
                        if u != core::cmp::max(u0, cell_of(o_lo[a0], cell))
                            || v != core::cmp::max(v0, cell_of(o_lo[a1], cell))
                        {
                            continue;
                        }
                        let overlap = (0..3).all(|k| b_lo[k] <= o_hi[k] && o_lo[k] <= b_hi[k]);
                        if overlap && (!o_moving || j > i) {
                            if out.len() >= self.limits.max_candidate_pairs {
                                self.limited = true;
                                break 'candidates;
                            }
                            let a = core::cmp::min(i, j) as u32;
                            let b = core::cmp::max(i, j) as u32;
                            out.push((a, b));
                        }
                    }
                }
            }
        }

        out.sort_unstable();
        out.dedup();
        stats.pairs = out.len();
        stats.broadphase_limited = self.limited;
    }
}

impl<U> OrderedPairs<CollideBody<U>> for SortedCellBroadphase {
    fn ordered_pairs(&mut self, bodies: &[CollideBody<U>], out: &mut Vec<(u32, u32)>) {
        let mut stats = CollisionStats::default();
        self.collect_pairs(bodies, out, &mut stats);
    }
}

impl OrderedPairs<CellBounds> for SortedCellBroadphase {
    fn ordered_pairs(&mut self, bodies: &[CellBounds], out: &mut Vec<(u32, u32)>) {
        let mut stats = CollisionStats::default();
        self.collect_bounds_pairs(bodies, out, &mut stats);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_pair_adapter_retains_body_copy_storage() {
        let bodies = [BroadBody::new([0.0; 3], 1.0, [-1.0, 1.0]); 8];
        let mut broad = DetBroadphase::default();
        let mut pairs = Vec::new();
        broad.ordered_pairs(&bodies, &mut pairs);
        let ptr = broad.ordered_bodies.as_ptr();
        let capacity = broad.ordered_bodies.capacity();
        assert!(capacity >= bodies.len());
        for _ in 0..4 {
            broad.ordered_pairs(&bodies, &mut pairs);
            assert_eq!(broad.ordered_bodies.as_ptr(), ptr);
            assert_eq!(broad.ordered_bodies.capacity(), capacity);
            let mut expected = Vec::new();
            AllPairs::default().ordered_pairs(&bodies, &mut expected);
            assert_eq!(pairs, expected);
        }
    }
}

#[cfg(test)]
mod grid_cap_tests {
    use super::*;

    #[test]
    fn unindexed_bodies_are_not_queried_after_the_grid_cap() {
        let bounds = [
            CellBounds {
                lo: [0.0; 3],
                hi: [0.0; 3],
                moving: false,
            },
            CellBounds {
                lo: [0.0; 3],
                hi: [3.0; 3],
                moving: true,
            },
        ];
        let limits = ContactLimits {
            max_grid_cells: 1,
            ..ContactLimits::default()
        };
        let mut broad = SortedCellBroadphase::new(1.0, Vec3::Y, limits);
        let mut reads = [0; 2];
        let mut out = Vec::new();
        let mut stats = CollisionStats::default();
        broad.collect_with(
            bounds.len(),
            |i| {
                reads[i] += 1;
                Some((bounds[i].lo, bounds[i].hi, bounds[i].moving))
            },
            &mut out,
            &mut stats,
        );
        assert_eq!(
            reads[1], 2,
            "the rejected body is read for motion and insertion only"
        );
        assert!(out.is_empty());
        assert!(stats.broadphase_limited);
        assert!(broad.was_limited());
    }
}
