// SPDX-License-Identifier: MPL-2.0
//! Differential oracle for `query::layered`, `query::terrain_ray` and `query::segment_grid`: runs
//! verbatim test-only reference copies beside the parameterized Regia APIs using `partner_fixture()`
//! on seeded inputs (at least 10,000 cases per function) and asserts `to_bits` equality on every
//! output. All height reads go through `TerrainHeight`.
//!
//! The reference copy decides free fall by a height sentinel, so the layered oracle runs once with
//! that rule mapped onto `LayeredPolicy` (`reference_policy()`) and once under the Regia defaults.

mod pcg;
mod pcg_range;

use pcg::Rng;
use regia_phys_core::det_math::{DetMath, PortableTrig};
use regia_phys_core::field::{DisplacementField, DisplacementWave, WaveProfile};
use regia_phys_core::geom::height::{DisplacedGrid, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet, SurfaceLimits};
use regia_phys_core::query::layered::{FreeFallDecision, FreeFallParams, LayeredGround, LayeredPolicy};
use regia_phys_core::query::segment_grid::{
    SegmentGrid, SegmentGridItem, SegmentGridParams, SegmentGridPhase,
};
use regia_phys_core::query::terrain_ray::{
    EntrySphere, RayMarchParams, shape_entry, sphere_entry, terrain_entry, terrain_ray_height,
};

fn partner_layered_fixture() -> LayeredGroundParams {
    LayeredGroundParams {
        walkable_ny: 0.7,
        step_up: 1.0,
        head_clearance: 1.5,
        wall_foot: 0.5,
        wall_radius_min: 0.3,
        wall_radius_max: 4.0,
        cell: 8.0,
        overhead_reach: 80.0,
        lost_depth: 50.0,
        ride_base: 2.0,
        ride_kink: 0.75,
        ride_fall: 500.0,
        shot_step: 2.5,
        shot_max_steps: 2048,
        shot_refine: 12,
        edge_slack: 1e-5,
        overhead_clearance_eps: 0.25,
        head_slop: 1e-3,
        roof_normal_epsilon: 1e-5,
        wall_passes: 2,
        limits: SurfaceLimits {
            max_triangles: 1 << 20,
            max_cells: 1 << 20,
            max_references: 1 << 22,
            max_axis_cells: 1 << 14,
            max_holes: 1 << 14,
            max_hole_vertices: 1 << 21,
        },
    }
}

fn partner_ray_fixture() -> RayMarchParams {
    RayMarchParams {
        step: 2.5,
        max_steps: 2048,
        refine: 12,
        peak_run: 16,
        min_dir_len2: 1e-12,
    }
}

fn partner_segment_grid_fixture() -> SegmentGridParams {
    SegmentGridParams {
        cell: 32.0,
        slack: 1.0,
        max_axis: 256,
        max_span: 64,
        max_query: 256,
    }
}

/// Verbatim test-only reference copies (`#[expect]`: keeps std float calls as written so the
/// engine's Strict forms are proven bit-identical). All terrain heights come from `TerrainHeight`.
#[expect(
    clippy::disallowed_methods,
    reason = "the reference copy keeps std float calls as written"
)]
mod reference {
    use regia_phys_core::geom::TerrainHeight;
    use regia_phys_core::geom::tris::{GroundHit, StaticTriSet};

    pub const STEP_UP: f32 = 1.0;
    pub const RIDE_BASE: f32 = 2.0;
    pub const RIDE_KINK: f32 = 0.75;
    pub const RIDE_FALL: f32 = 500.0;
    pub const OVERHEAD_REACH: f32 = 80.0;
    pub const LOST_DEPTH: f32 = 50.0;
    pub const SHOT_STEP: f32 = 2.5;
    pub const SHOT_MAX_STEPS: usize = 2048;
    pub const SHOT_REFINE: u32 = 12;
    pub const PEAK_RUN: usize = 16;

    pub const TERRAIN_STEP: f32 = 2.5;
    pub const TERRAIN_MAX_STEPS: usize = 2048;
    pub const TERRAIN_REFINE: u32 = 12;

    pub const CELL: f32 = 32.0;
    pub const SLACK: f32 = 1.0;
    pub const MAX_AXIS: usize = 256;
    pub const MAX_SPAN: usize = 64;
    pub const MAX_QUERY: usize = 256;

    #[inline]
    fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
    }

    #[inline]
    fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
    }

    #[inline]
    fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
        [a[0] * s, a[1] * s, a[2] * s]
    }

    #[inline]
    fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
        a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
    }

    #[inline]
    fn slope_normal(g: [f32; 2]) -> [f32; 3] {
        let inv = 1.0 / (1.0 + g[0] * g[0] + g[1] * g[1]).sqrt();
        [-g[0] * inv, inv, -g[1] * inv]
    }

    fn ride_axis(h0: f32, hp: f32, hm: f32, y: f32) -> f32 {
        let live = |h: f32| h.is_finite() && h >= y - RIDE_FALL;
        let sp = live(hp).then_some((hp - h0) / RIDE_BASE);
        let sm = live(hm).then_some((h0 - hm) / RIDE_BASE);
        match (sp, sm) {
            (Some(sp), Some(sm)) if (sp - sm).abs() <= RIDE_KINK => (hp - hm) / (2.0 * RIDE_BASE),
            (Some(sp), Some(sm)) if sp.abs() <= sm.abs() => sp,
            (Some(_), Some(sm)) => sm,
            (Some(sp), None) => sp,
            (None, Some(sm)) => sm,
            (None, None) => 0.0,
        }
    }

    pub fn terrain_in_reach<T: TerrainHeight>(
        terrain: &T,
        s: &StaticTriSet,
        p: [f32; 3],
        terrain_h: f32,
        reach: f32,
    ) -> bool {
        if terrain_h <= reach {
            return true;
        }
        if !terrain.displaced() {
            return false;
        }
        let base = terrain.base_height(p[0], p[2]).expect("base height");
        base <= reach && s.highest_floor(p[0], p[2], reach).is_none_or(|(h, _)| h < base)
    }

    pub fn floor_hit<T: TerrainHeight>(terrain: &T, s: &StaticTriSet, p: [f32; 3]) -> GroundHit {
        let reach = p[1] + STEP_UP;
        let terrain_h = terrain.height(p[0], p[2]).expect("height");
        let mut best: Option<GroundHit> = None;
        if terrain_in_reach(terrain, s, p, terrain_h, reach) && !s.in_hole(p[0], p[2]) {
            best = Some(GroundHit {
                height: terrain_h,
                normal: [0.0, 1.0, 0.0],
                terrain: true,
            });
        }
        if let Some((h, n)) = s.highest_floor(p[0], p[2], reach)
            && best.is_none_or(|b| h >= b.height)
        {
            best = Some(GroundHit {
                height: h,
                normal: n,
                terrain: false,
            });
        }
        if let Some(b) = best {
            return if b.terrain {
                GroundHit {
                    normal: slope_normal(terrain.gradient(p[0], p[2]).expect("grad")),
                    ..b
                }
            } else {
                b
            };
        }
        if p[1] < s.low_y().min(terrain_h) - LOST_DEPTH {
            return GroundHit {
                height: terrain_h,
                normal: slope_normal(terrain.gradient(p[0], p[2]).expect("grad")),
                terrain: true,
            };
        }
        GroundHit {
            height: p[1] - 1000.0,
            normal: [0.0, 1.0, 0.0],
            terrain: false,
        }
    }

    pub fn floor<T: TerrainHeight>(
        terrain: &T,
        surfaces: Option<&StaticTriSet>,
        p: [f32; 3],
    ) -> (f32, [f32; 2]) {
        match surfaces {
            None => (
                terrain.height(p[0], p[2]).expect("height"),
                terrain.gradient(p[0], p[2]).expect("grad"),
            ),
            Some(s) => {
                let hit = floor_hit(terrain, s, p);
                let n = hit.normal;
                let grad = if hit.terrain {
                    terrain.gradient(p[0], p[2]).expect("grad")
                } else {
                    [-n[0] / n[1], -n[2] / n[1]]
                };
                (hit.height, grad)
            }
        }
    }

    pub fn terrain_after_motion<T: TerrainHeight>(
        terrain: &T,
        surfaces: Option<&StaticTriSet>,
        from: [f32; 3],
        to: [f32; 3],
    ) -> Option<f32> {
        let s = surfaces?;
        (from[1] >= terrain.height(from[0], from[2]).expect("h")
            && !s.in_hole(from[0], from[2])
            && !s.in_hole(to[0], to[2]))
        .then(|| terrain.height(to[0], to[2]).expect("h"))
    }

    pub fn floor_after_motion<T: TerrainHeight>(
        terrain: &T,
        surfaces: Option<&StaticTriSet>,
        from: [f32; 3],
        to: [f32; 3],
    ) -> (f32, [f32; 2]) {
        let f = floor(terrain, surfaces, to);
        if f.0 <= to[1] - 999.0
            && let Some(height) = terrain_after_motion(terrain, surfaces, from, to)
            && height > f.0
        {
            (height, terrain.gradient(to[0], to[2]).expect("grad"))
        } else {
            f
        }
    }

    pub fn ride_gradient<T: TerrainHeight>(
        terrain: &T,
        surfaces: Option<&StaticTriSet>,
        p: [f32; 3],
        floor_y: f32,
    ) -> [f32; 2] {
        let Some(s) = surfaces else {
            return terrain.gradient(p[0], p[2]).expect("grad");
        };
        let hit = floor_hit(terrain, s, p);
        if hit.terrain && s.overhead(p[0], p[2], p[1], OVERHEAD_REACH).is_none() {
            return terrain.gradient(p[0], p[2]).expect("grad");
        }
        if !(floor_y.is_finite() && floor_y > p[1] - RIDE_FALL) {
            return [0.0, 0.0];
        }
        let axis = |dx: f32, dz: f32| {
            let hp = floor(terrain, surfaces, [p[0] + dx, p[1], p[2] + dz]).0;
            let hm = floor(terrain, surfaces, [p[0] - dx, p[1], p[2] - dz]).0;
            ride_axis(floor_y, hp, hm, p[1])
        };
        [axis(RIDE_BASE, 0.0), axis(0.0, RIDE_BASE)]
    }

    pub fn floor_and_tilt<T: TerrainHeight>(
        terrain: &T,
        surfaces: Option<&StaticTriSet>,
        p: [f32; 3],
    ) -> (f32, [f32; 2], [f32; 2]) {
        match surfaces {
            None => (
                terrain.height(p[0], p[2]).expect("h"),
                terrain.gradient(p[0], p[2]).expect("g"),
                terrain.footprint_gradient(p[0], p[2]).expect("fg"),
            ),
            Some(s) => {
                let hit = floor_hit(terrain, s, p);
                let ride = ride_gradient(terrain, surfaces, p, hit.height);
                let open = hit.terrain && s.overhead(p[0], p[2], p[1], OVERHEAD_REACH).is_none();
                let tilt = if open {
                    terrain.footprint_gradient(p[0], p[2]).expect("fg")
                } else {
                    ride
                };
                (hit.height, ride, tilt)
            }
        }
    }

    pub fn floor_and_tilt_after_motion<T: TerrainHeight>(
        terrain: &T,
        surfaces: Option<&StaticTriSet>,
        from: [f32; 3],
        to: [f32; 3],
    ) -> (f32, [f32; 2], [f32; 2]) {
        let f = floor_and_tilt(terrain, surfaces, to);
        if f.0 <= to[1] - 999.0
            && let Some(height) = terrain_after_motion(terrain, surfaces, from, to)
            && height > f.0
        {
            (
                height,
                terrain.gradient(to[0], to[2]).expect("g"),
                terrain.footprint_gradient(to[0], to[2]).expect("fg"),
            )
        } else {
            f
        }
    }

    pub fn solid_entry<T: TerrainHeight>(
        terrain: &T,
        s: &StaticTriSet,
        p0: [f32; 3],
        d: [f32; 3],
    ) -> Option<f32> {
        let below = |t: f32| {
            let p = add(p0, scale(d, t));
            p[1] < terrain.height(p[0], p[2]).expect("h") && !s.in_hole(p[0], p[2])
        };
        let over = |t: f32| {
            let p = add(p0, scale(d, t));
            p[1] >= terrain.height(p[0], p[2]).expect("h")
        };
        let mut best = None;
        if over(0.0) {
            let len = dot(d, d).sqrt();
            let steps = ((len / SHOT_STEP).ceil() as usize).clamp(1, SHOT_MAX_STEPS);
            let mut prev = 0.0f32;
            let mut i = 1;
            'march: while i <= steps {
                let j = (i + PEAK_RUN - 1).min(steps);
                if terrain.above_run(p0, d, i, j, steps) {
                    prev = j as f32 / steps as f32;
                    i = j + 1;
                    continue;
                }
                for k in i..=j {
                    let t = k as f32 / steps as f32;
                    if below(t) {
                        let (mut lo, mut hi) = (prev, t);
                        for _ in 0..SHOT_REFINE {
                            let mid = 0.5 * (lo + hi);
                            if below(mid) {
                                hi = mid;
                            } else {
                                lo = mid;
                            }
                        }
                        best = Some(hi);
                        break 'march;
                    }
                    if !over(t) {
                        break 'march;
                    }
                    prev = t;
                }
                i = j + 1;
            }
        }
        let mut scratch = Vec::new();
        match (best, s.segment_hit(p0, d, &mut scratch)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn view_span<T: TerrainHeight>(
        terrain: &T,
        surfaces: Option<&StaticTriSet>,
        x: f32,
        y: f32,
        z: f32,
    ) -> (f32, Option<f32>) {
        let Some(s) = surfaces else {
            return (terrain.height(x, z).expect("h"), None);
        };
        let hit = floor_hit(terrain, s, [x, y, z]);
        if hit.height < y - 999.0 {
            return (f32::MIN, None);
        }
        let ceiling = |floor: f32, cap: Option<f32>| {
            let over = s.overhead(x, z, floor, OVERHEAD_REACH);
            let c = match (over, cap) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            c.filter(|c| c.is_finite() && *c > floor + 0.5)
        };
        if hit.terrain
            && y < hit.height - 0.25
            && let Some(lower) = s.standing_floor(x, z, hit.height - 1.0)
            && hit.height - lower > 2.0
        {
            return (lower, ceiling(lower, Some(hit.height)));
        }
        (hit.height, ceiling(hit.height, None))
    }

    pub fn sphere_entry(p0: [f32; 3], d: [f32; 3], centre: [f32; 3], radius: f32) -> Option<f32> {
        let m = sub(p0, centre);
        let c = dot(m, m) - radius * radius;
        if c <= 0.0 {
            return Some(0.0);
        }
        let a = dot(d, d);
        let b = dot(m, d);
        if a <= 0.0 || b >= 0.0 {
            return None;
        }
        let disc = b * b - a * c;
        if disc < 0.0 {
            return None;
        }
        let t = (-b - disc.sqrt()) / a;
        if t <= 1.0 { Some(t.max(0.0)) } else { None }
    }

    pub fn terrain_entry<T: TerrainHeight>(terrain: Option<&T>, p0: [f32; 3], d: [f32; 3]) -> Option<f32> {
        let below = |t: f32| {
            let p = add(p0, scale(d, t));
            p[1] < terrain.map_or(0.0, |g| g.height(p[0], p[2]).expect("h"))
        };
        if below(0.0) {
            return Some(0.0);
        }
        let len = dot(d, d).sqrt();
        let steps = ((len / TERRAIN_STEP).ceil() as usize).clamp(1, TERRAIN_MAX_STEPS);
        let mut prev = 0.0f32;
        let mut i = 1;
        while i <= steps {
            let j = (i + PEAK_RUN - 1).min(steps);
            if terrain.is_some_and(|g| g.above_run(p0, d, i, j, steps)) {
                prev = j as f32 / steps as f32;
                i = j + 1;
                continue;
            }
            for k in i..=j {
                let t = k as f32 / steps as f32;
                if below(t) {
                    let (mut lo, mut hi) = (prev, t);
                    for _ in 0..TERRAIN_REFINE {
                        let mid = 0.5 * (lo + hi);
                        if below(mid) {
                            hi = mid;
                        } else {
                            lo = mid;
                        }
                    }
                    return Some(hi);
                }
                prev = t;
            }
            i = j + 1;
        }
        None
    }

    pub fn terrain_ray<T: TerrainHeight>(
        terrain: Option<&T>,
        surfaces: Option<&StaticTriSet>,
        origin: [f32; 3],
        direction: [f32; 3],
        range: f32,
    ) -> Option<(f32, [f32; 3])> {
        if !(range.is_finite() && range > 0.0)
            || !origin.iter().all(|v| v.is_finite())
            || !direction.iter().all(|v| v.is_finite())
        {
            return None;
        }
        let len2 = dot(direction, direction);
        if !(len2.is_finite() && len2 > 1e-12) {
            return None;
        }
        let unit = scale(direction, 1.0 / len2.sqrt());
        let d = scale(unit, range);
        if !d.iter().all(|v| v.is_finite()) || !dot(d, d).is_finite() {
            return None;
        }
        let t = match (terrain, surfaces) {
            (Some(g), Some(s)) => solid_entry(g, s, origin, d)?,
            (g, _) => terrain_entry(g, origin, d)?,
        };
        let distance = t * range;
        let point = add(origin, scale(d, t));
        (distance.is_finite() && point.iter().all(|v| v.is_finite())).then_some((distance, point))
    }

    #[derive(Default)]
    pub struct RefShotGrid {
        x0: f32,
        z0: f32,
        cell: f32,
        nx: usize,
        nz: usize,
        cells: Vec<Vec<u32>>,
        always: Vec<u32>,
        boxes: Vec<(u32, [f32; 4])>,
        found: Vec<u32>,
    }

    impl RefShotGrid {
        pub fn build(&mut self, items: &[(u32, f32, f32, f32)]) {
            self.always.clear();
            self.boxes.clear();
            let (mut lo_x, mut lo_z, mut hi_x, mut hi_z) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for &(slot, x, z, reach) in items {
                let r = reach.abs() + SLACK;
                if !(x.is_finite() && z.is_finite() && r.is_finite()) {
                    self.always.push(slot);
                    continue;
                }
                let b = [x - r, z - r, x + r, z + r];
                (lo_x, lo_z, hi_x, hi_z) = (lo_x.min(b[0]), lo_z.min(b[1]), hi_x.max(b[2]), hi_z.max(b[3]));
                self.boxes.push((slot, b));
            }
            for c in &mut self.cells {
                c.clear();
            }
            if self.boxes.is_empty() {
                (self.nx, self.nz) = (0, 0);
                return;
            }
            let (w, h) = (hi_x - lo_x, hi_z - lo_z);
            self.cell = CELL.max(w / MAX_AXIS as f32).max(h / MAX_AXIS as f32);
            self.x0 = lo_x;
            self.z0 = lo_z;
            self.nx = ((w / self.cell) as usize + 1).min(MAX_AXIS);
            self.nz = ((h / self.cell) as usize + 1).min(MAX_AXIS);
            let n = self.nx * self.nz;
            if self.cells.len() < n {
                self.cells.resize_with(n, Vec::new);
            }
            let boxes = std::mem::take(&mut self.boxes);
            for &(slot, b) in &boxes {
                let (x0, z0, x1, z1) = self.span(b);
                if (x1 - x0 + 1) * (z1 - z0 + 1) > MAX_SPAN {
                    self.always.push(slot);
                    continue;
                }
                for z in z0..=z1 {
                    for x in x0..=x1 {
                        self.cells[z * self.nx + x].push(slot);
                    }
                }
            }
            self.boxes = boxes;
        }

        fn span(&self, b: [f32; 4]) -> (usize, usize, usize, usize) {
            let ix = |x: f32| (((x - self.x0) / self.cell).max(0.0) as usize).min(self.nx - 1);
            let iz = |z: f32| (((z - self.z0) / self.cell).max(0.0) as usize).min(self.nz - 1);
            (ix(b[0]), iz(b[1]), ix(b[2]), iz(b[3]))
        }

        pub fn query(&mut self, p0: [f32; 3], d: [f32; 3], pad: f32) -> Option<&[u32]> {
            self.found.clear();
            let p1 = add(p0, d);
            let r = pad.abs() + SLACK;
            let b = [
                p0[0].min(p1[0]) - r,
                p0[2].min(p1[2]) - r,
                p0[0].max(p1[0]) + r,
                p0[2].max(p1[2]) + r,
            ];
            if !b.iter().all(|v| v.is_finite()) {
                return None;
            }
            if self.nx > 0 {
                let (x0, z0, x1, z1) = self.span(b);
                if (x1 - x0 + 1) * (z1 - z0 + 1) > MAX_QUERY {
                    return None;
                }
                for z in z0..=z1 {
                    for cell in &self.cells[z * self.nx + x0..=z * self.nx + x1] {
                        self.found.extend_from_slice(cell);
                    }
                }
            }
            self.found.extend_from_slice(&self.always);
            self.found.sort_unstable();
            self.found.dedup();
            Some(&self.found)
        }
    }
}

fn build_oracle_terrain(seed: u64) -> HeightGrid {
    let cols = 64;
    let rows = 64;
    let mut rng = Rng::new(seed);
    let mut samples = vec![0.0f32; cols * rows];
    for iz in 0..rows {
        for ix in 0..cols {
            let x = ix as f32 * 5.0;
            let z = iz as f32 * 5.0;
            samples[iz * cols + ix] = 40.0
                + 25.0 * DetMath::sin(&PortableTrig, x * 0.025) * DetMath::cos(&PortableTrig, z * 0.02)
                + 8.0 * DetMath::sin(&PortableTrig, (x - z) * 0.04)
                + rng.f32() * 1.5;
        }
    }
    let frame = GridFrame {
        origin: [-160.0, -160.0],
        spacing: 5.0,
        mirror_x: true,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, samples).expect("oracle terrain")
}

fn build_oracle_surfaces(seed: u64, params: LayeredGroundParams) -> StaticTriSet {
    let mut rng = Rng::new(seed);
    let mut tris = Vec::new();
    let mut solid = Vec::new();
    for _ in 0..36 {
        let cx = rng.f32() * 240.0 - 120.0;
        let cy = rng.f32() * 90.0 - 10.0;
        let cz = rng.f32() * 240.0 - 120.0;
        let w = 12.0 + rng.f32() * 20.0;
        let d = 12.0 + rng.f32() * 20.0;
        let dy = rng.f32() * 4.0 - 2.0;
        tris.push([[cx, cy, cz], [cx + w, cy + dy, cz + d], [cx + w, cy, cz]]);
        tris.push([[cx, cy, cz], [cx, cy + dy, cz + d], [cx + w, cy + dy, cz + d]]);
    }
    // Add some solid ceilings and walls.
    for _ in 0..16 {
        let cx = rng.f32() * 240.0 - 120.0;
        let cy = rng.f32() * 90.0 + 10.0;
        let cz = rng.f32() * 240.0 - 120.0;
        solid.push([[cx, cy, cz], [cx + 20.0, cy, cz], [cx + 20.0, cy, cz + 20.0]]);
        solid.push([[cx, cy, cz], [cx + 20.0, cy, cz + 20.0], [cx, cy, cz + 20.0]]);
    }
    let holes = vec![
        vec![[-80.0, -80.0], [-20.0, -80.0], [-20.0, -20.0], [-80.0, -20.0]],
        vec![[25.0, 15.0], [75.0, 15.0], [75.0, 65.0], [25.0, 65.0]],
    ];
    StaticTriSet::build(&tris, &solid, &holes, params).expect("oracle surfaces")
}

/// The rule the reference copy encodes: a floor at or below `y - 999` is free fall for the floor
/// queries, strictly below for the view span.
fn reference_policy() -> LayeredPolicy {
    LayeredPolicy {
        free_fall: FreeFallParams::HEIGHT_SENTINEL,
        view_span_free_fall: FreeFallDecision::StrictlyBelow { threshold: 999.0 },
        ..LayeredPolicy::REGIA
    }
}

fn check_layered_against_reference(policy: LayeredPolicy) {
    let params = partner_layered_fixture();
    let grid = build_oracle_terrain(0x0501);
    let surfaces = build_oracle_surfaces(0x0502, params);

    // Build both undisplaced and displaced terrains so terrain_in_reach displacement carry is tested.
    let wave = DisplacementWave {
        centre: [0.0, 0.0],
        start_tick: 0,
        dir: None,
        speed: 0.0,
        radius: 140.0,
        max_height: 6.0,
        ramp_up: 1.0,
        ramp_down: 3.0,
        start_offset: 0.0,
        life: 0.0,
        half_width: 60.0,
        start_fade: 0.0,
        profile: WaveProfile::Bell,
        ..DisplacementWave::default()
    };
    let field = DisplacementField::new(30, 30, vec![wave]);
    let displaced = DisplacedGrid {
        grid: &grid,
        field: &field,
    };

    let lg_plain = LayeredGround::new(&grid, Some(&surfaces), params).with_policy(policy);
    let lg_disp = LayeredGround::new(&displaced, Some(&surfaces), params).with_policy(policy);
    let lg_none = LayeredGround::terrain_only(&grid, params).with_policy(policy);

    let mut rng = Rng::new(0x0503);
    // 12,000 seeded queries across plain, displaced, and terrain-only modes.
    for idx in 0..12_000usize {
        let p = [
            rng.f32() * 360.0 - 180.0,
            rng.f32() * 220.0 - 110.0,
            rng.f32() * 360.0 - 180.0,
        ];
        let to = [
            p[0] + rng.f32() * 16.0 - 8.0,
            p[1] + rng.f32() * 6.0 - 3.0,
            p[2] + rng.f32() * 16.0 - 8.0,
        ];

        // Undisplaced with surfaces (all 12k cases).
        let got_hit = lg_plain.floor_hit(p);
        let ref_hit = reference::floor_hit(&grid, &surfaces, p);
        assert_eq!(
            got_hit.height.to_bits(),
            ref_hit.height.to_bits(),
            "floor_hit h #{idx}"
        );
        assert_eq!(
            got_hit.normal.map(f32::to_bits),
            ref_hit.normal.map(f32::to_bits),
            "floor_hit n #{idx}"
        );
        assert_eq!(got_hit.terrain, ref_hit.terrain, "floor_hit terrain #{idx}");

        let (gf, gg) = lg_plain.floor(p);
        let (rf, rg) = reference::floor(&grid, Some(&surfaces), p);
        assert_eq!(gf.to_bits(), rf.to_bits(), "floor h #{idx}");
        assert_eq!(gg.map(f32::to_bits), rg.map(f32::to_bits), "floor g #{idx}");

        let gtam = lg_plain.terrain_after_motion(p, to);
        let rtam = reference::terrain_after_motion(&grid, Some(&surfaces), p, to);
        assert_eq!(gtam.map(f32::to_bits), rtam.map(f32::to_bits), "tam #{idx}");

        let (gfam, ggam) = lg_plain.floor_after_motion(p, to);
        let (rfam, rgam) = reference::floor_after_motion(&grid, Some(&surfaces), p, to);
        assert_eq!(gfam.to_bits(), rfam.to_bits(), "fam h #{idx}");
        assert_eq!(ggam.map(f32::to_bits), rgam.map(f32::to_bits), "fam g #{idx}");

        let gride = lg_plain.ride_gradient(p, gf);
        let rride = reference::ride_gradient(&grid, Some(&surfaces), p, rf);
        assert_eq!(gride.map(f32::to_bits), rride.map(f32::to_bits), "ride #{idx}");

        let (gft, gfr, gftilt) = lg_plain.floor_and_tilt(p);
        let (rft, rfr, rftilt) = reference::floor_and_tilt(&grid, Some(&surfaces), p);
        assert_eq!(gft.to_bits(), rft.to_bits());
        assert_eq!(gfr.map(f32::to_bits), rfr.map(f32::to_bits));
        assert_eq!(gftilt.map(f32::to_bits), rftilt.map(f32::to_bits));

        let (gftm, gfrm, gftiltm) = lg_plain.floor_and_tilt_after_motion(p, to);
        let (rftm, rfrm, rftiltm) = reference::floor_and_tilt_after_motion(&grid, Some(&surfaces), p, to);
        assert_eq!(gftm.to_bits(), rftm.to_bits());
        assert_eq!(gfrm.map(f32::to_bits), rfrm.map(f32::to_bits));
        assert_eq!(gftiltm.map(f32::to_bits), rftiltm.map(f32::to_bits));

        let (gvf, gvc) = lg_plain.view_span(p, 2.0);
        let (rvf, rvc) = reference::view_span(&grid, Some(&surfaces), p[0], p[1], p[2]);
        assert_eq!(gvf.to_bits(), rvf.to_bits(), "view_span f #{idx}");
        assert_eq!(gvc.map(f32::to_bits), rvc.map(f32::to_bits), "view_span c #{idx}");

        // Displaced terrain carry (12k cases).
        let dh_got = lg_disp.floor_hit(p);
        let dh_ref = reference::floor_hit(&displaced, &surfaces, p);
        assert_eq!(
            dh_got.height.to_bits(),
            dh_ref.height.to_bits(),
            "disp floor_hit #{idx}"
        );
        assert_eq!(dh_got.normal.map(f32::to_bits), dh_ref.normal.map(f32::to_bits));
        assert_eq!(dh_got.terrain, dh_ref.terrain);

        // Terrain-only mode (every 4th case).
        if idx.is_multiple_of(4) {
            let (nf, ng, nt) = lg_none.floor_and_tilt(p);
            let (rnf, rng_g, rnt) = reference::floor_and_tilt(&grid, None, p);
            assert_eq!(nf.to_bits(), rnf.to_bits());
            assert_eq!(ng.map(f32::to_bits), rng_g.map(f32::to_bits));
            assert_eq!(nt.map(f32::to_bits), rnt.map(f32::to_bits));
            let (nvf, nvc) = lg_none.view_span(p, 2.0);
            let (rnvf, rnvc) = reference::view_span(&grid, None, p[0], p[1], p[2]);
            assert_eq!(nvf.to_bits(), rnvf.to_bits());
            assert_eq!(nvc.map(f32::to_bits), rnvc.map(f32::to_bits));
        }
    }
}

#[test]
fn layered_floor_ride_motion_and_view_span_match_reference_to_the_bit() {
    check_layered_against_reference(reference_policy());
}

#[test]
fn layered_floor_ride_motion_and_view_span_match_reference_under_regia_defaults() {
    // No floor of this scene lies 999 m or more below a query point, so the selection's own
    // free-fall result gives the same bits as the reference's height sentinel.
    check_layered_against_reference(LayeredPolicy::REGIA);
}

#[test]
fn solid_entry_terrain_entry_terrain_ray_and_sphere_entry_match_reference_to_the_bit() {
    let params = partner_layered_fixture();
    let ray_params = partner_ray_fixture();
    let grid = build_oracle_terrain(0x0504);
    let surfaces = build_oracle_surfaces(0x0505, params);
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);

    let mut rng = Rng::new(0x0506);
    for idx in 0..12_000usize {
        let p0 = [
            rng.f32() * 340.0 - 170.0,
            rng.f32() * 140.0 - 20.0,
            rng.f32() * 340.0 - 170.0,
        ];
        let d = [
            rng.f32() * 200.0 - 100.0,
            rng.f32() * 120.0 - 60.0,
            rng.f32() * 200.0 - 100.0,
        ];

        // solid_entry (12k cases).
        let gs = ground.solid_entry(p0, d);
        let rs = reference::solid_entry(&grid, &surfaces, p0, d);
        assert_eq!(gs.map(f32::to_bits), rs.map(f32::to_bits), "solid_entry #{idx}");

        // terrain_entry with grid and without grid (12k cases).
        let gt = terrain_entry(Some(&grid), p0, d, ray_params);
        let rt = reference::terrain_entry(Some(&grid), p0, d);
        assert_eq!(gt.map(f32::to_bits), rt.map(f32::to_bits), "terrain_entry #{idx}");

        if idx.is_multiple_of(3) {
            let gf = terrain_entry::<HeightGrid>(None, p0, d, ray_params);
            let rf = reference::terrain_entry::<HeightGrid>(None, p0, d);
            assert_eq!(
                gf.map(f32::to_bits),
                rf.map(f32::to_bits),
                "flat terrain_entry #{idx}"
            );
        }

        // terrain_ray (both layered and height-only, 12k cases).
        let range = rng.f32() * 260.0 - 10.0;
        let gtr = ground.terrain_ray(p0, d, range);
        let rtr = reference::terrain_ray(Some(&grid), Some(&surfaces), p0, d, range);
        assert_eq!(
            gtr.map(|(dist, pt)| (dist.to_bits(), pt.map(f32::to_bits))),
            rtr.map(|(dist, pt)| (dist.to_bits(), pt.map(f32::to_bits))),
            "terrain_ray layered #{idx}"
        );
        let gtrh = terrain_ray_height(Some(&grid), p0, d, range, ray_params);
        let rtrh = reference::terrain_ray(Some(&grid), None, p0, d, range);
        assert_eq!(
            gtrh.map(|(dist, pt)| (dist.to_bits(), pt.map(f32::to_bits))),
            rtrh.map(|(dist, pt)| (dist.to_bits(), pt.map(f32::to_bits))),
            "terrain_ray height #{idx}"
        );

        // sphere_entry and shape_entry (12k cases).
        let centre = [
            rng.f32() * 340.0 - 170.0,
            rng.f32() * 140.0 - 20.0,
            rng.f32() * 340.0 - 170.0,
        ];
        let radius = rng.f32() * 50.0 - 10.0;
        let pad = rng.f32() * 10.0;
        let gse = sphere_entry(p0, d, centre, radius);
        let rse = reference::sphere_entry(p0, d, centre, radius);
        assert_eq!(
            gse.map(f32::to_bits),
            rse.map(f32::to_bits),
            "sphere_entry #{idx}"
        );

        let sph = EntrySphere { centre, radius };
        let gsh = shape_entry(&sph, p0, d, pad);
        let rsh = reference::sphere_entry(p0, d, centre, radius + pad);
        assert_eq!(gsh.map(f32::to_bits), rsh.map(f32::to_bits), "shape_entry #{idx}");
    }
}

#[test]
fn segment_grid_matches_reference_to_the_bit() {
    let mut rng = Rng::new(0x0507);
    let mut reg_grid = SegmentGrid::new(partner_segment_grid_fixture());
    let mut ref_grid = reference::RefShotGrid::default();
    let mut phase = SegmentGridPhase::new(partner_segment_grid_fixture());
    phase.open();
    let mut scratch = Vec::new();
    let mut phase_scratch = Vec::new();

    // 20 random layouts x 600 queries = 12,000 cases.
    for round in 0..20u64 {
        let count = 80 + (round as usize * 17) % 160;
        let mut raw_items = Vec::with_capacity(count);
        let mut reg_items = Vec::with_capacity(count);
        for i in 0..count {
            let slot = (i as u32) * 3 + (round as u32 % 5);
            let x = if i == 3 && round.is_multiple_of(4) {
                f32::NAN
            } else {
                rng.f32() * 10_000.0 - 5_000.0
            };
            let z = rng.f32() * 10_000.0 - 5_000.0;
            let reach = match i {
                0 => 800.0,
                1 => -25.0,
                2 => 0.0,
                _ => rng.f32() * 45.0,
            };
            raw_items.push((slot, x, z, reach));
            reg_items.push(SegmentGridItem { slot, x, z, reach });
        }
        ref_grid.build(&raw_items);
        reg_grid.build(round + 1, reg_items.iter().copied());
        phase.invalidate();

        for q in 0..600usize {
            let p0 = [
                if q == 0 {
                    f32::INFINITY
                } else {
                    rng.f32() * 11_000.0 - 5_500.0
                },
                rng.f32() * 30.0,
                rng.f32() * 11_000.0 - 5_500.0,
            ];
            let len = if q.is_multiple_of(15) {
                4_000.0
            } else {
                rng.f32() * 150.0
            };
            let d = [
                (rng.f32() * 2.0 - 1.0) * len,
                rng.f32() * 10.0 - 5.0,
                (rng.f32() * 2.0 - 1.0) * len,
            ];
            let pad = if q.is_multiple_of(5) { 80.0 } else { 1.5 };

            let got = reg_grid.query(p0, d, pad, &mut scratch).map(<[u32]>::to_vec);
            let want = ref_grid.query(p0, d, pad).map(<[u32]>::to_vec);
            assert_eq!(got, want, "round {round} q {q}");

            let pgot = phase
                .query(
                    round + 1,
                    || reg_items.iter().copied(),
                    p0,
                    d,
                    pad,
                    &mut phase_scratch,
                )
                .map(<[u32]>::to_vec);
            assert_eq!(pgot, want, "phase round {round} q {q}");
        }
    }
}
