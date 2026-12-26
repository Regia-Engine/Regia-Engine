// SPDX-License-Identifier: MIT
// Ported from merrell42/model-synthesis @ 6c15a43c6ae113aad3e070af4194b2dabeef3dc2 (MIT),
// src/synthesizer.cpp, src/synthesizer.h.
// Upstream: https://github.com/merrell42/model-synthesis
// Copyright (c) 2007 - 2021 Paul Merrell
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Sub-block modification and rollback for Wave Function Collapse grids.
//!
//! Adapts Paul Merrell's block-modification loop (`Synthesizer::synthesize`, `synthesizeBlock`,
//! `addBoundary`, `saveBlock`, `restoreBlock`) to re-synthesize a rectangular sub-block of an
//! already-valid grid while pinning its 1-cell exterior boundary so the modified block seamlessly
//! matches the surrounding tiles.

use crate::wfc::{Boundary, CellConstraints, GridSize, TileId, WfcGrid, WfcModel, WfcOptions};
use crate::wfc_constraints::{
    BorderConstraint, CountConstraint, GlobalConstraints, PathConstraint, solve_constrained_cancellable,
    verify_global_constraints,
};

/// An axis-aligned sub-block inside a full WFC grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockWindow {
    /// Origin `(x, y, z)` of the interior block inside the full grid.
    pub start: [usize; 3],
    /// Dimensions `(width, height, depth)` of the interior block.
    pub size: [usize; 3],
}

impl BlockWindow {
    /// Clamps a requested window to fit inside `grid_size`. Returns `None` if any dimension is 0.
    #[must_use]
    pub fn clamped(grid_size: GridSize, start: [usize; 3], size: [usize; 3]) -> Option<Self> {
        let dims = [grid_size.width, grid_size.height, grid_size.depth];
        let mut s = [0usize; 3];
        let mut w = [0usize; 3];
        for axis in 0..3 {
            if dims[axis] == 0 || size[axis] == 0 {
                return None;
            }
            let clamped_size = size[axis].min(dims[axis]);
            let max_start = dims[axis] - clamped_size;
            s[axis] = start[axis].min(max_start);
            w[axis] = clamped_size;
        }
        Some(Self { start: s, size: w })
    }

    /// Whether global coordinate `(x, y, z)` lies inside this block's interior.
    #[must_use]
    pub fn contains(&self, coord: [usize; 3]) -> bool {
        (0..3).all(|axis| coord[axis] >= self.start[axis] && coord[axis] < self.start[axis] + self.size[axis])
    }
}

/// Computes half-block-stride window origins across `grid_size`, matching `Synthesizer::synthesize`.
#[must_use]
pub fn block_windows(grid_size: GridSize, block_size: [usize; 3]) -> Vec<BlockWindow> {
    let dims = [grid_size.width, grid_size.height, grid_size.depth];
    let mut bsize = [1usize; 3];
    let mut shifts = [1usize; 3];
    let mut steps = [1usize; 3];
    let mut max_starts = [0usize; 3];
    for axis in 0..3 {
        if dims[axis] == 0 {
            return Vec::new();
        }
        bsize[axis] = block_size[axis].max(1).min(dims[axis]);
        shifts[axis] = (bsize[axis] / 2).max(1);
        max_starts[axis] = dims[axis] - bsize[axis];
        steps[axis] = if max_starts[axis] == 0 {
            1
        } else {
            max_starts[axis].div_ceil(shifts[axis]) + 1
        };
    }
    let mut out = Vec::new();
    for zs in 0..steps[2] {
        let z0 = (zs * shifts[2]).min(max_starts[2]);
        for ys in 0..steps[1] {
            let y0 = (ys * shifts[1]).min(max_starts[1]);
            for xs in 0..steps[0] {
                let x0 = (xs * shifts[0]).min(max_starts[0]);
                out.push(BlockWindow {
                    start: [x0, y0, z0],
                    size: bsize,
                });
            }
        }
    }
    out
}

/// Saves the tiles currently inside `window` from `tiles` (x-fastest on `grid_size`).
#[must_use]
pub fn save_block(grid_size: GridSize, tiles: &[TileId], window: BlockWindow) -> Vec<TileId> {
    let mut saved = Vec::with_capacity(window.size[0] * window.size[1] * window.size[2]);
    for dz in 0..window.size[2] {
        for dy in 0..window.size[1] {
            for dx in 0..window.size[0] {
                let idx = grid_size
                    .index(window.start[0] + dx, window.start[1] + dy, window.start[2] + dz)
                    .unwrap_or(0);
                saved.push(tiles.get(idx).copied().unwrap_or(0));
            }
        }
    }
    saved
}

/// Restores a previously saved block back into `tiles` (rollback on failed modification).
pub fn restore_block(grid_size: GridSize, tiles: &mut [TileId], window: BlockWindow, saved: &[TileId]) {
    let mut cursor = 0usize;
    for dz in 0..window.size[2] {
        for dy in 0..window.size[1] {
            for dx in 0..window.size[0] {
                if let (Some(idx), Some(&tile)) = (
                    grid_size.index(window.start[0] + dx, window.start[1] + dy, window.start[2] + dz),
                    saved.get(cursor),
                ) && let Some(slot) = tiles.get_mut(idx)
                {
                    *slot = tile;
                }
                cursor += 1;
            }
        }
    }
}

/// The padded sub-grid that wraps `window` with a 1-cell exterior boundary on every interior face.
struct PaddedBlock {
    origin: [usize; 3],
    size: GridSize,
    /// Offset of `window.start` inside the padded sub-grid (`0` or `1` per axis).
    offset: [usize; 3],
}

impl PaddedBlock {
    fn from_window(grid_size: GridSize, window: BlockWindow) -> Self {
        let dims = [grid_size.width, grid_size.height, grid_size.depth];
        let mut origin = [0usize; 3];
        let mut offset = [0usize; 3];
        let mut ext = [0usize; 3];
        for axis in 0..3 {
            let has_lo = window.start[axis] > 0;
            let has_hi = window.start[axis] + window.size[axis] < dims[axis];
            offset[axis] = usize::from(has_lo);
            origin[axis] = window.start[axis] - offset[axis];
            ext[axis] = window.size[axis] + usize::from(has_lo) + usize::from(has_hi);
        }
        Self {
            origin,
            size: GridSize::new_3d(ext[0], ext[1], ext[2]),
            offset,
        }
    }
}

/// Shared context for sub-block modification and repair passes.
#[derive(Clone, Copy)]
pub struct BlockModifyContext<'a> {
    /// Compiled WFC model.
    pub model: &'a WfcModel,
    /// Per-cell pins on the full grid.
    pub base_constraints: &'a CellConstraints,
    /// Global constraints that must hold on the full grid.
    pub global: &'a GlobalConstraints,
    /// Solver options (boundary mode and backtrack cap).
    pub opts: &'a WfcOptions,
}

/// Re-synthesizes a single `window` inside `grid`, pinning its 1-cell exterior boundary to match
/// the surrounding tiles and preserving `ctx.base_constraints` and `ctx.global` inside the window.
/// Returns `Some(updated_grid)` when the modified block satisfies adjacency and all `ctx.global`
/// constraints on the full grid, or `None` (leaving the original grid unchanged).
pub fn modify_block(
    ctx: &BlockModifyContext<'_>,
    grid: &WfcGrid,
    window: BlockWindow,
    seed: u64,
    cancelled: &dyn Fn() -> bool,
) -> Option<WfcGrid> {
    let BlockModifyContext {
        model,
        base_constraints,
        global,
        opts,
    } = *ctx;
    if opts.boundary == Boundary::Periodic {
        // Periodic grids wrap across all faces; a fixed-boundary sub-block would not preserve
        // wrap-around seams when the block touches a grid edge.
        let dims = [grid.width(), grid.height(), grid.depth()];
        if (0..3).any(|a| window.start[a] == 0 || window.start[a] + window.size[a] == dims[a]) {
            return None;
        }
    }
    let full_size = grid.size();
    let padded = PaddedBlock::from_window(full_size, window);
    let mut sub_pins = CellConstraints::new();

    // Pin the 1-cell exterior boundary of the padded block to the existing grid tiles (addBoundary).
    for lz in 0..padded.size.depth {
        for ly in 0..padded.size.height {
            for lx in 0..padded.size.width {
                let gx = padded.origin[0] + lx;
                let gy = padded.origin[1] + ly;
                let gz = padded.origin[2] + lz;
                if !window.contains([gx, gy, gz]) {
                    let tile = grid.get(gx, gy, gz)?;
                    sub_pins.force_one([lx, ly, lz], tile);
                }
            }
        }
    }

    // Carry over explicit user cell constraints that fall inside the interior window.
    for (coord, allowed) in base_constraints.iter() {
        if window.contains(coord) {
            let local = [
                coord[0] - padded.origin[0],
                coord[1] - padded.origin[1],
                coord[2] - padded.origin[2],
            ];
            sub_pins.force(local, allowed);
        }
    }

    // Carry over border constraints cell-by-cell inside the interior window.
    let tile_count = model.tile_count();
    for border in &global.borders {
        for dz in 0..window.size[2] {
            for dy in 0..window.size[1] {
                for dx in 0..window.size[0] {
                    let gx = window.start[0] + dx;
                    let gy = window.start[1] + dy;
                    let gz = window.start[2] + dz;
                    if !border.matches_cell(full_size, gx, gy, gz) {
                        continue;
                    }
                    let local = [
                        padded.offset[0] + dx,
                        padded.offset[1] + dy,
                        padded.offset[2] + dz,
                    ];
                    let current: Vec<TileId> = match sub_pins.get(local) {
                        Some(existing) => existing.to_vec(),
                        None => (0..tile_count).collect(),
                    };
                    let filtered: Vec<TileId> = current
                        .into_iter()
                        .filter(|t| {
                            let in_set = border.tiles.contains(t);
                            if border.ban { !in_set } else { in_set }
                        })
                        .collect();
                    if filtered.is_empty() {
                        return None;
                    }
                    sub_pins.force(local, &filtered);
                }
            }
        }
    }

    // Adjust count constraints for tiles strictly outside the padded sub-grid.
    let mut sub_counts = Vec::with_capacity(global.counts.len());
    for count in &global.counts {
        let mut outside = 0usize;
        for z in 0..full_size.depth {
            for y in 0..full_size.height {
                for x in 0..full_size.width {
                    let in_padded = x >= padded.origin[0]
                        && x < padded.origin[0] + padded.size.width
                        && y >= padded.origin[1]
                        && y < padded.origin[1] + padded.size.height
                        && z >= padded.origin[2]
                        && z < padded.origin[2] + padded.size.depth;
                    if !in_padded
                        && let Some(t) = grid.get(x, y, z)
                        && count.tiles.contains(&t)
                    {
                        outside += 1;
                    }
                }
            }
        }
        let min = count.min.map(|m| m.saturating_sub(outside));
        let max = match count.max {
            Some(m) if m < outside => return None,
            Some(m) => Some(m - outside),
            None => None,
        };
        if let (Some(lo), Some(hi)) = (min, max)
            && lo > hi
        {
            return None;
        }
        sub_counts.push(CountConstraint {
            tiles: count.tiles.clone(),
            min,
            max,
            eager: false,
        });
    }

    // Restrict any path constraint whose endpoints all fall inside the padded block.
    let mut sub_paths = Vec::new();
    for path in &global.paths {
        let mut local_endpoints = Vec::new();
        let mut all_inside = true;
        for &ep in &path.endpoints {
            if ep[0] >= padded.origin[0]
                && ep[0] < padded.origin[0] + padded.size.width
                && ep[1] >= padded.origin[1]
                && ep[1] < padded.origin[1] + padded.size.height
                && ep[2] >= padded.origin[2]
                && ep[2] < padded.origin[2] + padded.size.depth
            {
                local_endpoints.push([
                    ep[0] - padded.origin[0],
                    ep[1] - padded.origin[1],
                    ep[2] - padded.origin[2],
                ]);
            } else {
                all_inside = false;
            }
        }
        if all_inside && !local_endpoints.is_empty() {
            sub_paths.push(PathConstraint {
                tiles: path.tiles.clone(),
                endpoints: local_endpoints,
                single_component: path.single_component,
                connectivity: path.connectivity.clone(),
                use_pick_heuristic: path.use_pick_heuristic,
            });
        }
    }

    let sub_global = GlobalConstraints {
        borders: Vec::<BorderConstraint>::new(),
        counts: sub_counts,
        paths: sub_paths,
        max_restarts: 0,
        block_repair_attempts: 0,
    };
    let sub_opts = WfcOptions {
        boundary: Boundary::Fixed,
        max_backtracks: opts.max_backtracks.min(1_000),
    };
    let (sub_grid, _) = solve_constrained_cancellable(
        model,
        padded.size,
        &sub_pins,
        &sub_global,
        seed,
        &sub_opts,
        cancelled,
    )
    .ok()?;

    // Splice the re-synthesized interior back into a copy of the full grid, with rollback on failure.
    let mut merged_tiles = grid.tiles().to_vec();
    let mut merged_values = grid.values().to_vec();
    let saved_tiles = save_block(full_size, &merged_tiles, window);
    for dz in 0..window.size[2] {
        for dy in 0..window.size[1] {
            for dx in 0..window.size[0] {
                let lx = padded.offset[0] + dx;
                let ly = padded.offset[1] + dy;
                let lz = padded.offset[2] + dz;
                let gx = window.start[0] + dx;
                let gy = window.start[1] + dy;
                let gz = window.start[2] + dz;
                let g_idx = full_size.index(gx, gy, gz)?;
                let l_idx = padded.size.index(lx, ly, lz)?;
                merged_tiles[g_idx] = sub_grid.tiles()[l_idx];
                merged_values[g_idx] = sub_grid.values()[l_idx];
            }
        }
    }

    let candidate = WfcGrid::from_raw(full_size, merged_tiles, merged_values);
    if candidate.validate(model, opts.boundary)
        && verify_global_constraints(&candidate, opts.boundary, global)
    {
        Some(candidate)
    } else {
        // Explicit rollback of the modified window.
        let mut rolled = candidate.tiles().to_vec();
        restore_block(full_size, &mut rolled, window, &saved_tiles);
        let _ = rolled;
        None
    }
}

/// Attempts bounded localized block repair on an adjacency-valid grid (for example one solved with
/// borders and pins, needing a localized count or path adjustment) using Model Synthesis's sliding
/// sub-block window with save/restore rollback.
pub(crate) fn repair_grid_with_blocks(
    ctx: &BlockModifyContext<'_>,
    seed_grid: &WfcGrid,
    seed: u64,
    max_attempts: usize,
    cancelled: &dyn Fn() -> bool,
) -> Option<(WfcGrid, usize)> {
    if max_attempts == 0 {
        return None;
    }
    let full_size = seed_grid.size();
    let block_size = [
        (full_size.width / 2).max(3).min(full_size.width),
        (full_size.height / 2).max(3).min(full_size.height),
        if full_size.depth <= 1 {
            1
        } else {
            (full_size.depth / 2).max(2).min(full_size.depth)
        },
    ];
    let windows = block_windows(full_size, block_size);
    if windows.is_empty() {
        return None;
    }
    let mut attempts = 0usize;
    for attempt in 0..max_attempts {
        if cancelled() {
            return None;
        }
        let window = windows[attempt % windows.len()];
        let attempt_seed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(
            (attempt as u64)
                .wrapping_add(1)
                .wrapping_mul(0xBF58_476D_1CE4_E5B9),
        );
        attempts += 1;
        if let Some(repaired) = modify_block(ctx, seed_grid, window, attempt_seed, cancelled) {
            return Some((repaired, attempts));
        }
    }
    None
}
