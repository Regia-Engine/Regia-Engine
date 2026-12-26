// SPDX-License-Identifier: MPL-2.0
//! Integer height edits on a [`HeightGrid`]'s samples: a cone crater ([`cone_dig`]) and a berm ring
//! around it ([`ring_raise`]), with whole-millimeter arithmetic and a deterministic dirty list
//! (ADR-14925).
//!
//! The grid is the one height store: an edit reads each sample as `m_to_mm(stored * height_scale)`,
//! changes it in integer millimeters (products in `i128`, so no parameter overflows), clamps it to
//! [`HeightEditLimits`] and writes back `mm_to_m(mm) / height_scale` (with a scale of 1 the stored
//! sample is `mm as f32 / 1000`, bit for bit). Centers, radii and ring widths count samples in
//! stored order (`(ix, iz)`, `ix` the stored column); sizes and depths are parameters.
//!
//! Each edit visits samples row by row (`iz` ascending, then `ix` ascending) over the square around
//! the center clipped to the grid, and returns the stored `(ix, iz)` of every sample it wrote in
//! that order, each once (a sample the clamp held at its old height counts). [`dirty_cells`] turns
//! that list into the world cells a debris re-settle pass reads
//! (`DebrisSystem::notify_dirty_cells`, `FixedDebris::notify_dirty_cells`). Peaks are rebuilt once
//! per edit that wrote a sample.

use crate::debris::DirtyCell;
use crate::debris::fixed::{m_to_mm, mm_to_m};
use crate::geom::height::{HeightGrid, Scale};

/// The range an edited height is clamped to, in millimeters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HeightEditLimits {
    /// Lowest height an edit writes (mm).
    pub min_mm: i32,
    /// Highest height an edit writes (mm).
    pub max_mm: i32,
}

impl HeightEditLimits {
    /// Fixture values: ±1,000 m.
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            min_mm: -1_000_000,
            max_mm: 1_000_000,
        }
    }

    /// `v` limited to `[min_mm, max_mm]`: `max(v, min)` then `min(_, max)`, so inverted limits
    /// never panic.
    fn clamp(&self, v: i64) -> i32 {
        v.max(i64::from(self.min_mm)).min(i64::from(self.max_mm)) as i32
    }
}

/// The square of samples `[c - reach, c + reach]` on each axis clipped to the grid, as inclusive
/// `i64` bounds, or `None` if it misses the grid.
fn clipped_square(grid: &HeightGrid, cx: i32, cz: i32, reach: i64) -> Option<(i64, i64, i64, i64)> {
    let cols = grid.cols() as i64;
    let rows = grid.rows() as i64;
    let x0 = (i64::from(cx) - reach).max(0);
    let x1 = (i64::from(cx) + reach).min(cols - 1);
    let z0 = (i64::from(cz) - reach).max(0);
    let z1 = (i64::from(cz) + reach).min(rows - 1);
    (x0 <= x1 && z0 <= z1).then_some((x0, x1, z0, z1))
}

fn usable_scale(grid: &HeightGrid) -> Option<Scale> {
    let s = grid.frame().height_scale;
    s.is_usable().then_some(s)
}

/// Dig a cone crater centered on sample `(cx, cz)`.
///
/// For every sample with `d² = dx² + dz² <= r²` (`r = radius_cells`), the drop is
/// `depth * (r² - d²) / r²` (exact `i128` product, truncating division), where `depth` is
/// `depth_mm` reinterpreted as `i32` (a depth above `i32::MAX` is negative and digs nothing). A
/// drop of 0 or less leaves the sample alone; the rim (`d = r`) is never touched. A zero radius, a
/// zero depth, a radius above `i32::MAX`, or a grid whose `height_scale` is 0 or not finite edits
/// nothing.
///
/// Returns the stored `(ix, iz)` of every written sample, row by row.
pub fn cone_dig(
    grid: &mut HeightGrid,
    cx: i32,
    cz: i32,
    radius_cells: u32,
    depth_mm: u32,
    limits: &HeightEditLimits,
) -> Vec<(i32, i32)> {
    let depth = depth_mm as i32;
    let mut dirty = Vec::new();
    if radius_cells == 0 || depth == 0 || radius_cells > i32::MAX as u32 {
        return dirty;
    }
    let Some(scale) = usable_scale(grid) else {
        return dirty;
    };
    let r = i64::from(radius_cells);
    let r2 = r * r;
    let Some((x0, x1, z0, z1)) = clipped_square(grid, cx, cz, r) else {
        return dirty;
    };
    for z in z0..=z1 {
        for x in x0..=x1 {
            let dx = x - i64::from(cx);
            let dz = z - i64::from(cz);
            let d2 = dx * dx + dz * dz;
            if d2 > r2 {
                continue;
            }
            // `depth * (r² - d²)` reaches about 2^93; the quotient is at most `depth`.
            let delta = (i128::from(depth) * i128::from(r2 - d2) / i128::from(r2)) as i64;
            if delta <= 0 {
                continue;
            }
            let (ix, iz) = (x as usize, z as usize);
            let now = m_to_mm(grid.sample(ix, iz));
            let next = limits.clamp(i64::from(now) - delta);
            grid.set_raw_sample(ix, iz, scale.invert(mm_to_m(next)));
            dirty.push((x as i32, z as i32));
        }
    }
    if !dirty.is_empty() {
        grid.rebuild_peaks();
    }
    dirty
}

/// Raise a berm ring around a crater of radius `radius_cells` centered on sample `(cx, cz)`.
///
/// With `outer = radius_cells + ring_width_cells`, every sample with `r² < d² <= outer²` rises by
/// `depth_mm * (outer² - d²) / (2 * outer²)` (exact `i128` product, truncating division); a rise of 0 leaves the sample
/// alone. A zero radius, a zero depth, a radius or outer radius above `i32::MAX`, or a grid whose
/// `height_scale` is 0 or not finite edits nothing.
///
/// Returns the stored `(ix, iz)` of every written sample, row by row.
pub fn ring_raise(
    grid: &mut HeightGrid,
    cx: i32,
    cz: i32,
    radius_cells: u32,
    ring_width_cells: u32,
    depth_mm: u32,
    limits: &HeightEditLimits,
) -> Vec<(i32, i32)> {
    let mut dirty = Vec::new();
    if radius_cells == 0 || depth_mm == 0 {
        return dirty;
    }
    let outer = i64::from(radius_cells) + i64::from(ring_width_cells);
    if outer > i64::from(i32::MAX) {
        return dirty;
    }
    let Some(scale) = usable_scale(grid) else {
        return dirty;
    };
    let r = i64::from(radius_cells);
    let outer2 = outer * outer;
    let Some((x0, x1, z0, z1)) = clipped_square(grid, cx, cz, outer) else {
        return dirty;
    };
    for z in z0..=z1 {
        for x in x0..=x1 {
            let dx = x - i64::from(cx);
            let dz = z - i64::from(cz);
            let d2 = dx * dx + dz * dz;
            if d2 <= r * r || d2 > outer2 {
                continue;
            }
            // `depth * (outer² - d²)` reaches about 2^94; the quotient is at most `depth / 2`.
            let lift = (i128::from(depth_mm) * i128::from(outer2 - d2) / (2 * i128::from(outer2))) as i64;
            if lift <= 0 {
                continue;
            }
            let (ix, iz) = (x as usize, z as usize);
            let now = m_to_mm(grid.sample(ix, iz));
            let next = limits.clamp(i64::from(now) + lift);
            grid.set_raw_sample(ix, iz, scale.invert(mm_to_m(next)));
            dirty.push((x as i32, z as i32));
        }
    }
    if !dirty.is_empty() {
        grid.rebuild_peaks();
    }
    dirty
}

/// The world cells touching the edited samples `edited` (stored `(ix, iz)`, as an edit returns
/// them), sorted and without duplicates: every cell that has one of the samples as a corner.
/// Cell columns count from the grid's low `x` corner, so a [`crate::geom::height::GridFrame::mirror_x`]
/// grid maps stored column `ix` to world column `cols - 1 - ix`. Samples off the grid are skipped.
#[must_use]
pub fn dirty_cells(edited: &[(i32, i32)], grid: &HeightGrid) -> Vec<DirtyCell> {
    let cols = grid.cols();
    let rows = grid.rows();
    let mut cells = Vec::new();
    if cols < 2 || rows < 2 {
        return cells;
    }
    for &(ix, iz) in edited {
        let (Ok(ix), Ok(iz)) = (usize::try_from(ix), usize::try_from(iz)) else {
            continue;
        };
        if ix >= cols || iz >= rows {
            continue;
        }
        let wx = if grid.frame().mirror_x { cols - 1 - ix } else { ix };
        for col in wx.saturating_sub(1)..=wx.min(cols - 2) {
            for row in iz.saturating_sub(1)..=iz.min(rows - 2) {
                cells.push(DirtyCell { col, row });
            }
        }
    }
    cells.sort_unstable();
    cells.dedup();
    cells
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::height::{GridFrame, HeightInterp};

    fn grid(frame: GridFrame, side: usize) -> HeightGrid {
        match HeightGrid::new(frame, HeightInterp::Bilinear, side, side, vec![0.0; side * side]) {
            Ok(g) => g,
            Err(e) => panic!("grid: {e:?}"),
        }
    }

    #[test]
    fn scaled_grid_stores_scaled_samples() {
        let frame = GridFrame {
            height_scale: Scale::Mul(0.5),
            ..GridFrame::default()
        };
        let mut g = grid(frame, 5);
        cone_dig(&mut g, 2, 2, 2, 2000, &HeightEditLimits::compat_fixture());
        assert_eq!(m_to_mm(g.sample(2, 2)), -2000);
        assert_eq!(g.raw_samples()[2 * 5 + 2], -4.0);
    }

    #[test]
    fn zero_scale_edits_nothing() {
        let frame = GridFrame {
            height_scale: Scale::Mul(0.0),
            ..GridFrame::default()
        };
        let mut g = grid(frame, 5);
        assert!(cone_dig(&mut g, 2, 2, 2, 2000, &HeightEditLimits::compat_fixture()).is_empty());
    }

    #[test]
    fn dirty_cells_mirror_and_edges() {
        let plain = grid(GridFrame::default(), 4);
        let cells = dirty_cells(&[(0, 0), (3, 3), (0, 0), (9, 1), (-1, 0)], &plain);
        assert_eq!(
            cells,
            vec![DirtyCell { col: 0, row: 0 }, DirtyCell { col: 2, row: 2 }]
        );
        let mirrored = grid(
            GridFrame {
                mirror_x: true,
                ..GridFrame::default()
            },
            4,
        );
        let cells = dirty_cells(&[(0, 1)], &mirrored);
        assert_eq!(
            cells,
            vec![DirtyCell { col: 2, row: 0 }, DirtyCell { col: 2, row: 1 }]
        );
    }

    #[test]
    fn inverted_limits_do_not_panic() {
        let mut g = grid(GridFrame::default(), 5);
        let limits = HeightEditLimits {
            min_mm: 10,
            max_mm: -10,
        };
        assert!(!cone_dig(&mut g, 2, 2, 2, 2000, &limits).is_empty());
    }
}
