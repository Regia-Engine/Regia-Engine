// SPDX-License-Identifier: MPL-2.0

//! C12: [`GridFootStep`] under [`FootParams::compat_fixture`] against reference copies of a partner
//! game's stamped support grid, `resolve_feet`, `slide_move`, `push_circle_out`,
//! `push_out_of_hull_box`, `push_out_of_wall_ring`, `SphereBuckets`, `collide_on_foot`,
//! `pilot_floor_y` and `free_spot` (ADR-14832, ADR-16861).
//!
//! The reference copies in `mod oracle` are written with plain `f32` methods in the operation order
//! of the source; [`GridFootStep`], [`SphereBuckets`] and [`free_spot_or_fallback`] must reproduce
//! every position, velocity, floor height and exit point bit for bit (`to_bits`) on 100 000 seeded
//! steps over synthetic grids (floors at several heights, walls, multi-span seams, door mouths,
//! buildings with and without grids, rotated hull boxes, loose and fixed blocker boxes, bucketed
//! rock spheres and gallery floors).
//!
//! Edits to the reference copies (ADR-14874): identifiers are renamed to generic ones; the game's
//! constants are named `ORACLE_*` constants in `mod oracle`; entity tables are slices of plain
//! structs; `push_out_of_hull_box` keeps the ADR-14351/ADR-14466 whole stand-off inside `1e-6` m
//! (for `dist == 0` and `dist >= 1e-6` both paths execute the exact same operations, and seeded
//! steps avoid the sub-micrometer band outside a box face); code is reformatted.
//!
//! A failure is a Regia bug: changing an expected value is a product decision under ADR-14832 and
//! needs a version bump.

use regia_detsim::math;
use regia_phys_core::arena::EntityId;
use regia_phys_core::character::CharacterStep;
use regia_phys_core::collide::response::disc::{DiscBody, DiscPushParams, DiscPushSolver, DiscRole};
use regia_phys_core::collide::response::hooks::{BodyLayers, PairFilter};
use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::query::free_spot::{
    FloorBandParams, FreeSpotOccupant, FreeSpotRingParams, free_spot_or_fallback,
};
use regia_world_geom::column_floor::SupportShapes;
use regia_world_geom::compat::mesh::synthetic_gallery;
use regia_world_geom::compat::onfoot::{Blocker, PilotGrid, door_local};
use regia_world_geom::compat::sampler::{HEIGHT_METERS_PER_COUNT, HeightGrid, TerrainSampler};
use regia_world_geom::compat::state::TunnelsState;
use regia_world_geom::grid_foot::{
    BuildingCollider, CompatGalleryFloor, FootParams, GridFootInput, GridFootState, GridFootStep,
    GridFootWorld, HullBoxCollider, SphereBuckets, SphereCollider,
};
use regia_world_geom::support_grid::{SupportGridCookInput, cook_support_grid};

const SCENES: usize = 40;
const STEPS_PER_SCENE: usize = 2_500;
const TOTAL_STEPS: usize = SCENES * STEPS_PER_SCENE;

// ---------------------------------------------------------------------------------------------
// Reference copies (plain f32 methods, source operation order; fixture values inline).
// ---------------------------------------------------------------------------------------------

#[allow(
    clippy::collapsible_if,
    clippy::disallowed_methods,
    clippy::too_many_arguments,
    reason = "the reference copies keep the plain float methods and nesting of the copied code"
)]
mod oracle {
    use std::collections::BTreeMap;

    use regia_detsim::math;
    use regia_world_geom::compat::sampler::{FloorSurface, TerrainSampler};
    use regia_world_geom::compat::state::TunnelsState;

    pub const ORACLE_RADIUS_M: f32 = 0.35;
    pub const ORACLE_HEIGHT_M: f32 = 1.85;
    pub const ORACLE_DOOR_WIDTH_M: f32 = 1.10;
    pub const ORACLE_BUILDING_RADIUS_M: f32 = 9.0;
    pub const ORACLE_STEP_M: f32 = 0.55;
    pub const ORACLE_SKIN_M: f32 = 0.04;
    pub const ORACLE_STEP_DOWN_M: f32 = 0.55;
    pub const ORACLE_BUILDING_WALL_M: f32 = 1.2;
    pub const ORACLE_CELL_M: f32 = 0.75;
    pub const ORACLE_FLOOR_MATCH_M: f32 = 0.30;
    pub const ORACLE_MAX_WALL_SPANS: usize = 4;
    pub const ORACLE_SPAN_JOIN_M: f32 = 0.10;
    pub const ORACLE_LIP_THICK_M: f32 = 0.3;
    pub const ORACLE_LIP_REACH_M: f32 = 0.35;
    pub const ORACLE_BUCKET_M: f32 = 16.0;
    pub const ORACLE_BUCKET_MARGIN_M: f32 = 1.0;
    pub const ORACLE_MAX_PUSH_M: f32 = 0.5;
    pub const ORACLE_BODY_BAND_BELOW_M: f32 = 4.0;
    pub const ORACLE_BODY_BAND_ABOVE_M: f32 = 6.0;
    pub const ORACLE_BUILDING_BAND_ABOVE_M: f32 = 40.0;
    pub const ORACLE_AIRBORNE_CLEAR_STATIC_M: f32 = 12.0;
    pub const ORACLE_HOP_OUT_CLEARANCE_M: f32 = 2.0;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct OracleBlocker {
        pub min: [f32; 3],
        pub max: [f32; 3],
        pub force_block: bool,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct OracleWallSpan {
        pub lo: f32,
        pub hi: f32,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct OracleCell {
        pub floor_y: f32,
        pub has_floor: bool,
        span_count: u8,
        spans: [OracleWallSpan; ORACLE_MAX_WALL_SPANS],
    }

    impl Default for OracleCell {
        fn default() -> Self {
            Self {
                floor_y: 0.0,
                has_floor: false,
                span_count: 0,
                spans: [OracleWallSpan::default(); ORACLE_MAX_WALL_SPANS],
            }
        }
    }

    impl OracleCell {
        pub fn spans(&self) -> &[OracleWallSpan] {
            &self.spans[..self.span_count as usize]
        }

        pub fn add_wall(&mut self, lo: f32, hi: f32) {
            if !(lo.is_finite() && hi.is_finite()) || hi < lo {
                return;
            }
            let (mut lo, mut hi) = (lo, hi);
            let mut out = [OracleWallSpan::default(); ORACLE_MAX_WALL_SPANS + 1];
            let mut n = 0usize;
            let mut placed = false;
            for &s in self.spans() {
                if s.hi + ORACLE_SPAN_JOIN_M < lo {
                    out[n] = s;
                    n += 1;
                } else if hi + ORACLE_SPAN_JOIN_M < s.lo {
                    if !placed {
                        out[n] = OracleWallSpan { lo, hi };
                        n += 1;
                        placed = true;
                    }
                    out[n] = s;
                    n += 1;
                } else {
                    lo = lo.min(s.lo);
                    hi = hi.max(s.hi);
                }
            }
            if !placed {
                out[n] = OracleWallSpan { lo, hi };
                n += 1;
            }
            if n > ORACLE_MAX_WALL_SPANS {
                let mut at = 0usize;
                let mut best = f32::INFINITY;
                for i in 0..n - 1 {
                    let gap = out[i + 1].lo - out[i].hi;
                    if gap < best {
                        best = gap;
                        at = i;
                    }
                }
                out[at].hi = out[at].hi.max(out[at + 1].hi);
                for i in at + 1..n - 1 {
                    out[i] = out[i + 1];
                }
                n -= 1;
            }
            self.spans[..n].copy_from_slice(&out[..n]);
            for slot in &mut self.spans[n..] {
                *slot = OracleWallSpan::default();
            }
            self.span_count = n as u8;
        }

        pub fn clear_walls_overlapping(&mut self, y0: f32, y1: f32) {
            let mut n = 0usize;
            for i in 0..self.span_count as usize {
                let s = self.spans[i];
                if s.lo < y1 && s.hi > y0 {
                    continue;
                }
                self.spans[n] = s;
                n += 1;
            }
            for slot in &mut self.spans[n..] {
                *slot = OracleWallSpan::default();
            }
            self.span_count = n as u8;
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct OracleDoorCut {
        pub x_wide: bool,
        pub leaf: [f32; 2],
        pub thin: [f32; 2],
        pub y: [f32; 2],
    }

    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct OracleGrid {
        pub cells: BTreeMap<(i32, i32), OracleCell>,
        pub door_cuts: Vec<OracleDoorCut>,
    }

    #[inline]
    pub fn cell_index(v: f32) -> i32 {
        (v / ORACLE_CELL_M).floor() as i32
    }

    pub fn accept_support(support: &mut f32, top: f32, feet_y: f32) {
        if top <= feet_y + ORACLE_STEP_M + 0.02 && top >= feet_y - ORACLE_STEP_DOWN_M && top > *support {
            *support = top;
        }
    }

    fn bary_y(x: f32, z: f32, a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> Option<f32> {
        let v0x = b[0] - a[0];
        let v0z = b[2] - a[2];
        let v1x = c[0] - a[0];
        let v1z = c[2] - a[2];
        let v2x = x - a[0];
        let v2z = z - a[2];
        let den = v0x * v1z - v1x * v0z;
        if den.abs() < 1e-8 {
            return None;
        }
        let v = (v2x * v1z - v1x * v2z) / den;
        let w = (v0x * v2z - v2x * v0z) / den;
        let u = 1.0 - v - w;
        if u >= -0.02 && v >= -0.02 && w >= -0.02 {
            Some(a[1] * u + b[1] * v + c[1] * w)
        } else {
            None
        }
    }

    impl OracleGrid {
        pub fn stamp_floor(&mut self, x: f32, z: f32, y: f32) {
            let cell = self.cells.entry((cell_index(x), cell_index(z))).or_default();
            if !cell.has_floor || y > cell.floor_y {
                cell.floor_y = y;
                cell.has_floor = true;
            }
        }

        pub fn stamp_wall(&mut self, x: f32, z: f32, lo: f32, hi: f32) {
            if !(lo.is_finite() && hi.is_finite()) || hi < lo {
                return;
            }
            self.cells
                .entry((cell_index(x), cell_index(z)))
                .or_default()
                .add_wall(lo, hi);
        }

        pub fn stamp_floor_rect(&mut self, min_x: f32, max_x: f32, min_z: f32, max_z: f32, y: f32) {
            let (min_x, max_x) = (min_x.min(max_x), min_x.max(max_x));
            let (min_z, max_z) = (min_z.min(max_z), min_z.max(max_z));
            let mut x = min_x;
            while x <= max_x {
                let mut z = min_z;
                while z <= max_z {
                    self.stamp_floor(x, z, y);
                    z += ORACLE_CELL_M * 0.5;
                }
                x += ORACLE_CELL_M * 0.5;
            }
        }

        pub fn stamp_wall_box(&mut self, min: [f32; 3], max: [f32; 3]) {
            let mut x = min[0];
            while x <= max[0] {
                let mut z = min[2];
                while z <= max[2] {
                    self.stamp_wall(x, z, min[1], max[1]);
                    z += ORACLE_CELL_M * 0.5;
                }
                x += ORACLE_CELL_M * 0.5;
            }
        }

        pub fn stamp_triangle(
            &mut self,
            a: [f32; 3],
            b: [f32; 3],
            c: [f32; 3],
            sim_floor: Option<&dyn Fn(f32, f32, f32) -> f32>,
        ) {
            let ux = b[0] - a[0];
            let uy = b[1] - a[1];
            let uz = b[2] - a[2];
            let vx = c[0] - a[0];
            let vy = c[1] - a[1];
            let vz = c[2] - a[2];
            let nx = uy * vz - uz * vy;
            let ny = uz * vx - ux * vz;
            let nz = ux * vy - uy * vx;
            let len = math::sqrt(nx * nx + ny * ny + nz * nz);
            if len < 1e-8 {
                return;
            }
            let ny = ny / len;
            let lo = a[1].min(b[1]).min(c[1]);
            let hi = a[1].max(b[1]).max(c[1]);
            if ny >= 0.55 {
                let cx = (a[0] + b[0] + c[0]) / 3.0;
                let cz = (a[2] + b[2] + c[2]) / 3.0;
                let cy = (a[1] + b[1] + c[1]) / 3.0;
                if let Some(sample) = sim_floor {
                    if (cy - sample(cx, cz, cy)).abs() <= ORACLE_FLOOR_MATCH_M {
                        return;
                    }
                }
                let min_x = a[0].min(b[0]).min(c[0]);
                let max_x = a[0].max(b[0]).max(c[0]);
                let min_z = a[2].min(b[2]).min(c[2]);
                let max_z = a[2].max(b[2]).max(c[2]);
                if max_x - min_x > 96.0 || max_z - min_z > 96.0 {
                    return;
                }
                let mut x = min_x;
                while x <= max_x + ORACLE_CELL_M * 0.25 {
                    let mut z = min_z;
                    while z <= max_z + ORACLE_CELL_M * 0.25 {
                        if let Some(y) = bary_y(x, z, a, b, c) {
                            self.stamp_floor(x, z, y);
                        }
                        z += ORACLE_CELL_M * 0.5;
                    }
                    x += ORACLE_CELL_M * 0.5;
                }
                return;
            }
            if ny.abs() < 0.45 && hi - lo >= 0.05 {
                let pts = [a, b, c];
                for i in 0..3 {
                    let p = pts[i];
                    let q = pts[(i + 1) % 3];
                    let dx = q[0] - p[0];
                    let dz = q[2] - p[2];
                    let len = math::sqrt(dx * dx + dz * dz).max(ORACLE_CELL_M * 0.5);
                    let steps = (len / (ORACLE_CELL_M * 0.5)).ceil().max(1.0);
                    let n = steps as i32;
                    for s in 0..=n {
                        let t = s as f32 / n as f32;
                        self.stamp_wall(p[0] + dx * t, p[2] + dz * t, lo, hi);
                    }
                }
            }
        }

        pub fn clear_door_mouth(&mut self, min: [f32; 3], max: [f32; 3]) {
            let dx = max[0] - min[0];
            let dz = max[2] - min[2];
            let wide_margin = ORACLE_RADIUS_M + ORACLE_SKIN_M;
            if dx.max(dz) < 2.0 * wide_margin + 0.10 {
                return;
            }
            let depth = ORACLE_RADIUS_M + ORACLE_SKIN_M + 0.76;
            let mut cut = OracleDoorCut {
                x_wide: dx > dz,
                leaf: if dx > dz {
                    [min[0], max[0]]
                } else {
                    [min[2], max[2]]
                },
                thin: if dx > dz {
                    [min[2] - depth, max[2] + depth]
                } else {
                    [min[0] - depth, max[0] + depth]
                },
                y: [min[1] - 0.25, max[1] + 0.25],
            };
            let mut kept = Vec::with_capacity(self.door_cuts.len());
            for other in std::mem::take(&mut self.door_cuts) {
                let leaf_overlap = cut.leaf[0] < other.leaf[1] + 0.10 && other.leaf[0] < cut.leaf[1] + 0.10;
                let thin_overlap = cut.thin[0] < other.thin[1] && other.thin[0] < cut.thin[1];
                if other.x_wide == cut.x_wide && leaf_overlap && thin_overlap {
                    cut.leaf[0] = cut.leaf[0].min(other.leaf[0]);
                    cut.leaf[1] = cut.leaf[1].max(other.leaf[1]);
                    cut.thin[0] = cut.thin[0].min(other.thin[0]);
                    cut.thin[1] = cut.thin[1].max(other.thin[1]);
                    cut.y[0] = cut.y[0].min(other.y[0]);
                    cut.y[1] = cut.y[1].max(other.y[1]);
                } else {
                    kept.push(other);
                }
            }
            kept.push(cut);
            self.door_cuts = kept;
            let (min_x, max_x, min_z, max_z) = if cut.x_wide {
                (cut.leaf[0], cut.leaf[1], cut.thin[0], cut.thin[1])
            } else {
                (cut.thin[0], cut.thin[1], cut.leaf[0], cut.leaf[1])
            };
            let ix0 = cell_index(min_x);
            let ix1 = cell_index(max_x);
            let iz0 = cell_index(min_z);
            let iz1 = cell_index(max_z);
            for iz in iz0..=iz1 {
                for ix in ix0..=ix1 {
                    let cmin_x = ix as f32 * ORACLE_CELL_M;
                    let cmin_z = iz as f32 * ORACLE_CELL_M;
                    let overlap_x = (cmin_x + ORACLE_CELL_M).min(max_x) - cmin_x.max(min_x);
                    let overlap_z = (cmin_z + ORACLE_CELL_M).min(max_z) - cmin_z.max(min_z);
                    if overlap_x < 0.05 || overlap_z < 0.05 {
                        continue;
                    }
                    let Some(cell) = self.cells.get_mut(&(ix, iz)) else {
                        continue;
                    };
                    cell.clear_walls_overlapping(cut.y[0], cut.y[1]);
                }
            }
        }

        pub fn slide(&self, x: f32, z: f32, feet_y: f32, radius: f32) -> [f32; 2] {
            let mut x = x;
            let mut z = z;
            let reach = radius + ORACLE_SKIN_M;
            for _ in 0..4 {
                let hits = self.blocking(x, z, reach, feet_y);
                if hits.is_empty() {
                    break;
                }
                let mut moved = false;
                for (ix, iz) in hits {
                    let min_x = ix as f32 * ORACLE_CELL_M;
                    let max_x = min_x + ORACLE_CELL_M;
                    let min_z = iz as f32 * ORACLE_CELL_M;
                    let max_z = min_z + ORACLE_CELL_M;
                    let (nx, nz, hit) = push_circle_out(x, z, min_x, max_x, min_z, max_z, reach);
                    if hit {
                        x = nx;
                        z = nz;
                        moved = true;
                    }
                }
                if !moved {
                    break;
                }
            }
            [x, z]
        }

        fn blocking(&self, x: f32, z: f32, radius: f32, feet_y: f32) -> Vec<(i32, i32)> {
            let min_i = cell_index(x - radius);
            let max_i = cell_index(x + radius);
            let min_k = cell_index(z - radius);
            let max_k = cell_index(z + radius);
            let mut out = Vec::new();
            for iz in min_k..=max_k {
                for ix in min_i..=max_i {
                    let Some(cell) = self.cells.get(&(ix, iz)) else {
                        continue;
                    };
                    if wall_blocks(cell, feet_y) {
                        out.push((ix, iz));
                    }
                }
            }
            out
        }

        pub fn support(&self, x: f32, z: f32, prev_y: f32, radius: f32) -> Option<f32> {
            let min_i = cell_index(x - radius);
            let max_i = cell_index(x + radius);
            let min_k = cell_index(z - radius);
            let max_k = cell_index(z + radius);
            let mut best: Option<f32> = None;
            for iz in min_k..=max_k {
                for ix in min_i..=max_i {
                    let Some(cell) = self.cells.get(&(ix, iz)) else {
                        continue;
                    };
                    if cell.has_floor {
                        consider_support(&mut best, cell.floor_y, prev_y);
                    }
                    for span in cell.spans() {
                        if span.hi - span.lo <= ORACLE_STEP_M + 0.05 {
                            consider_support(&mut best, span.hi, prev_y);
                        }
                    }
                }
            }
            best
        }
    }

    fn wall_blocks(cell: &OracleCell, feet_y: f32) -> bool {
        cell.spans().iter().any(|span| span_blocks(*span, feet_y))
    }

    fn span_blocks(span: OracleWallSpan, feet_y: f32) -> bool {
        if span.hi <= feet_y + ORACLE_STEP_M {
            return false;
        }
        if span.hi - span.lo < ORACLE_LIP_THICK_M && span.hi <= feet_y + ORACLE_STEP_M + ORACLE_LIP_REACH_M {
            return false;
        }
        if span.lo >= feet_y + ORACLE_HEIGHT_M {
            return false;
        }
        if span.hi <= feet_y {
            return false;
        }
        true
    }

    fn consider_support(best: &mut Option<f32>, top: f32, prev_y: f32) {
        if top <= prev_y + ORACLE_STEP_M + 0.02 {
            *best = Some(best.map(|had| had.max(top)).unwrap_or(top));
        }
    }

    pub fn push_circle_out(
        x: f32,
        z: f32,
        min_x: f32,
        max_x: f32,
        min_z: f32,
        max_z: f32,
        radius: f32,
    ) -> (f32, f32, bool) {
        let cx = x.clamp(min_x, max_x);
        let cz = z.clamp(min_z, max_z);
        let dx = x - cx;
        let dz = z - cz;
        let d2 = dx * dx + dz * dz;
        if d2 >= radius * radius {
            return (x, z, false);
        }
        if d2 > 1e-8 {
            let d = math::sqrt(d2);
            let push = radius - d;
            return (x + dx / d * push, z + dz / d * push, true);
        }
        let left = x - min_x;
        let right = max_x - x;
        let down = z - min_z;
        let up = max_z - z;
        let m = left.min(right).min(down).min(up);
        if m == left {
            (min_x - radius, z, true)
        } else if m == right {
            (max_x + radius, z, true)
        } else if m == down {
            (x, min_z - radius, true)
        } else {
            (x, max_z + radius, true)
        }
    }

    pub fn world_to_local(x: f32, z: f32, center: [f32; 3], yaw: f32) -> [f32; 2] {
        let dx = x - center[0];
        let dz = z - center[2];
        let s = math::sin(yaw);
        let c = math::cos(yaw);
        [dx * c - dz * s, dx * s + dz * c]
    }

    pub fn local_to_world(local_x: f32, local_z: f32, center: [f32; 3], yaw: f32) -> [f32; 2] {
        let s = math::sin(yaw);
        let c = math::cos(yaw);
        [
            center[0] + local_x * c + local_z * s,
            center[2] - local_x * s + local_z * c,
        ]
    }

    pub fn push_out_of_wall_ring(
        feet_xz: [f32; 2],
        center_xz: [f32; 2],
        yaw: f32,
        door: [f32; 2],
        wall: f32,
        radius: f32,
    ) -> [f32; 2] {
        let dx = feet_xz[0] - center_xz[0];
        let dz = feet_xz[1] - center_xz[1];
        let s = math::sin(yaw);
        let c = math::cos(yaw);
        let mut local_x = dx * c - dz * s;
        let mut local_z = dx * s + dz * c;
        let dist = math::sqrt(local_x * local_x + local_z * local_z);
        let door_r = math::sqrt(door[0] * door[0] + door[1] * door[1]).max(0.5);
        let outer = door_r + wall * 0.5;
        let inner = (door_r - wall * 0.5).max(0.0);
        let blocked_inner = (inner - radius).max(0.0);
        let blocked_outer = outer + radius + ORACLE_SKIN_M;
        if dist >= blocked_outer || dist <= blocked_inner {
            return feet_xz;
        }
        let door_len = math::sqrt(door[0] * door[0] + door[1] * door[1]).max(0.001);
        let dir_x = door[0] / door_len;
        let dir_z = door[1] / door_len;
        let along = local_x * dir_x + local_z * dir_z;
        let across = (local_x * dir_z - local_z * dir_x).abs();
        let half = ORACLE_DOOR_WIDTH_M * 0.5 + radius;
        if across <= half && along >= inner - 1.5 && along <= outer + 2.0 {
            return feet_xz;
        }
        let target = if dist - blocked_inner <= blocked_outer - dist {
            blocked_inner
        } else {
            blocked_outer
        };
        if dist < 1e-4 {
            local_x = target;
            local_z = 0.0;
        } else {
            let scale = target / dist;
            local_x *= scale;
            local_z *= scale;
        }
        [
            center_xz[0] + local_x * c + local_z * s,
            center_xz[1] - local_x * s + local_z * c,
        ]
    }

    pub fn push_out_of_hull_box(
        feet_xz: [f32; 2],
        center: [f32; 3],
        yaw: f32,
        half: [f32; 2],
        radius: f32,
    ) -> [f32; 2] {
        let local = world_to_local(feet_xz[0], feet_xz[1], center, yaw);
        let clamped = [
            local[0].clamp(-half[0], half[0]),
            local[1].clamp(-half[1], half[1]),
        ];
        let (dx, dz) = (local[0] - clamped[0], local[1] - clamped[1]);
        let reach = radius + ORACLE_SKIN_M;
        let out = if dx != 0.0 || dz != 0.0 {
            let dist = math::sqrt(dx * dx + dz * dz);
            if dist >= radius {
                return feet_xz;
            }
            let scale = reach / dist.max(1e-6);
            [clamped[0] + dx * scale, clamped[1] + dz * scale]
        } else {
            let to_x = half[0] - local[0].abs();
            let to_z = half[1] - local[1].abs();
            if to_x <= to_z {
                [
                    (half[0] + reach).copysign(if local[0] == 0.0 { 1.0 } else { local[0] }),
                    local[1],
                ]
            } else {
                [
                    local[0],
                    (half[1] + reach).copysign(if local[1] == 0.0 { 1.0 } else { local[1] }),
                ]
            }
        };
        local_to_world(out[0], out[1], center, yaw)
    }

    fn box_blocks(box_: &OracleBlocker, feet_y: f32) -> bool {
        if box_.force_block {
            return box_.max[1] > feet_y - 0.05 && box_.min[1] < feet_y + ORACLE_HEIGHT_M;
        }
        box_.max[1] > feet_y + ORACLE_STEP_M && box_.min[1] < feet_y + ORACLE_HEIGHT_M
    }

    fn box_hits(x: f32, z: f32, feet_y: f32, boxes: &[OracleBlocker], radius: f32) -> bool {
        let grow = radius + ORACLE_SKIN_M;
        boxes.iter().any(|box_| {
            box_blocks(box_, feet_y)
                && x >= box_.min[0] - grow
                && x <= box_.max[0] + grow
                && z >= box_.min[2] - grow
                && z <= box_.max[2] + grow
        })
    }

    pub fn slide_move(
        grid: &OracleGrid,
        boxes: &[OracleBlocker],
        from_x: f32,
        from_z: f32,
        to_x: f32,
        to_z: f32,
        feet_y: f32,
        radius: f32,
    ) -> [f32; 2] {
        let blocked = |x: f32, z: f32| {
            !grid.blocking(x, z, radius + ORACLE_SKIN_M, feet_y).is_empty()
                || box_hits(x, z, feet_y, boxes, radius)
        };
        let dx = to_x - from_x;
        let dz = to_z - from_z;
        let len = math::sqrt(dx * dx + dz * dz);
        let steps = ((len / 0.2).ceil() as i32).max(1);
        let (mut x, mut z) = if len < 1e-5 {
            (to_x, to_z)
        } else {
            let mut blocked_from = None;
            for step in 1..=steps {
                let t = step as f32 / steps as f32;
                if blocked(from_x + dx * t, from_z + dz * t) {
                    blocked_from = Some((step - 1) as f32 / steps as f32);
                    break;
                }
            }
            if let Some(prev) = blocked_from {
                let mut lo = prev;
                let mut hi = (prev + 1.0 / steps as f32).min(1.0);
                for _ in 0..8 {
                    let mid = (lo + hi) * 0.5;
                    if blocked(from_x + dx * mid, from_z + dz * mid) {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                (from_x + dx * lo, from_z + dz * lo)
            } else {
                (to_x, to_z)
            }
        };
        if blocked(x, z) {
            let slid = grid.slide(x, z, feet_y, radius);
            x = slid[0];
            z = slid[1];
            let grow = radius + ORACLE_SKIN_M;
            for _ in 0..4 {
                let mut moved = false;
                for box_ in boxes {
                    if !box_blocks(box_, feet_y) {
                        continue;
                    }
                    let (nx, nz, hit) = push_circle_out(
                        x,
                        z,
                        box_.min[0] - grow,
                        box_.max[0] + grow,
                        box_.min[2] - grow,
                        box_.max[2] + grow,
                        1e-3,
                    );
                    if hit {
                        x = nx;
                        z = nz;
                        moved = true;
                    }
                }
                if !moved {
                    break;
                }
            }
        }
        [x, z]
    }

    fn box_support(boxes: &[OracleBlocker], x: f32, z: f32, prev_y: f32, radius: f32) -> Option<f32> {
        let mut best: Option<f32> = None;
        let grow = radius;
        for box_ in boxes {
            if box_.force_block {
                continue;
            }
            if x < box_.min[0] - grow
                || x > box_.max[0] + grow
                || z < box_.min[2] - grow
                || z > box_.max[2] + grow
            {
                continue;
            }
            consider_support(&mut best, box_.max[1], prev_y);
        }
        best
    }

    pub fn resolve_feet(
        feet: [f32; 3],
        delta_xz: [f32; 2],
        floor: impl Fn(f32, f32) -> f32,
        grid: &OracleGrid,
        boxes: &[OracleBlocker],
        stick: bool,
    ) -> [f32; 3] {
        let prev_y = feet[1];
        let radius = ORACLE_RADIUS_M;
        let slid = slide_move(
            grid,
            boxes,
            feet[0],
            feet[2],
            feet[0] + delta_xz[0],
            feet[2] + delta_xz[1],
            prev_y,
            radius,
        );
        let x = slid[0];
        let z = slid[1];
        let ground = floor(x, z);
        if !stick {
            return [x, prev_y, z];
        }
        let mut support = ground;
        if let Some(top) = grid.support(x, z, prev_y, radius) {
            if top >= support - ORACLE_STEP_DOWN_M {
                support = support.max(top);
            }
        }
        if let Some(top) = box_support(boxes, x, z, prev_y, radius) {
            support = support.max(top);
        }
        if support < prev_y - ORACLE_STEP_DOWN_M {
            support = prev_y;
        }
        if support > prev_y + ORACLE_STEP_M {
            support = prev_y;
        }
        if ground > prev_y && ground <= prev_y + ORACLE_STEP_M {
            support = support.max(ground);
        }
        let y = if (prev_y - support).abs() <= ORACLE_STEP_M.max(ORACLE_STEP_DOWN_M) || support >= prev_y {
            support
        } else {
            prev_y
        };
        [x, y, z]
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct OracleSphere {
        pub x: f32,
        pub y: f32,
        pub z: f32,
        pub r: f32,
    }

    impl OracleSphere {
        pub fn top(&self) -> f32 {
            self.y + self.r
        }
    }

    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct OracleRocks {
        pub spheres: Vec<OracleSphere>,
        buckets: BTreeMap<(i32, i32), Vec<u32>>,
    }

    fn bucket_index(v: f32) -> i32 {
        (v / ORACLE_BUCKET_M).floor() as i32
    }

    fn order_key(s: &OracleSphere) -> [u32; 4] {
        let key = |v: f32| {
            let bits = v.to_bits();
            if bits >> 31 == 1 {
                !bits
            } else {
                bits | 0x8000_0000
            }
        };
        [key(s.x), key(s.z), key(s.y), key(s.r)]
    }

    impl OracleRocks {
        pub fn from_spheres(mut spheres: Vec<OracleSphere>) -> Self {
            spheres.retain(|s| {
                s.x.is_finite() && s.y.is_finite() && s.z.is_finite() && s.r.is_finite() && s.r > 0.0
            });
            spheres.sort_by_key(order_key);
            spheres.dedup();
            let mut buckets: BTreeMap<(i32, i32), Vec<u32>> = BTreeMap::new();
            for (index, s) in spheres.iter().enumerate() {
                let reach = s.r + ORACLE_BUCKET_MARGIN_M;
                for bz in bucket_index(s.z - reach)..=bucket_index(s.z + reach) {
                    for bx in bucket_index(s.x - reach)..=bucket_index(s.x + reach) {
                        buckets.entry((bx, bz)).or_default().push(index as u32);
                    }
                }
            }
            Self { spheres, buckets }
        }

        pub fn blocks(sphere: &OracleSphere, feet_y: f32) -> bool {
            sphere.top() > feet_y + ORACLE_STEP_M && sphere.y - sphere.r < feet_y + ORACLE_HEIGHT_M
        }

        pub fn push_out(&self, x: f32, z: f32, feet_y: f32, radius: f32) -> [f32; 2] {
            if self.spheres.is_empty() {
                return [x, z];
            }
            let (x0, z0) = (x, z);
            let mut x = x;
            let mut z = z;
            let reach = radius + ORACLE_SKIN_M;
            for _ in 0..3 {
                let mut moved = false;
                let (bx, bz) = (bucket_index(x), bucket_index(z));
                let Some(list) = self.buckets.get(&(bx, bz)) else {
                    break;
                };
                for index in list {
                    let s = &self.spheres[*index as usize];
                    if !Self::blocks(s, feet_y) {
                        continue;
                    }
                    let dx = x - s.x;
                    let dz = z - s.z;
                    let want = s.r + reach;
                    let d2 = dx * dx + dz * dz;
                    if d2 >= want * want {
                        continue;
                    }
                    let d = math::sqrt(d2);
                    let (nx, nz) = if d > 1e-4 { (dx / d, dz / d) } else { (1.0, 0.0) };
                    let push = (want - d).min(ORACLE_MAX_PUSH_M);
                    x += nx * push;
                    z += nz * push;
                    moved = true;
                }
                if !moved {
                    break;
                }
            }
            let (mx, mz) = (x - x0, z - z0);
            let moved_m = math::sqrt(mx * mx + mz * mz);
            if moved_m > ORACLE_MAX_PUSH_M {
                let k = ORACLE_MAX_PUSH_M / moved_m;
                return [x0 + mx * k, z0 + mz * k];
            }
            [x, z]
        }
    }

    pub struct OracleBuilding<'a> {
        pub center: [f32; 3],
        pub yaw: f32,
        pub grid: Option<&'a OracleGrid>,
        pub door_local: [f32; 2],
    }

    pub struct OracleHullBox {
        pub center: [f32; 3],
        pub yaw: f32,
        pub half: [f32; 2],
        pub band: [f32; 2],
    }

    pub fn bodies_on_different_floors(
        a_underground: bool,
        a_band: [f32; 2],
        b_underground: bool,
        b_band: [f32; 2],
    ) -> bool {
        (a_underground || b_underground) && (a_band[1] < b_band[0] || b_band[1] < a_band[0])
    }

    pub fn collide_on_foot(
        pos: &mut [f32; 3],
        vel: &mut [f32; 3],
        airborne: bool,
        pilot_under: bool,
        world_grid: &OracleGrid,
        buildings: &[OracleBuilding<'_>],
        hull_boxes: &[OracleHullBox],
        loose_boxes: &[OracleBlocker],
        fixed_boxes: &[OracleBlocker],
        rocks: &OracleRocks,
    ) {
        let radius = ORACLE_RADIUS_M;
        let (old_x, old_z, feet_y) = (pos[0], pos[2], pos[1]);
        let pilot_band = [
            feet_y - ORACLE_BODY_BAND_BELOW_M,
            feet_y + ORACLE_BODY_BAND_ABOVE_M,
        ];
        let mut x = old_x;
        let mut z = old_z;
        for b in buildings {
            let building_band = [
                b.center[1] - ORACLE_BODY_BAND_BELOW_M,
                b.center[1] + ORACLE_BUILDING_BAND_ABOVE_M,
            ];
            if bodies_on_different_floors(pilot_under, pilot_band, false, building_band) {
                continue;
            }
            if let Some(grid) = b.grid.filter(|g| !g.cells.is_empty()) {
                let local = world_to_local(x, z, b.center, b.yaw);
                let slid = grid.slide(local[0], local[1], feet_y - b.center[1], radius);
                let world = local_to_world(slid[0], slid[1], b.center, b.yaw);
                x = world[0];
                z = world[1];
            } else {
                let next = push_out_of_wall_ring(
                    [x, z],
                    [b.center[0], b.center[2]],
                    b.yaw,
                    b.door_local,
                    ORACLE_BUILDING_WALL_M,
                    radius,
                );
                x = next[0];
                z = next[1];
            }
        }
        for h in hull_boxes {
            if bodies_on_different_floors(pilot_under, pilot_band, false, h.band) {
                continue;
            }
            if airborne && (feet_y - h.center[1]).abs() > ORACLE_AIRBORNE_CLEAR_STATIC_M {
                continue;
            }
            let next = push_out_of_hull_box([x, z], h.center, h.yaw, h.half, radius);
            x = next[0];
            z = next[1];
        }
        let mut boxes: Vec<OracleBlocker> = Vec::with_capacity(loose_boxes.len() + fixed_boxes.len());
        boxes.extend_from_slice(loose_boxes);
        boxes.extend_from_slice(fixed_boxes);
        let slid = slide_move(world_grid, &boxes, x, z, x, z, feet_y, radius);
        x = slid[0];
        z = slid[1];
        let pushed = rocks.push_out(x, z, feet_y, radius);
        x = pushed[0];
        z = pushed[1];
        let moved = (x - old_x).abs() + (z - old_z).abs() > 1e-3;
        pos[0] = x;
        pos[2] = z;
        if moved {
            let cx = x - old_x;
            let cz = z - old_z;
            let c2 = cx * cx + cz * cz;
            if c2 > 1e-8 {
                let inv = 1.0 / math::sqrt(c2);
                let nx = cx * inv;
                let nz = cz * inv;
                let into = -(vel[0] * nx + vel[2] * nz);
                if into > 0.0 {
                    vel[0] += nx * into;
                    vel[2] += nz * into;
                }
            }
        }
    }

    pub fn foot_floor_y(
        world_grid: &OracleGrid,
        support_top: Option<f32>,
        buildings: &[OracleBuilding<'_>],
        loose_boxes: &[OracleBlocker],
        fixed_boxes: &[OracleBlocker],
        x: f32,
        z: f32,
        feet_y: f32,
        base: f32,
    ) -> f32 {
        let radius = ORACLE_RADIUS_M;
        let mut support = base;
        if let Some(top) = world_grid.support(x, z, feet_y, radius) {
            accept_support(&mut support, top, feet_y);
        }
        if let Some(top) = support_top {
            if top <= feet_y + ORACLE_STEP_M + 0.02 && top > support {
                support = top;
            }
        }
        for b in buildings {
            let Some(grid) = b.grid else {
                continue;
            };
            let local = world_to_local(x, z, b.center, b.yaw);
            if let Some(top) = grid.support(local[0], local[1], feet_y - b.center[1], radius) {
                accept_support(&mut support, top + b.center[1], feet_y);
            }
        }
        for box_ in loose_boxes {
            if box_.force_block {
                continue;
            }
            if x < box_.min[0] - radius
                || x > box_.max[0] + radius
                || z < box_.min[2] - radius
                || z > box_.max[2] + radius
            {
                continue;
            }
            accept_support(&mut support, box_.max[1], feet_y);
        }
        for box_ in fixed_boxes {
            if x < box_.min[0] - radius
                || x > box_.max[0] + radius
                || z < box_.min[2] - radius
                || z > box_.max[2] + radius
            {
                continue;
            }
            accept_support(&mut support, box_.max[1], feet_y);
        }
        support
    }

    #[derive(Clone, Copy)]
    pub struct OracleOccupant {
        pub id: u64,
        pub pos: [f32; 3],
        pub radius: f32,
    }

    fn hull_local_to_world(local: [f32; 3], hull_pos: [f32; 3], yaw: f32) -> [f32; 3] {
        let s = math::sin(yaw);
        let c = math::cos(yaw);
        [
            hull_pos[0] + local[0] * c + local[2] * s,
            hull_pos[1] + local[1],
            hull_pos[2] - local[0] * s + local[2] * c,
        ]
    }

    fn distance_sq_xz(a: [f32; 3], b: [f32; 3]) -> f32 {
        let dx = a[0] - b[0];
        let dz = a[2] - b[2];
        dx * dx + dz * dz
    }

    fn gallery_floor_under(
        terrain: Option<&TerrainSampler>,
        tunnels: &TunnelsState<()>,
        pos: [f32; 3],
    ) -> Option<f32> {
        let floor = tunnels.move_floor(terrain, pos[0], pos[2], pos[1]);
        (floor.surface == FloorSurface::TunnelFloor && pos[1] - floor.point[1] < 8.0)
            .then_some(floor.point[1])
    }

    fn on_same_gallery_floor(tunnels: &TunnelsState<()>, gallery: Option<f32>, at: [f32; 3]) -> bool {
        let Some(gallery) = gallery else {
            return true;
        };
        let Some(mesh) = tunnels.mesh.as_ref().filter(|_| tunnels.enabled) else {
            return true;
        };
        let pad = ORACLE_RADIUS_M + 0.3;
        [[0.0, 0.0], [pad, 0.0], [-pad, 0.0], [0.0, pad], [0.0, -pad]]
            .iter()
            .all(|[dx, dz]| {
                mesh.floors_at(at[0] + dx, at[2] + dz)
                    .iter()
                    .any(|f| (f.point[1] - gallery).abs() < 2.0)
            })
    }

    fn free_spot_point_clear(exclude_id: u64, at: [f32; 3], occupants: &[OracleOccupant]) -> bool {
        !occupants
            .iter()
            .any(|e| e.id != exclude_id && math::sqrt(distance_sq_xz(at, e.pos)) < e.radius + ORACLE_RADIUS_M)
    }

    pub fn free_spot_ground_point(
        exclude_id: u64,
        hull_r: f32,
        hull_pos: [f32; 3],
        hull_yaw: f32,
        occupants: &[OracleOccupant],
        terrain: Option<&TerrainSampler>,
        tunnels: &TunnelsState<()>,
    ) -> [f32; 3] {
        let out = hull_r + ORACLE_RADIUS_M + ORACLE_HOP_OUT_CLEARANCE_M;
        const D: f32 = std::f32::consts::FRAC_1_SQRT_2;
        let first = [[-1.0, 0.0], [1.0, 0.0], [0.0, -1.0]];
        let wide = [
            [-1.0, 0.0],
            [1.0, 0.0],
            [-D, -D],
            [D, -D],
            [0.0, -1.0],
            [-D, D],
            [D, D],
            [0.0, 1.0],
        ];
        let rings = first.iter().map(|d| (*d, 0.0)).chain(
            [4.0_f32, 8.0]
                .into_iter()
                .flat_map(|extra| wide.iter().map(move |d| (*d, extra))),
        );
        let gallery = gallery_floor_under(terrain, tunnels, hull_pos);
        for ([x, z], extra) in rings {
            let r = out + extra;
            let at = hull_local_to_world([x * r, 0.0, z * r], hull_pos, hull_yaw);
            if free_spot_point_clear(exclude_id, at, occupants) && on_same_gallery_floor(tunnels, gallery, at)
            {
                return at;
            }
        }
        if gallery.is_some() {
            return hull_pos;
        }
        hull_local_to_world([-(out + 12.0), 0.0, 0.0], hull_pos, hull_yaw)
    }
}

// ---------------------------------------------------------------------------------------------
// Seeded synthetic scene generator.
// ---------------------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let u = (self.next() >> 40) as f32 / (1u64 << 24) as f32;
        lo + (hi - lo) * u
    }

    fn chance(&mut self, pct: u64) -> bool {
        self.next() % 100 < pct
    }
}

struct BenchSupport(Option<(f32, f32, f32)>);

impl SupportShapes for BenchSupport {
    fn top_at(&self, x: f32, z: f32) -> Option<(u32, f32)> {
        let (cx, cz, top) = self.0?;
        ((x - cx).abs() <= 4.0 && (z - cz).abs() <= 4.0).then_some((0, top))
    }
}

fn bits2(v: [f32; 2]) -> [u32; 2] {
    [v[0].to_bits(), v[1].to_bits()]
}

fn bits3(v: [f32; 3]) -> [u32; 3] {
    [v[0].to_bits(), v[1].to_bits(), v[2].to_bits()]
}

// ---------------------------------------------------------------------------------------------
// C12: 100,000 seeded steps bit-identical to the oracle.
// ---------------------------------------------------------------------------------------------

#[test]
fn grid_foot_matches_oracle() {
    let params = FootParams::compat_fixture();
    let ring_params = FreeSpotRingParams::compat_fixture();
    let mut stepper = GridFootStep::new();
    let mut rng = Rng::new(0xC12F_0075_7E90_0001);
    let mut checked = 0usize;

    let terrain = TerrainSampler::new(
        HeightGrid::square(4, vec![(8.0 / HEIGHT_METERS_PER_COUNT) as u16; 16]).expect("height grid"),
        80.0,
    );

    for scene_idx in 0..SCENES {
        // Build matched world support grid (oracle + CookedSupportGrid in identical stamp order:
        // triangles -> floor_rects -> wall_boxes -> door_mouths).
        let mut o_world = oracle::OracleGrid::default();
        let mut floor_rects = Vec::new();
        let mut wall_boxes = Vec::new();
        let mut door_mouths = Vec::new();
        let mut tris = Vec::new();

        // Floors at several heights (curbs, decks, tall platforms).
        for f in 0..4 {
            let x0 = rng.range(-18.0, 14.0);
            let z0 = rng.range(-18.0, 14.0);
            let w = rng.range(1.5, 5.0);
            let d = rng.range(1.5, 5.0);
            let y = match f {
                0 => rng.range(0.15, 0.50),
                1 => rng.range(0.60, 1.40),
                2 => rng.range(-0.45, -0.10),
                _ => rng.range(2.0, 4.0),
            };
            floor_rects.push([x0, x0 + w, z0, z0 + d, y]);
        }

        // Walls (multi-span seam + normal walls + thin lip).
        for w_idx in 0..5 {
            let x0 = rng.range(-16.0, 14.0);
            let z0 = rng.range(-16.0, 14.0);
            let dx = rng.range(0.4, 5.0);
            let dz = rng.range(0.3, 4.0);
            let (lo, hi) = match w_idx {
                0 => (-1.2, 0.0),  // low slab end
                1 => (9.0, 11.0),  // overhead roof facet
                2 => (0.35, 0.58), // thin lip
                _ => (0.0, rng.range(1.2, 3.2)),
            };
            let min = [x0, lo, z0];
            let max = [x0 + dx, hi, z0 + dz];
            wall_boxes.push((min, max));
        }

        // One wall with a carved door mouth (and optionally a nested panel).
        let wall_z = rng.range(-8.0, 8.0);
        let wall_min = [-5.0, 0.0, wall_z - 0.3];
        let wall_max = [5.0, 2.4, wall_z + 0.3];
        wall_boxes.push((wall_min, wall_max));
        let door_min = [-0.6, 0.0, wall_z - 0.1];
        let door_max = [0.6, 2.1, wall_z + 0.1];
        door_mouths.push((door_min, door_max));
        if scene_idx.is_multiple_of(2) {
            let inner_min = [-0.3, 0.0, wall_z - 1.25];
            let inner_max = [0.9, 2.1, wall_z - 1.05];
            door_mouths.push((inner_min, inner_max));
        }

        // One angled floor triangle and one steep wall triangle.
        let tri_floor = [[-3.0, 0.35, 6.0], [1.0, 0.55, 6.0], [-1.0, 0.45, 9.0]];
        let tri_wall = [[4.0, 0.0, -4.0], [4.0, 2.5, -4.0], [6.5, 0.0, -2.5]];
        tris.push(tri_floor);
        tris.push(tri_wall);

        for &[a, b, c] in &tris {
            o_world.stamp_triangle(a, b, c, None);
        }
        for &[min_x, max_x, min_z, max_z, y] in &floor_rects {
            o_world.stamp_floor_rect(min_x, max_x, min_z, max_z, y);
        }
        for &(min, max) in &wall_boxes {
            o_world.stamp_wall_box(min, max);
        }
        for &(min, max) in &door_mouths {
            o_world.clear_door_mouth(min, max);
        }

        let cooked_world = cook_support_grid(&SupportGridCookInput {
            cell_m: params.cell_m,
            floor_match_m: oracle::ORACLE_FLOOR_MATCH_M,
            capsule_radius_m: params.radius_m,
            skin_m: params.skin_m,
            triangles: &tris,
            floor_rects: &floor_rects,
            wall_boxes: &wall_boxes,
            door_mouths: &door_mouths,
            sim_floor: None,
        })
        .expect("cook support grid");

        // Verify the cooked support grid matches the oracle grid cell for cell and span for span.
        let r_grid = cooked_world.as_pilot_grid();
        assert_eq!(
            r_grid.cells.len(),
            o_world.cells.len(),
            "scene {scene_idx} cooked cell count mismatch"
        );
        for (&key, o_cell) in &o_world.cells {
            let r_cell = &r_grid.cells[&key];
            assert_eq!(
                r_cell.has_floor, o_cell.has_floor,
                "scene {scene_idx} cell {key:?}"
            );
            if o_cell.has_floor {
                assert_eq!(
                    r_cell.floor_y.to_bits(),
                    o_cell.floor_y.to_bits(),
                    "scene {scene_idx} cell {key:?} floor_y"
                );
            }
            assert_eq!(
                r_cell.spans().len(),
                o_cell.spans().len(),
                "scene {scene_idx} cell {key:?} span count"
            );
            for (rs, os) in r_cell.spans().iter().zip(o_cell.spans()) {
                assert_eq!(
                    rs.lo.to_bits(),
                    os.lo.to_bits(),
                    "scene {scene_idx} cell {key:?} span lo"
                );
                assert_eq!(
                    rs.hi.to_bits(),
                    os.hi.to_bits(),
                    "scene {scene_idx} cell {key:?} span hi"
                );
            }
        }
        assert_eq!(
            r_grid.door_cuts.len(),
            o_world.door_cuts.len(),
            "scene {scene_idx} door_cuts count"
        );

        // Building grids: one gridded building and one wall-ring building.
        let mut o_bldg_grid = oracle::OracleGrid::default();
        let mut r_bldg_grid = PilotGrid::default();
        o_bldg_grid.stamp_wall_box([-3.0, 0.0, -3.0], [3.0, 2.5, -2.4]);
        o_bldg_grid.stamp_floor_rect(-2.5, 2.5, -2.0, 2.0, 0.30);
        r_bldg_grid.stamp_wall_box_with([-3.0, 0.0, -3.0], [3.0, 2.5, -2.4], params.cell_m);
        r_bldg_grid.stamp_floor_rect_with(-2.5, 2.5, -2.0, 2.0, 0.30, params.cell_m);

        let b0_center = [
            rng.range(-12.0, 12.0),
            rng.range(-1.0, 1.5),
            rng.range(-12.0, 12.0),
        ];
        let b0_yaw = rng.range(-3.1, 3.1);
        let b1_center = [
            rng.range(-12.0, 12.0),
            rng.range(-1.0, 1.5),
            rng.range(-12.0, 12.0),
        ];
        let b1_yaw = rng.range(-3.1, 3.1);
        let b1_door = door_local(
            if scene_idx.is_multiple_of(2) {
                Some([4.0, -3.0])
            } else {
                None
            },
            &params.on_foot_params(),
        );

        let o_buildings = [
            oracle::OracleBuilding {
                center: b0_center,
                yaw: b0_yaw,
                grid: Some(&o_bldg_grid),
                door_local: [0.0, -oracle::ORACLE_BUILDING_RADIUS_M],
            },
            oracle::OracleBuilding {
                center: b1_center,
                yaw: b1_yaw,
                grid: None,
                door_local: b1_door,
            },
        ];
        let r_buildings = [
            BuildingCollider {
                center: b0_center,
                yaw: b0_yaw,
                grid: Some(&r_bldg_grid),
                door_local: [0.0, -params.building_radius_m],
                wall_thickness_m: None,
                layers: BodyLayers::ALL,
                age_ticks: u64::MAX,
            },
            BuildingCollider {
                center: b1_center,
                yaw: b1_yaw,
                grid: None,
                door_local: b1_door,
                wall_thickness_m: None,
                layers: BodyLayers::ALL,
                age_ticks: u64::MAX,
            },
        ];

        // Rotated hull boxes.
        let mut o_hulls = Vec::new();
        let mut r_hulls = Vec::new();
        for _ in 0..3 {
            let center = [
                rng.range(-14.0, 14.0),
                rng.range(-2.0, 3.0),
                rng.range(-14.0, 14.0),
            ];
            let yaw = rng.range(-3.1, 3.1);
            let half = [rng.range(1.2, 5.0), rng.range(1.8, 7.0)];
            let band = [
                center[1] - oracle::ORACLE_BODY_BAND_BELOW_M,
                center[1] + oracle::ORACLE_BODY_BAND_ABOVE_M,
            ];
            o_hulls.push(oracle::OracleHullBox {
                center,
                yaw,
                half,
                band,
            });
            r_hulls.push(HullBoxCollider {
                center,
                yaw,
                half_xz: half,
                band_y: band,
                underground: false,
                layers: BodyLayers::ALL,
                age_ticks: u64::MAX,
            });
        }

        // Loose and fixed blocker boxes.
        let mut o_loose = Vec::new();
        let mut r_loose = Vec::new();
        for i in 0..3 {
            let cx = rng.range(-14.0, 14.0);
            let cz = rng.range(-14.0, 14.0);
            let r = rng.range(0.4, 2.2);
            let h = if i == 0 { 0.22 } else { rng.range(0.8, 2.5) };
            let force = i == 2;
            o_loose.push(oracle::OracleBlocker {
                min: [cx - r, 0.0, cz - r],
                max: [cx + r, h, cz + r],
                force_block: force,
            });
            r_loose.push(Blocker {
                min: [cx - r, 0.0, cz - r],
                max: [cx + r, h, cz + r],
                force_block: force,
            });
        }
        let mut o_fixed = Vec::new();
        let mut r_fixed = Vec::new();
        for _ in 0..2 {
            let cx = rng.range(-14.0, 14.0);
            let cz = rng.range(-14.0, 14.0);
            let r = rng.range(0.6, 2.0);
            let h = rng.range(0.25, 1.5);
            o_fixed.push(oracle::OracleBlocker {
                min: [cx - r, 0.0, cz - r],
                max: [cx + r, h, cz + r],
                force_block: false,
            });
            r_fixed.push(Blocker {
                min: [cx - r, 0.0, cz - r],
                max: [cx + r, h, cz + r],
                force_block: false,
            });
        }
        let mut o_all_boxes = o_loose.clone();
        o_all_boxes.extend_from_slice(&o_fixed);
        let mut r_all_boxes = r_loose.clone();
        r_all_boxes.extend_from_slice(&r_fixed);

        // Rock spheres (including across 16 m bucket borders).
        let mut o_sphere_list = Vec::new();
        let mut r_sphere_list = Vec::new();
        for k in 0..10 {
            let x = if k == 0 { 16.0 } else { rng.range(-22.0, 22.0) };
            let y = rng.range(-0.3, 1.2);
            let z = rng.range(-22.0, 22.0);
            let r = rng.range(0.35, 2.0);
            o_sphere_list.push(oracle::OracleSphere { x, y, z, r });
            r_sphere_list.push(SphereCollider { x, y, z, r });
        }
        let o_rocks = oracle::OracleRocks::from_spheres(o_sphere_list);
        let r_rocks = SphereBuckets::from_params(r_sphere_list, &params);

        let support_prop = BenchSupport(Some((rng.range(-5.0, 5.0), rng.range(-5.0, 5.0), 0.42)));

        let tunnels = if scene_idx.is_multiple_of(2) {
            TunnelsState::<()>::with_mesh(true, synthetic_gallery(8.0, 14.0, -10.0, -4.0, false))
        } else {
            TunnelsState::<()>::default()
        };
        let gallery_floor =
            CompatGalleryFloor::new(Some(&terrain), &tunnels, FloorBandParams::compat_fixture());

        let mut world = GridFootWorld::grid_only(cooked_world.as_pilot_grid());
        world.support_shapes = Some(&support_prop);
        world.buildings = &r_buildings;
        world.hull_boxes = &r_hulls;
        world.loose_boxes = &r_loose;
        world.fixed_boxes = &r_fixed;
        world.spheres = Some(&r_rocks);

        for step_idx in 0..STEPS_PER_SCENE {
            let px = rng.range(-20.0, 20.0);
            let pz = rng.range(-20.0, 20.0);
            let py = rng.range(-2.0, 6.0);
            let vel = [rng.range(-8.0, 8.0), rng.range(-4.0, 4.0), rng.range(-8.0, 8.0)];
            let airborne = rng.chance(25);
            let underground = rng.chance(20);

            // 1. collide_on_foot through GridFootStep::step (delta_xz = 0, stick_floor = false).
            let mut o_pos = [px, py, pz];
            let mut o_vel = vel;
            oracle::collide_on_foot(
                &mut o_pos,
                &mut o_vel,
                airborne,
                underground,
                &o_world,
                &o_buildings,
                &o_hulls,
                &o_loose,
                &o_fixed,
                &o_rocks,
            );

            let mut state = GridFootState::at([px, py, pz]);
            state.velocity = vel;
            state.airborne = airborne;
            state.underground = underground;
            let _ = stepper.step(
                &params,
                &world,
                &mut state,
                &GridFootInput {
                    delta_xz: [0.0, 0.0],
                    stick_floor: false,
                    thrust: false,
                },
                1.0 / 60.0,
            );
            assert_eq!(
                bits3(state.position),
                bits3(o_pos),
                "scene {scene_idx} step {step_idx} collide_on_foot pos mismatch: got {:?} vs oracle {:?}",
                state.position,
                o_pos
            );
            assert_eq!(
                bits3(state.velocity),
                bits3(o_vel),
                "scene {scene_idx} step {step_idx} collide_on_foot vel mismatch: got {:?} vs oracle {:?}",
                state.velocity,
                o_vel
            );

            // 2. resolve_feet (sweep + floor stick) on world grid + boxes.
            let delta_xz = [rng.range(-1.5, 1.5), rng.range(-1.5, 1.5)];
            let stick = !airborne;
            let floor_fn = |x: f32, z: f32| x * 0.04 + z * 0.02;
            let o_feet =
                oracle::resolve_feet([px, py, pz], delta_xz, floor_fn, &o_world, &o_all_boxes, stick);
            let r_feet = GridFootStep::resolve_feet(
                &params,
                [px, py, pz],
                delta_xz,
                floor_fn,
                cooked_world.as_pilot_grid(),
                &r_all_boxes,
                stick,
            );
            assert_eq!(
                bits3(r_feet),
                bits3(o_feet),
                "scene {scene_idx} step {step_idx} resolve_feet mismatch: got {:?} vs oracle {:?}",
                r_feet,
                o_feet
            );

            // 3. pilot_floor_y / GridFootStep::floor_y.
            let base_y = rng.range(-1.0, 1.0);
            let o_fy = oracle::foot_floor_y(
                &o_world,
                support_prop.top_at(px, pz).map(|(_, top)| top),
                &o_buildings,
                &o_loose,
                &o_fixed,
                px,
                pz,
                py,
                base_y,
            );
            let r_fy = GridFootStep::floor_y(&params, &world, px, pz, py, base_y);
            assert_eq!(
                r_fy.to_bits(),
                o_fy.to_bits(),
                "scene {scene_idx} step {step_idx} floor_y mismatch: got {r_fy} vs oracle {o_fy}"
            );

            // 4. SphereBuckets push_out directly.
            let o_rock = o_rocks.push_out(px, pz, py, oracle::ORACLE_RADIUS_M);
            let r_rock = r_rocks.push_out(px, pz, py, &params);
            assert_eq!(
                bits2(r_rock),
                bits2(o_rock),
                "scene {scene_idx} step {step_idx} sphere_buckets mismatch: got {r_rock:?} vs oracle {o_rock:?}"
            );

            // 5. free_spot query (every 10th step = 10,000 seeded free-spot queries).
            if step_idx.is_multiple_of(10) {
                let hull_pos = if scene_idx.is_multiple_of(2) && rng.chance(50) {
                    [rng.range(-6.0, 6.0), -10.0, rng.range(-10.0, 10.0)]
                } else {
                    [px, 0.0, pz]
                };
                let hull_yaw = rng.range(-3.1, 3.1);
                let hull_r = rng.range(1.5, 4.5);
                let occ_count = (rng.next() % 5) as usize;
                let mut o_occs = Vec::with_capacity(occ_count);
                let mut r_occs = Vec::with_capacity(occ_count);
                for oid in 0..occ_count {
                    let opos = [
                        hull_pos[0] + rng.range(-10.0, 10.0),
                        hull_pos[1],
                        hull_pos[2] + rng.range(-10.0, 10.0),
                    ];
                    let orad = rng.range(1.0, 4.0);
                    let id = (oid as u64) + 1;
                    o_occs.push(oracle::OracleOccupant {
                        id,
                        pos: opos,
                        radius: orad,
                    });
                    r_occs.push(FreeSpotOccupant::new(id, opos, orad));
                }
                let exclude = 1u64;
                let o_spot = oracle::free_spot_ground_point(
                    exclude,
                    hull_r,
                    hull_pos,
                    hull_yaw,
                    &o_occs,
                    Some(&terrain),
                    &tunnels,
                );
                let offsets = ring_params.ring_offsets(hull_r, params.radius_m);
                let fallback = ring_params.fallback_offset(hull_r, params.radius_m);
                let r_spot = free_spot_or_fallback(
                    hull_pos,
                    hull_yaw,
                    &offsets,
                    fallback,
                    params.radius_m,
                    &r_occs,
                    Some(exclude),
                    PairFilter::default(),
                    BodyLayers::ALL,
                    u64::MAX,
                    &gallery_floor,
                );
                assert_eq!(
                    bits3(r_spot),
                    bits3(o_spot),
                    "scene {scene_idx} step {step_idx} free_spot mismatch: got {r_spot:?} vs oracle {o_spot:?}"
                );
            }

            checked += 1;
        }
    }

    assert_eq!(checked, TOTAL_STEPS);
}

// ---------------------------------------------------------------------------------------------
// Ported support-grid / foot tests (renamed foot_*).
// ---------------------------------------------------------------------------------------------

fn flat(_: f32, _: f32) -> f32 {
    0.0
}

fn loose_box(pos: [f32; 3], size: u8) -> Blocker {
    let (radius, height, force) = match size {
        2 => (4.05, 2.80, true),
        1 => (1.76, 1.50, false),
        _ => (0.40, 0.22, false),
    };
    Blocker {
        min: [pos[0] - radius, pos[1], pos[2] - radius],
        max: [pos[0] + radius, pos[1] + height, pos[2] + radius],
        force_block: force,
    }
}

#[test]
fn foot_world_floor_is_a_deck_within_a_step_else_the_base() {
    let params = FootParams::compat_fixture();
    let mut grid = PilotGrid::default();
    grid.stamp_floor_rect_with(0.0, 4.0, 0.0, 4.0, 0.4, params.cell_m);
    grid.stamp_floor_rect_with(10.0, 14.0, 10.0, 14.0, 3.0, params.cell_m);
    let world = GridFootWorld::grid_only(&grid);
    assert!((GridFootStep::floor_y(&params, &world, 2.0, 2.0, 0.0, 0.0) - 0.4).abs() < 1e-5);
    assert_eq!(GridFootStep::floor_y(&params, &world, 20.0, 20.0, 0.0, 0.0), 0.0);
    assert_eq!(GridFootStep::floor_y(&params, &world, 12.0, 12.0, 0.0, 0.0), 0.0);
    assert!((GridFootStep::floor_y(&params, &world, 12.0, 12.0, 3.0, 0.0) - 3.0).abs() < 1e-5);
}

#[test]
fn foot_low_thin_lip_over_step_is_walked_over_and_wall_is_not() {
    let params = FootParams::compat_fixture();
    let mut lip = PilotGrid::default();
    lip.stamp_wall_box_with([2.0, 0.40, -2.0], [2.4, 0.57, 2.0], params.cell_m);
    let over = GridFootStep::slide_move(&params, &lip, &[], 1.0, 0.0, 3.5, 0.0, 0.0);
    assert!(over[0] > 3.4, "lip stopped the capsule at {over:?}");

    let mut wall = PilotGrid::default();
    wall.stamp_wall_box_with([2.0, 0.0, -2.0], [2.4, 0.57, 2.0], params.cell_m);
    let stop = GridFootStep::slide_move(&params, &wall, &[], 1.0, 0.0, 3.5, 0.0, 0.0);
    assert!(stop[0] < 2.0, "thick low wall must block, got {stop:?}");

    let mut high = PilotGrid::default();
    high.stamp_wall_box_with([2.0, 1.0, -2.0], [2.4, 1.2, 2.0], params.cell_m);
    let stop = GridFootStep::slide_move(&params, &high, &[], 1.0, 0.0, 3.5, 0.0, 0.0);
    assert!(stop[0] < 2.0, "lip 1.2 m up must block, got {stop:?}");
}

#[test]
fn foot_wall_stops_the_capsule() {
    let params = FootParams::compat_fixture();
    let mut grid = PilotGrid::default();
    grid.stamp_wall_box_with([2.0, 0.0, -2.0], [2.4, 3.0, 2.0], params.cell_m);
    let feet = GridFootStep::resolve_feet(&params, [1.2, 0.0, 0.0], [2.0, 0.0], flat, &grid, &[], true);
    assert!(feet[0] < 2.0, "capsule stayed on near side: {feet:?}");
}

#[test]
fn foot_step_is_climbed_and_taller_face_is_not() {
    let params = FootParams::compat_fixture();
    let mut low = PilotGrid::default();
    low.stamp_floor_rect_with(1.0, 3.0, -1.0, 1.0, 0.30, params.cell_m);
    let up = GridFootStep::resolve_feet(&params, [0.4, 0.0, 0.0], [1.2, 0.0], flat, &low, &[], true);
    assert!((up[1] - 0.30).abs() < 0.08, "got {up:?}");
    assert!(up[0] > 1.0, "got {up:?}");

    let mut high = PilotGrid::default();
    high.stamp_wall_box_with([1.0, 0.0, -1.0], [3.0, 1.2, 1.0], params.cell_m);
    let blocked = GridFootStep::resolve_feet(&params, [0.2, 0.0, 0.0], [2.0, 0.0], flat, &high, &[], true);
    assert!(blocked[0] < 1.0, "got {blocked:?}");
}

#[test]
fn foot_ramp_is_climbed_and_descended_without_leaving_it() {
    let params = FootParams::compat_fixture();
    let grid = PilotGrid::default();
    let floor = |x: f32, _: f32| regia_detsim::float::det_max(x * 0.5, 0.0);
    let mut feet = [0.0, 0.0, 0.0];
    for _ in 0..30 {
        feet = GridFootStep::resolve_feet(&params, feet, [0.25, 0.0], floor, &grid, &[], true);
    }
    let top = floor(feet[0], feet[2]);
    assert!(feet[0] > 4.0 && (feet[1] - top).abs() < 0.08, "{feet:?} vs {top}");
    for _ in 0..30 {
        feet = GridFootStep::resolve_feet(&params, feet, [-0.25, 0.0], floor, &grid, &[], true);
    }
    let back = floor(feet[0], feet[2]);
    assert!(
        feet[0] < 1.0 && (feet[1] - back).abs() < 0.08,
        "{feet:?} vs {back}"
    );
}

#[test]
fn foot_raised_floor_is_not_tunneled() {
    let params = FootParams::compat_fixture();
    let mut grid = PilotGrid::default();
    grid.stamp_floor_rect_with(0.0, 4.0, -1.0, 1.0, 0.35, params.cell_m);
    let feet = GridFootStep::resolve_feet(&params, [1.0, 0.0, 0.0], [0.2, 0.0], flat, &grid, &[], true);
    assert!(feet[1] >= 0.30, "got {feet:?}");
}

#[test]
fn foot_boxes_block_or_step_by_size_and_force_block() {
    let params = FootParams::compat_fixture();
    let grid = PilotGrid::default();
    let large = loose_box([0.0, 0.0, 0.0], 2);
    let stopped =
        GridFootStep::resolve_feet(&params, [-8.0, 0.0, 0.0], [2.0, 0.0], flat, &grid, &[large], true);
    assert!(stopped[0] < -4.2, "{stopped:?}");

    let small = loose_box([1.5, 0.0, 0.0], 0);
    let over = GridFootStep::resolve_feet(&params, [0.2, 0.0, 0.0], [2.5, 0.0], flat, &grid, &[small], true);
    assert!(over[0] > 2.0, "{over:?}");

    let medium = loose_box([2.0, 0.0, 0.0], 1);
    let med_stop =
        GridFootStep::resolve_feet(&params, [0.2, 0.0, 0.0], [3.0, 0.0], flat, &grid, &[medium], true);
    assert!(med_stop[0] < 1.6, "{med_stop:?}");
}

#[test]
fn foot_door_mouth_nested_panels_and_airborne_rule() {
    let params = FootParams::compat_fixture();
    let mut grid = PilotGrid::default();
    grid.stamp_wall_box_with([-4.0, 0.0, -0.3], [4.0, 2.4, 0.3], params.cell_m);
    grid.stamp_wall_box_with([-4.0, 0.0, -1.4], [4.0, 2.4, -1.0], params.cell_m);
    grid.clear_door_mouth_with(
        params.radius_m,
        params.skin_m,
        params.cell_m,
        [-0.55, 0.0, -0.08],
        [0.55, 2.1, 0.08],
    );
    grid.clear_door_mouth_with(
        params.radius_m,
        params.skin_m,
        params.cell_m,
        [-0.25, 0.0, -1.28],
        [0.85, 2.1, -1.12],
    );
    assert_eq!(grid.door_cuts.len(), 1);
    for z in [-0.05, -0.70, -1.20] {
        for x in [0.05, 0.20] {
            let slid = grid.slide_with(
                params.height_m,
                params.cell_m,
                params.skin_m,
                params.step_up_m,
                x,
                z,
                0.0,
                params.radius_m,
            );
            assert!((slid[0] - x).abs() < 0.02 && (slid[1] - z).abs() < 0.02);
        }
    }
    let feet = GridFootStep::resolve_feet(
        &params,
        [0.0, 3.0, 0.0],
        [0.5, 0.0],
        flat,
        &PilotGrid::default(),
        &[],
        false,
    );
    assert!((feet[1] - 3.0).abs() < 0.01 && (feet[0] - 0.5).abs() < 0.01);
}

#[test]
fn foot_slab_end_and_roof_face_do_not_wall_body_band() {
    let params = FootParams::compat_fixture();
    let mut grid = PilotGrid::default();
    for k in -8..=8 {
        let z = k as f32 * 0.375;
        grid.stamp_wall_with(2.2, z, -1.4, 0.0, params.cell_m);
        grid.stamp_wall_with(2.2, z, 13.0, 14.0, params.cell_m);
    }
    let feet = GridFootStep::resolve_feet(&params, [1.0, 0.0, 0.0], [2.5, 0.0], flat, &grid, &[], true);
    assert!(feet[0] > 3.4 && feet[1].abs() < 1e-6, "{feet:?}");
    assert!(
        grid.wall_hit_along_with([0.0, 1.6, 0.0], [4.0, 1.6, 0.0], 0.25, 0.3, params.cell_m)
            .is_none()
    );
    assert!(
        grid.wall_hit_along_with([0.0, 13.5, 0.0], [4.0, 13.5, 0.0], 0.25, 0.3, params.cell_m)
            .is_some()
    );
}

// ---------------------------------------------------------------------------------------------
// Ported SphereBuckets tests (renamed sphere_buckets_*).
// ---------------------------------------------------------------------------------------------

fn boulder() -> SphereCollider {
    SphereCollider {
        x: 10.0,
        y: 0.4,
        z: -5.0,
        r: 1.2,
    }
}

fn walk_to(
    buckets: &SphereBuckets,
    params: &FootParams,
    from: [f32; 2],
    to: [f32; 2],
    feet_y: f32,
) -> [f32; 2] {
    let (dx, dz) = (to[0] - from[0], to[1] - from[1]);
    let len = math::sqrt(dx * dx + dz * dz);
    let steps = (len / 0.13).ceil() as i32;
    let (sx, sz) = (dx / steps as f32, dz / steps as f32);
    let mut at = from;
    for _ in 0..steps {
        at = [at[0] + sx, at[1] + sz];
        at = buckets.push_out(at[0], at[1], feet_y, params);
    }
    at
}

#[test]
fn sphere_buckets_walking_into_boulder_from_eight_directions_is_blocked() {
    let params = FootParams::compat_fixture();
    let b = boulder();
    let buckets = SphereBuckets::from_params(vec![b], &params);
    let min = b.r + params.radius_m;
    for k in 0..8 {
        let a = k as f32 * std::f32::consts::FRAC_PI_4;
        let (ux, uz) = (math::cos(a), math::sin(a));
        let from = [b.x + ux * 8.0, b.z + uz * 8.0];
        let to = [b.x - ux * 3.0, b.z - uz * 3.0];
        let end = walk_to(&buckets, &params, from, to, 0.0);
        let d = math::sqrt((end[0] - b.x) * (end[0] - b.x) + (end[1] - b.z) * (end[1] - b.z));
        assert!(d >= min - 1e-3, "direction {k} ended inside sphere: {d} < {min}");
        assert!(d < min + 0.6, "direction {k} stopped too far: {d}");
    }
}

#[test]
fn sphere_buckets_pebble_sized_rock_does_not_block() {
    let params = FootParams::compat_fixture();
    let pebble = SphereCollider {
        x: 0.0,
        y: -0.1,
        z: 0.0,
        r: 0.4,
    };
    let buckets = SphereBuckets::from_params(vec![pebble], &params);
    let end = walk_to(&buckets, &params, [-3.0, 0.0], [3.0, 0.0], 0.0);
    assert!((end[0] - 3.0).abs() < 1e-4 && end[1].abs() < 1e-4, "{end:?}");
}

#[test]
fn sphere_buckets_step_rule_lets_body_above_top_minus_step_pass() {
    let params = FootParams::compat_fixture();
    let b = boulder();
    let buckets = SphereBuckets::from_params(vec![b], &params);
    let top = b.top();
    assert!(SphereBuckets::blocks(
        &b,
        top - params.step_up_m - 0.01,
        params.step_up_m,
        params.height_m
    ));
    assert!(!SphereBuckets::blocks(
        &b,
        top - params.step_up_m + 0.01,
        params.step_up_m,
        params.height_m
    ));
    let over = walk_to(&buckets, &params, [b.x - 4.0, b.z], [b.x + 4.0, b.z], top - 0.2);
    assert!((over[0] - (b.x + 4.0)).abs() < 1e-4, "{over:?}");
}

#[test]
fn sphere_buckets_body_starting_inside_rock_is_walked_out_gently() {
    let params = FootParams::compat_fixture();
    let b = boulder();
    let buckets = SphereBuckets::from_params(vec![b], &params);
    let mut at = [b.x + 0.1, b.z];
    let mut last_step = 0.0f32;
    for _ in 0..20 {
        let next = buckets.push_out(at[0], at[1], 0.0, &params);
        last_step = math::sqrt((next[0] - at[0]) * (next[0] - at[0]) + (next[1] - at[1]) * (next[1] - at[1]));
        assert!(
            last_step <= params.push_cap_m + 1e-4,
            "push {last_step} exceeds cap"
        );
        at = next;
    }
    let d = math::sqrt((at[0] - b.x) * (at[0] - b.x) + (at[1] - b.z) * (at[1] - b.z));
    assert!(d >= b.r + params.radius_m - 1e-3, "still inside: {d}");
    assert!(last_step < 1e-4, "settled");
    let c = buckets.push_out(b.x, b.z, 0.0, &params);
    assert!(c[0] > b.x && (c[1] - b.z).abs() < 1e-6);
}

#[test]
fn sphere_buckets_building_does_not_depend_on_input_order() {
    let params = FootParams::compat_fixture();
    let a = SphereCollider {
        x: 1.0,
        y: 0.0,
        z: 2.0,
        r: 1.0,
    };
    let b = SphereCollider {
        x: -40.5,
        y: 1.0,
        z: 30.0,
        r: 2.0,
    };
    let c = SphereCollider {
        x: 17.0,
        y: 0.5,
        z: -3.0,
        r: 1.5,
    };
    let one = SphereBuckets::from_params(vec![a, b, c], &params);
    let two = SphereBuckets::from_params(vec![c, a, b, a], &params);
    assert_eq!(one, two);
    assert_eq!(one.len(), 3);
}

#[test]
fn sphere_buckets_rock_across_bucket_edge_blocks_from_both_sides() {
    let params = FootParams::compat_fixture();
    let edge = SphereCollider {
        x: params.bucket_m,
        y: 0.4,
        z: 0.5,
        r: 1.2,
    };
    let buckets = SphereBuckets::from_params(vec![edge], &params);
    for sign in [-1.0f32, 1.0] {
        let end = walk_to(&buckets, &params, [edge.x + sign * 6.0, 0.5], [edge.x, 0.5], 0.0);
        assert!(
            (end[0] - edge.x).abs() >= edge.r + params.radius_m - 1e-3,
            "{end:?}"
        );
    }
}

#[test]
fn sphere_buckets_empty_set_is_identity() {
    let params = FootParams::compat_fixture();
    let empty = SphereBuckets::empty(params.bucket_m, params.push_cap_m);
    assert!(empty.is_empty());
    assert_eq!(empty.push_out(1.0, 2.0, 0.0, &params), [1.0, 2.0]);
}

// ---------------------------------------------------------------------------------------------
// Synthetic behavior test: stopped by a hull, a wreck and a set piece.
// ---------------------------------------------------------------------------------------------

#[test]
fn foot_character_is_stopped_by_hull_wreck_and_set_piece() {
    let params = FootParams::compat_fixture();
    let disc_params = DiscPushParams::compat_fixture();
    let disc_solver = DiscPushSolver::new(PinnedLibm);

    // 1. Stopped by a hull disc (mutual disc push + GridFootStep).
    let hull_r = 2.5;
    let mut bodies = [
        DiscBody::new(
            EntityId {
                index: 10,
                generation: 0,
            },
            [0.0, 0.0, 0.0],
            [0.0; 3],
            hull_r,
        )
        .with_role(DiscRole::Hull),
        DiscBody::new(
            EntityId {
                index: 11,
                generation: 0,
            },
            [1.0, 0.0, 0.0],
            [0.0; 3],
            params.radius_m,
        )
        .with_role(DiscRole::Foot),
    ];
    let mut records = Vec::new();
    let _ = disc_solver.step(&disc_params, &mut bodies, &mut |_, _| true, &mut records);
    let hull_at = bodies[0].pos;
    let foot_at = bodies[1].pos;
    let gap = math::sqrt(
        (foot_at[0] - hull_at[0]) * (foot_at[0] - hull_at[0])
            + (foot_at[2] - hull_at[2]) * (foot_at[2] - hull_at[2]),
    );
    let need = hull_r + params.radius_m;
    assert!(
        gap + 1e-3 >= need,
        "foot character must stay outside hull disc, gap {gap} need {need}"
    );

    // Also via GridFootStep directly with world.discs (hull treated as obstacle).
    let empty_grid = PilotGrid::default();
    let hull_disc = [DiscBody::new(
        EntityId {
            index: 10,
            generation: 0,
        },
        [0.0, 0.0, 0.0],
        [0.0; 3],
        hull_r,
    )
    .with_role(DiscRole::Hull)];
    let mut world_hull = GridFootWorld::grid_only(&empty_grid);
    world_hull.discs = &hull_disc;
    let mut foot_st = GridFootState::at([1.0, 0.0, 0.0]);
    let mut stepper = GridFootStep::new();
    let _ = stepper.step(
        &params,
        &world_hull,
        &mut foot_st,
        &GridFootInput::default(),
        1.0 / 60.0,
    );
    assert!(
        foot_st.position[0] + 1e-3 >= need,
        "standalone GridFootStep must clear hull disc, got {:?}",
        foot_st.position
    );

    // 2. Stopped by a wreck disc: wreck does not move, foot character is pushed outside wreck radius.
    let wreck_r = 2.5;
    let mut wreck_bodies = [
        DiscBody::new(
            EntityId {
                index: 12,
                generation: 0,
            },
            [0.0, 0.0, 0.0],
            [0.0; 3],
            wreck_r,
        )
        .with_role(DiscRole::Wreck),
        DiscBody::new(
            EntityId {
                index: 13,
                generation: 0,
            },
            [1.2, 0.0, 0.0],
            [0.0; 3],
            params.radius_m,
        )
        .with_role(DiscRole::Foot),
    ];
    records.clear();
    let _ = disc_solver.step(&disc_params, &mut wreck_bodies, &mut |_, _| true, &mut records);
    assert!(
        wreck_bodies[0].pos[0].abs() < 1e-4 && wreck_bodies[0].pos[2].abs() < 1e-4,
        "wreck must not move, got {:?}",
        wreck_bodies[0].pos
    );
    assert!(
        wreck_bodies[1].pos[0] > 2.5,
        "foot character is pushed out of wreck disc, got {:?}",
        wreck_bodies[1].pos
    );

    // Also via GridFootStep with world.discs.
    let wreck_disc = [DiscBody::new(
        EntityId {
            index: 12,
            generation: 0,
        },
        [0.0, 0.0, 0.0],
        [0.0; 3],
        wreck_r,
    )
    .with_role(DiscRole::Wreck)];
    let mut world_wreck = GridFootWorld::grid_only(&empty_grid);
    world_wreck.discs = &wreck_disc;
    let mut foot_wreck = GridFootState::at([1.2, 0.0, 0.0]);
    let _ = stepper.step(
        &params,
        &world_wreck,
        &mut foot_wreck,
        &GridFootInput::default(),
        1.0 / 60.0,
    );
    assert!(
        foot_wreck.position[0] > 2.5,
        "standalone GridFootStep must clear wreck disc, got {:?}",
        foot_wreck.position
    );

    // 3. Stopped by a set-piece wall, and supported by a raised set-piece floor.
    let mut set_grid = PilotGrid::default();
    set_grid.stamp_wall_box_with([5.0, 0.0, -6.0], [5.6, 2.0, 6.0], params.cell_m);
    set_grid.stamp_floor_rect_with(30.0, 32.0, -1.0, 1.0, 0.30, params.cell_m);
    let world_set = GridFootWorld::grid_only(&set_grid);
    let mut foot_set = GridFootState::at([5.2, 0.0, 0.0]);
    let _ = stepper.step(
        &params,
        &world_set,
        &mut foot_set,
        &GridFootInput::default(),
        1.0 / 60.0,
    );
    let outside =
        foot_set.position[0] < 4.6 || foot_set.position[0] > 6.0 || foot_set.position[2].abs() > 6.4;
    assert!(
        outside,
        "set-piece wall must stop the foot character, got {:?}",
        foot_set.position
    );
    let floor = GridFootStep::floor_y(&params, &world_set, 31.0, 0.0, 0.0, 0.0);
    assert!(
        (floor - 0.30).abs() < 1e-5,
        "raised set-piece floor supports the foot character, got {floor}"
    );
}
