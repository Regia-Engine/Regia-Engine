// SPDX-License-Identifier: MPL-2.0
//! Spatial index trait over a stored triangle list (spec 142 § 4.3).
//!
//! [`TriIndex`] is the index level: given an axis-aligned box or a vertical column, it reports
//! candidate triangle ids (`u32`) referencing a separate triangle store (such as
//! [`crate::geom::tris::StaticTriSet`] or a mesh BVH).
//!
//! Each implementation pins its own deterministic visit order (for example, ascending triangle id
//! for [`crate::geom::tris::StaticTriSet`]'s CSR grid, or tree traversal order for a BVH). Two
//! indexes over the same triangle list return the same candidate set for the same query (when
//! compared as sorted sets); queries whose outcome could depend on visit order (ties or first-hit
//! rules) either break ties deterministically by triangle id or sort candidates before returning.

/// Whether two axis-aligned 3-D boxes `[a_lo, a_hi]` and `[b_lo, b_hi]` overlap (inclusive on
/// faces, edges and corners).
///
/// Returns `false` if any bound is `NaN`.
#[inline]
#[must_use]
pub fn aabb_overlaps(a_lo: [f32; 3], a_hi: [f32; 3], b_lo: [f32; 3], b_hi: [f32; 3]) -> bool {
    a_lo[0] <= b_hi[0]
        && a_hi[0] >= b_lo[0]
        && a_lo[1] <= b_hi[1]
        && a_hi[1] >= b_lo[1]
        && a_lo[2] <= b_hi[2]
        && a_hi[2] >= b_lo[2]
}

/// Spatial index returning candidate triangle ids (`u32`) for a 3-D box or a vertical column.
///
/// Every implementation is deterministic and pins its own visit order in its documentation. Two
/// implementations indexing the same triangle list return the same candidate set for the same
/// query (every triangle whose AABB overlaps the query box or column, each id once for
/// [`TriIndex::query_box`] and [`TriIndex::query_column`]).
pub trait TriIndex {
    /// Append every candidate triangle id whose bounding box overlaps `[lo, hi]` (`[x, y, z]`
    /// metres) into `out`, clearing `out` first.
    ///
    /// Returns an empty `out` if the box is inverted (`lo[i] > hi[i]`) or contains `NaN`.
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>);

    /// Append every candidate triangle id whose XZ bounding box contains `(x, z)` (metres) into
    /// `out`, clearing `out` first.
    ///
    /// The default implementation delegates to [`TriIndex::query_box`] with an unbounded vertical
    /// span.
    fn query_column(&self, x: f32, z: f32, out: &mut Vec<u32>) {
        self.query_box([x, f32::NEG_INFINITY, z], [x, f32::INFINITY, z], out);
    }

    /// Existential box query: call `visit` for candidate triangle ids overlapping `[lo, hi]` and
    /// return `true` as soon as `visit` returns `true`.
    ///
    /// Implementations may visit a triangle id more than once if it spans multiple spatial cells,
    /// because duplicate visits cannot change a pure boolean answer.
    fn any_in_box(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        let mut scratch = Vec::new();
        self.query_box(lo, hi, &mut scratch);
        scratch.into_iter().any(visit)
    }
}
