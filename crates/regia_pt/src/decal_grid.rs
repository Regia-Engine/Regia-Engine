// SPDX-License-Identifier: MPL-2.0
//! A world-space grid the reference trace finds a hit's decals through (ADR-16295).
//!
//! The tracer's decal pass used to walk every packed decal at every surface hit
//! (`pt_apply_decals` in `pt.wgsl`, a `for k < decal_count` loop), so the cost of a scene's
//! decals grew linearly with the decal count even where no decal covered the hit. This module
//! replaces that walk with a spatial lookup: the decal boxes are sorted into world cells on the
//! CPU when the scene packs, and a hit reads only the short list of its own cell (plus a short
//! list of "large" decals whose boxes span more cells than a small list can hold). The shader and
//! this module's `decals_at` share the same layout, so the unit tests exercise the exact lookup
//! the GPU runs.
//!
//! The technique is the classic uniform-grid spatial hash (Teschner, Heidelberger, Müller,
//! Pomeranets and Gross, "Optimized Spatial Hashing for Collision Detection of Deformable
//! Objects", VMV 2003): a cell is addressed by the whole-number floor of its world position, keyed
//! by a hash of that integer cell, stored in a power-of-two open-addressed table (linear probing),
//! with the cell's own integer position kept in the slot so a probe can tell its cell from a
//! neighbour that hashed into the same slot. A decal whose axis-aligned bounds touch too many
//! cells (or fall outside the table's per-axis range) is "large" and is kept in a short list every
//! hit reads, because sorting it into hundreds of cells would cost more than just testing it.
//!
//! The box test itself is unchanged: the grid only culls *which* decals a hit examines. A decal is
//! listed in every cell its axis-aligned bounds touch, a conservative superset of its oriented
//! box, so the shader still runs the exact oriented-box test and no decal that covers a hit is
//! ever missed. For decals that are not large the examined set is exactly the linear walk's set,
//! so the traced image is bit-identical to the old pass; the only reordering is that a large
//! decal always applies beneath a cell decal (large decals are base layers in practice).

use regia_core::glam::Vec3;

use crate::decal::PtDecal;

/// Side of one world cell, metres. A few metres fits a decal (typically 0.5 m to 10 m) so one
/// box lands in a handful of cells.
pub(crate) const CELL_SIZE: f32 = 2.0;
/// Most table slots a hit probes for its cell before giving up (the table is grown until every
/// cell resolves within this many probes).
pub(crate) const MAX_PROBES: u32 = 8;
/// A decal whose axis-aligned bounds touch more cells than this is "large" (read everywhere).
pub(crate) const MAX_CELLS: i64 = 64;
/// Most large decals kept (a handful is fine; hundreds would be tested at every hit).
pub(crate) const MAX_LARGE: usize = 8;
/// Words of one hash-table slot.
pub(crate) const SLOT_WORDS: usize = 3;
/// Words of the packed grid header the shader reads at `first + count * DECAL_WORDS`.
pub(crate) const GRID_HEADER_WORDS: usize = 8;
/// Offset added to a cell coordinate so it packs into 16 bits (a cell at about 65 km a side).
const CELL_OFFSET: i32 = 32_768;

/// The spatial-hash primes (Teschner et al. 2003): three large primes, one per axis, so nearby
/// cells spread across the table.
const HASH_X: u32 = 73_856_093;
const HASH_Y: u32 = 19_349_663;
const HASH_Z: u32 = 83_492_791;

/// A cell address: the whole-number floor of a world position divided by [`CELL_SIZE`].
type Cell = (i32, i32, i32);

/// A built decal grid: the table, the index list, and how many of the list's head are large.
#[derive(Debug, Clone, Default)]
pub(crate) struct DecalGrid {
    /// `slots * SLOT_WORDS` words; empty when there are no cells.
    pub(crate) table: Vec<u32>,
    /// `slots - 1` (so `hash & mask` lands in the table); `0` with no table.
    pub(crate) table_mask: u32,
    /// The large decals first, then each cell's list, in ascending packed-record order.
    pub(crate) indices: Vec<u32>,
    /// How many of `indices`' head are the large decals.
    pub(crate) large_count: u32,
}

/// `floor(v / CELL_SIZE)` as an integer cell coordinate.
#[inline]
fn cell_of(v: f32) -> i32 {
    (v / CELL_SIZE).floor() as i32
}

/// Whether a cell fits the table's 16-bit-per-axis key.
#[inline]
fn in_range(c: Cell) -> bool {
    let (x, y, z) = c;
    [x, y, z]
        .into_iter()
        .all(|v| (-CELL_OFFSET..CELL_OFFSET).contains(&v))
}

/// The hash of a cell's integer position (the shader runs the same arithmetic).
#[inline]
fn hash(c: Cell) -> u32 {
    let (x, y, z) = c;
    (x as u32).wrapping_mul(HASH_X) ^ (y as u32).wrapping_mul(HASH_Y) ^ (z as u32).wrapping_mul(HASH_Z)
}

/// The x and z of a cell packed into one word (low 16 bits x, high 16 bits z).
#[inline]
fn key_xz(c: Cell) -> u32 {
    ((c.0 + CELL_OFFSET) as u32) | (((c.2 + CELL_OFFSET) as u32) << 16)
}

/// The y of a cell packed into the low 16 bits of one word.
#[inline]
fn key_y(c: Cell) -> u32 {
    (c.1 + CELL_OFFSET) as u32
}

/// The world-space axis-aligned bounds of a decal's oriented box.
fn bounds(d: &PtDecal) -> (Vec3, Vec3) {
    let (r, u, f) = d.axes();
    let (hx, hy, hz) = (d.half_size[0], d.half_size[1], d.half_size[2]);
    let center = Vec3::from(d.center);
    let mut lo = Vec3::splat(f32::INFINITY);
    let mut hi = Vec3::splat(f32::NEG_INFINITY);
    for sx in [-1.0_f32, 1.0] {
        for sy in [-1.0_f32, 1.0] {
            for sz in [-1.0_f32, 1.0] {
                let c = center + r * (sx * hx) + u * (sy * hy) + f * (sz * hz);
                lo = lo.min(c);
                hi = hi.max(c);
            }
        }
    }
    (lo, hi)
}

/// Whether `point` lies inside `d`'s oriented box (the shader's first test, unchanged).
#[cfg(test)]
#[must_use]
pub(crate) fn contains(d: &PtDecal, point: Vec3) -> bool {
    let (r, u, f) = d.axes();
    let rel = point - Vec3::from(d.center);
    rel.dot(r).abs() <= d.half_size[0]
        && rel.dot(u).abs() <= d.half_size[1]
        && rel.dot(f).abs() <= d.half_size[2]
}

/// Places every cell in a table of `slots` (each within [`MAX_PROBES`] of its hashed slot);
/// `None` when any cell does not fit, so the caller doubles the table.
fn fill(
    cells: &std::collections::BTreeMap<Cell, Vec<u32>>,
    starts: &[u32],
    slots: usize,
) -> Option<Vec<u32>> {
    let mut table = vec![0u32; slots * SLOT_WORDS];
    for ((cell, list), &start) in cells.iter().zip(starts) {
        let home = hash(*cell) as usize & (slots - 1);
        let mut placed = false;
        for probe in 0..MAX_PROBES as usize {
            let idx = (home + probe) & (slots - 1);
            let slot = &mut table[idx * SLOT_WORDS..idx * SLOT_WORDS + SLOT_WORDS];
            if (slot[1] >> 16) != 0 {
                continue; // occupied by another cell
            }
            slot[0] = key_xz(*cell);
            slot[1] = key_y(*cell) | ((list.len().min(u16::MAX as usize) as u32) << 16);
            slot[2] = start;
            placed = true;
            break;
        }
        if !placed {
            return None;
        }
    }
    Some(table)
}

/// Builds the grid for `order`, the packed decals in packed-record order (ascending priority,
/// stable). Indices in the grid are record positions `0..order.len()`.
pub(crate) fn build_grid(order: &[&PtDecal]) -> DecalGrid {
    let mut cells: std::collections::BTreeMap<Cell, Vec<u32>> = std::collections::BTreeMap::new();
    let mut large: Vec<u32> = Vec::new();
    for (i, d) in order.iter().enumerate() {
        let (lo, hi) = bounds(d);
        let a = (cell_of(lo.x), cell_of(lo.y), cell_of(lo.z));
        let b = (cell_of(hi.x), cell_of(hi.y), cell_of(hi.z));
        let count = (b.0 - a.0 + 1) as i64 * (b.1 - a.1 + 1) as i64 * (b.2 - a.2 + 1) as i64;
        if count > MAX_CELLS || !in_range(a) || !in_range(b) {
            large.push(i as u32);
            continue;
        }
        for z in a.2..=b.2 {
            for y in a.1..=b.1 {
                for x in a.0..=b.0 {
                    cells.entry((x, y, z)).or_default().push(i as u32);
                }
            }
        }
    }
    // `order` is already ascending priority (stable), so iterating it in record order pushes each
    // cell's list and the large list in ascending draw order; no per-list sort is needed.
    large.truncate(MAX_LARGE);
    let large_count = large.len() as u32;
    let mut indices = large;
    let mut starts: Vec<u32> = Vec::with_capacity(cells.len());
    for list in cells.values() {
        starts.push(indices.len() as u32);
        indices.extend_from_slice(list);
    }
    let mut slots = 16usize;
    while slots < cells.len().saturating_mul(2).max(2) {
        slots *= 2;
    }
    let mut table = loop {
        match fill(&cells, &starts, slots) {
            Some(t) => break t,
            None => slots *= 2,
        }
    };
    if cells.is_empty() {
        table.clear();
    }
    DecalGrid {
        table_mask: if table.is_empty() { 0 } else { (slots - 1) as u32 },
        table,
        indices,
        large_count,
    }
}

/// The grid as shader words: the header, then the table, then the indices. `base` is the word
/// offset of the header (right after the decal records), so the header can name absolute offsets.
pub(crate) fn pack_grid(grid: &DecalGrid, base: u32) -> Vec<u32> {
    let table_off = base + GRID_HEADER_WORDS as u32;
    let indices_off = table_off + grid.table.len() as u32;
    let mut words = Vec::with_capacity(GRID_HEADER_WORDS + grid.table.len() + grid.indices.len());
    words.extend_from_slice(&[
        table_off,           // [0] table word offset
        grid.table_mask,     // [1] slots - 1
        grid.large_count,    // [2] large decals
        indices_off,         // [3] indices word offset
        CELL_SIZE.to_bits(), // [4] cell size (f32 bits)
        MAX_PROBES,          // [5] max probes
        1,                   // [6] grid present
        0,                   // [7] spare
    ]);
    words.extend_from_slice(&grid.table);
    words.extend_from_slice(&grid.indices);
    words
}

/// Gathers the decals whose boxes hold `point`, in the shader's application order (the large ones
/// first, then the cell's, each ascending draw order). The CPU mirror of the lookup in
/// `pt_apply_decals`, for the unit tests.
#[cfg(test)]
pub(crate) fn decals_at(grid: &DecalGrid, order: &[&PtDecal], point: Vec3) -> Vec<usize> {
    fn gather(
        grid: &DecalGrid,
        order: &[&PtDecal],
        point: Vec3,
        first: u32,
        count: u32,
        out: &mut Vec<usize>,
    ) {
        for i in 0..count {
            let idx = grid.indices[(first + i) as usize] as usize;
            if let Some(d) = order.get(idx)
                && contains(d, point)
            {
                out.push(idx);
            }
        }
    }

    let mut out = Vec::new();
    gather(grid, order, point, 0, grid.large_count, &mut out);
    let cell = (cell_of(point.x), cell_of(point.y), cell_of(point.z));
    if !grid.table.is_empty() && in_range(cell) {
        let home = hash(cell) as usize & grid.table_mask as usize;
        for probe in 0..MAX_PROBES as usize {
            let idx = (home + probe) & grid.table_mask as usize;
            let base = idx * SLOT_WORDS;
            let count = grid.table[base + 1] >> 16;
            if count == 0 {
                break; // an empty slot: the cell is not in the table
            }
            if grid.table[base] == key_xz(cell) && (grid.table[base + 1] & 0xFFFF) == key_y(cell) {
                gather(grid, order, point, grid.table[base + 2], count, &mut out);
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::glam::Quat;

    /// A decal box of full extent `size` metres, turned `yaw` radians about the up axis, at `at`
    /// (the reference's box helper; `from_box` takes the half extents, so halve it here).
    fn boxed(at: Vec3, size: Vec3, yaw: f32) -> PtDecal {
        PtDecal::from_box(at, Quat::from_rotation_y(yaw), size / 2.0, [1.0, 0.0, 0.0, 1.0])
    }

    fn grid_of(decals: &[PtDecal]) -> (Vec<PtDecal>, DecalGrid) {
        // Packed order: well-formed decals, ascending priority, stable (the same filter and order
        // the records use, so a grid index names the same record).
        let mut sorted: Vec<PtDecal> = decals.iter().filter(|d| d.is_well_formed()).copied().collect();
        sorted.sort_by_key(|d| d.priority);
        let order: Vec<&PtDecal> = sorted.iter().collect();
        let grid = build_grid(&order);
        (sorted, grid)
    }

    fn holds(d: &PtDecal, p: Vec3) -> bool {
        contains(d, p)
    }

    #[test]
    fn no_decals_means_no_table_and_no_hits() {
        let (_, grid) = grid_of(&[]);
        assert!(grid.table.is_empty());
        assert!(grid.indices.is_empty());
        assert_eq!(grid.large_count, 0);
    }

    #[test]
    fn a_point_inside_finds_the_decal_and_outside_does_not() {
        let decals = vec![boxed(Vec3::new(10.0, 1.0, -4.0), Vec3::new(1.0, 1.0, 0.5), 0.0)];
        let (decals, grid) = grid_of(&decals);
        let order: Vec<&PtDecal> = decals.iter().collect();
        assert_eq!(grid.large_count, 0);
        assert_eq!(decals_at(&grid, &order, Vec3::new(10.0, 1.0, -4.0)), vec![0]);
        assert_eq!(decals_at(&grid, &order, Vec3::new(10.4, 1.4, -3.8)), vec![0]);
        assert!(decals_at(&grid, &order, Vec3::new(10.6, 1.0, -4.0)).is_empty());
        assert!(decals_at(&grid, &order, Vec3::new(10.0, 1.0, -3.7)).is_empty());
        assert!(decals_at(&grid, &order, Vec3::new(30.0, 1.0, -4.0)).is_empty());
    }

    #[test]
    fn many_turned_boxes_find_exactly_the_boxes_that_hold_each_point() {
        let mut seed = 1234u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32
        };
        let mut decals = Vec::new();
        for _ in 0..600 {
            let at = Vec3::new((next() - 0.5) * 80.0, (next() - 0.5) * 9.0, (next() - 0.5) * 80.0);
            // Full size 0.2..3.0 (a 3 m box at its worst turn stays under the "large" threshold).
            let size = Vec3::new(0.2 + next() * 2.8, 0.2 + next() * 2.8, 0.2 + next() * 2.8);
            decals.push(boxed(at, size, next() * std::f32::consts::TAU));
        }
        let (decals, grid) = grid_of(&decals);
        let order: Vec<&PtDecal> = decals.iter().collect();
        assert_eq!(grid.large_count, 0);
        assert_eq!((grid.table_mask & (grid.table_mask + 1)), 0, "power of two slots");
        assert_eq!(grid.table.len(), (grid.table_mask as usize + 1) * SLOT_WORDS);
        let mut some = 0;
        let mut rng = 4321u32;
        let mut place = move || {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (rng >> 8) as f32 / (1u32 << 24) as f32
        };
        for _ in 0..4000 {
            let p = Vec3::new(
                (place() - 0.5) * 80.0,
                (place() - 0.5) * 9.0,
                (place() - 0.5) * 80.0,
            );
            let mut expected: Vec<usize> = (0..decals.len()).filter(|&d| holds(&decals[d], p)).collect();
            let mut found = decals_at(&grid, &order, p);
            expected.sort_unstable();
            found.sort_unstable();
            assert_eq!(found, expected, "point {p:?}");
            some += usize::from(!expected.is_empty());
        }
        assert!(some > 100, "the test does look inside boxes ({some})");
    }

    #[test]
    fn a_decal_over_many_cells_is_large_and_read_everywhere() {
        let decals = vec![
            boxed(Vec3::ZERO, Vec3::new(200.0, 0.5, 4.0), 0.0), // a road stripe
            boxed(Vec3::new(3.0, 0.0, 0.0), Vec3::ONE, 0.0),
        ];
        let (decals, grid) = grid_of(&decals);
        let order: Vec<&PtDecal> = decals.iter().collect();
        assert_eq!(grid.large_count, 1);
        assert_eq!(grid.indices.first(), Some(&0));
        assert_eq!(decals_at(&grid, &order, Vec3::new(-90.0, 0.0, 1.0)), vec![0]);
        assert_eq!(decals_at(&grid, &order, Vec3::new(3.0, 0.1, 0.0)), vec![0, 1]);
        assert!(decals_at(&grid, &order, Vec3::new(-90.0, 3.0, 1.0)).is_empty());
    }

    #[test]
    fn more_large_decals_than_the_cap_are_left_out() {
        let mut decals = Vec::new();
        for i in 0..(MAX_LARGE + 3) {
            decals.push(boxed(
                Vec3::new(0.0, i as f32, 0.0),
                Vec3::new(300.0, 0.5, 300.0),
                0.0,
            ));
        }
        let (_, grid) = grid_of(&decals);
        assert_eq!(grid.large_count as usize, MAX_LARGE);
    }

    #[test]
    fn every_overlapping_decal_at_a_point_is_found_and_a_zero_size_box_holds_nothing() {
        let mut decals: Vec<PtDecal> = (0..12)
            .map(|_| boxed(Vec3::new(5.0, 5.0, 5.0), Vec3::ONE, 0.0))
            .collect();
        // A box with a zero depth is not well-formed, so it is packed out and holds nothing.
        decals.push(boxed(Vec3::new(5.0, 5.0, 5.0), Vec3::new(1.0, 0.0, 1.0), 0.0));
        let (decals, grid) = grid_of(&decals);
        let order: Vec<&PtDecal> = decals.iter().collect();
        assert_eq!(order.len(), 12, "the zero-depth box is packed out");
        let found = decals_at(&grid, &order, Vec3::new(5.0, 5.0, 5.0));
        assert_eq!(found.len(), 12, "every overlapping decal applies");
        for (i, &f) in found.iter().enumerate() {
            assert_eq!(f, i, "ascending draw order, from the bottom up");
        }
    }

    #[test]
    fn negative_places_and_cell_edges() {
        let decals = vec![boxed(Vec3::new(-0.5, -0.5, -0.5), Vec3::new(3.0, 3.0, 3.0), 0.0)];
        let (decals, grid) = grid_of(&decals);
        let order: Vec<&PtDecal> = decals.iter().collect();
        for p in [
            Vec3::new(-1.9, -1.9, -1.9),
            Vec3::new(0.9, 0.9, 0.9),
            Vec3::new(-0.01, 0.01, -0.01),
            Vec3::ZERO,
        ] {
            assert_eq!(decals_at(&grid, &order, p).len(), 1, "{p:?}");
        }
        assert!(decals_at(&grid, &order, Vec3::new(1.1, 0.0, 0.0)).is_empty());
    }

    #[test]
    fn a_thousand_decals_scattered_over_a_plane_find_the_same_decals_as_the_linear_walk() {
        // A flat ground plane at y = 0 with 1000 decals dropped on it: at any sample the grid must
        // return exactly the decals the linear walk would, so the traced image matches bit for bit.
        let mut seed = 0x9e37_79b9_u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32
        };
        let rot = Quat::from_rotation_x(std::f32::consts::FRAC_PI_2);
        let mut decals = Vec::new();
        for i in 0..1000 {
            let x = (i % 40) as f32 * 1.5 - 30.0;
            let z = (i / 40) as f32 * 1.5 - 19.0;
            let at = Vec3::new(x + (next() - 0.5) * 0.4, 0.0, z + (next() - 0.5) * 0.4);
            decals.push(PtDecal::from_box(
                at,
                rot,
                Vec3::new(0.4, 0.4, 0.1),
                [1.0, 0.0, 0.0, 1.0],
            ));
        }
        let mut order: Vec<&PtDecal> = decals.iter().filter(|d| d.is_well_formed()).collect();
        order.sort_by_key(|d| d.priority);
        let grid = build_grid(&order);
        assert_eq!(grid.large_count, 0);
        let mut rng = 0x1bad_5eed_u32;
        let mut place = move || {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (rng >> 8) as f32 / (1u32 << 24) as f32
        };
        for _ in 0..2000 {
            let p = Vec3::new((place() - 0.5) * 60.0, 0.0, (place() - 0.5) * 40.0);
            let linear: Vec<usize> = (0..order.len()).filter(|&i| contains(order[i], p)).collect();
            assert_eq!(decals_at(&grid, &order, p), linear, "point {p:?}");
        }
    }

    #[test]
    fn where_decals_overlap_the_higher_priority_is_drawn_last() {
        let mut decals: Vec<PtDecal> = (0..4)
            .map(|_| boxed(Vec3::new(5.0, 5.0, 5.0), Vec3::ONE, 0.0))
            .collect();
        decals[0].priority = 5;
        decals[2].priority = -1;
        let (decals, grid) = grid_of(&decals);
        let order: Vec<&PtDecal> = decals.iter().collect();
        // Packed order (ascending priority, stable): decal 2 (p -1), 1 (p 0), 3 (p 0), 0 (p 5).
        // `decals_at` returns record positions in that order, so the highest priority (decal 0) is
        // at the end, drawn last (on top).
        assert_eq!(
            decals_at(&grid, &order, Vec3::new(5.0, 5.0, 5.0)),
            vec![0, 1, 2, 3]
        );
        assert_eq!(order[0].priority, -1);
        assert_eq!(order[3].priority, 5);
    }

    #[test]
    fn the_packed_grid_header_names_each_part() {
        let decals = vec![
            boxed(Vec3::new(1.0, 1.0, 1.0), Vec3::ONE, 0.0),
            boxed(Vec3::ZERO, Vec3::new(300.0, 0.5, 300.0), 0.0),
        ];
        let (decals, grid) = grid_of(&decals);
        let order: Vec<&PtDecal> = decals.iter().collect();
        assert_eq!(grid.large_count, 1);
        let words = pack_grid(&grid, 1000);
        assert_eq!(
            words.len(),
            GRID_HEADER_WORDS + grid.table.len() + grid.indices.len()
        );
        assert_eq!(words[0], 1000 + GRID_HEADER_WORDS as u32);
        assert_eq!(words[1], grid.table_mask);
        assert_eq!(words[2], 1);
        assert_eq!(words[3], words[0] + grid.table.len() as u32);
        assert_eq!(words[5], MAX_PROBES);
        assert_eq!(words[6], 1);
        assert_eq!(words[7], 0);
        assert_eq!(f32::from_bits(words[4]), CELL_SIZE);
        // The indices start with the large decal's number (the region follows the header and
        // table, so index it relatively, not by the absolute offset in the header).
        let indices_start = GRID_HEADER_WORDS + grid.table.len();
        assert_eq!(words[indices_start], 1);
        assert!(decals_at(&grid, &order, Vec3::new(1.0, 1.0, 1.0)).contains(&0));
    }
}
