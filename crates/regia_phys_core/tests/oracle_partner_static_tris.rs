// SPDX-License-Identifier: MPL-2.0
//! Differential oracle for `geom::tris` and `geom::poly2`: runs a verbatim test-only reference copy
//! beside the parameterized Regia types with `partner_fixture()` on seeded random soups, holes,
//! mesh classes and placements, asserting `to_bits` equality on every output (at least 10k cases per
//! function).

mod pcg;
mod pcg_range;

use pcg::Rng;
use pcg_range::RangeDraw;
use regia_phys_core::geom::poly2::{
    clip_slab, closest_xz, orient, point_segment_distance, polygon_contains, ride_axis, segment_distance,
    segment_polygon_distance,
};
use regia_phys_core::geom::tris::{
    LayeredGroundParams, MeshGroundParams, MeshGroundSet, PlacedTriangles, StaticTriSet, SurfaceLimits,
    area2, extend_placement_key, outward_ny,
};

fn partner_fixture() -> LayeredGroundParams {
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

fn partner_mesh_fixture() -> MeshGroundParams {
    MeshGroundParams {
        floor_ny: 0.7_f32 + 0.02_f32,
        max_classes: 256,
        max_class_floors: 4096,
        max_class_walls: 16_384,
        max_class_extent: 4096.0,
        max_placed_floors: 1 << 18,
        max_placed_walls: 1 << 18,
    }
}

/// Verbatim test-only reference copy (`#[expect]`: keeps std float calls as written so the engine's
/// portable forms are proven bit-identical).
#[expect(
    clippy::disallowed_methods,
    reason = "the reference copy keeps std float calls as written"
)]
mod reference {
    pub const WALKABLE_NY: f32 = 0.7;
    pub const RIDE_BASE: f32 = 2.0;
    pub const RIDE_KINK: f32 = 0.75;
    pub const RIDE_FALL: f32 = 500.0;
    pub const SURFACE_CELL: f32 = 8.0;
    pub const MAX_SURFACE_TRIANGLES: usize = 1 << 20;
    pub const MAX_SURFACE_CELLS: usize = 1 << 20;
    pub const MAX_SURFACE_REFERENCES: usize = 1 << 22;
    pub const EDGE_SLACK: f32 = 1e-5;
    pub const OBJECT_FLOOR_NY: f32 = WALKABLE_NY + 0.02;
    pub const MAX_OBJECT_GROUND_CLASSES: usize = 256;
    pub const MAX_CLASS_GROUND_TRIANGLES: usize = 4096;
    pub const MAX_CLASS_WALL_TRIANGLES: usize = 16_384;
    pub const MAX_CLASS_EXTENT: f32 = 4096.0;

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Vec3 {
        pub x: f32,
        pub y: f32,
        pub z: f32,
    }

    impl Vec3 {
        pub fn new(x: f32, y: f32, z: f32) -> Self {
            Self { x, y, z }
        }
    }

    #[derive(Clone, Copy, Debug)]
    pub struct Mat3 {
        pub right: Vec3,
        pub up: Vec3,
        pub front: Vec3,
    }

    #[derive(Clone, Copy, Debug)]
    pub struct Transform {
        pub position: Vec3,
        pub rotation: Mat3,
    }

    pub fn v3(p: [f32; 3]) -> Vec3 {
        Vec3::new(p[0], p[1], p[2])
    }

    pub fn add(a: Vec3, b: Vec3) -> Vec3 {
        Vec3::new(a.x + b.x, a.y + b.y, a.z + b.z)
    }

    pub fn sub(a: Vec3, b: Vec3) -> Vec3 {
        Vec3::new(a.x - b.x, a.y - b.y, a.z - b.z)
    }

    pub fn scale(a: Vec3, s: f32) -> Vec3 {
        Vec3::new(a.x * s, a.y * s, a.z * s)
    }

    pub fn dot(a: Vec3, b: Vec3) -> f32 {
        a.x * b.x + a.y * b.y + a.z * b.z
    }

    pub fn cross(a: Vec3, b: Vec3) -> Vec3 {
        Vec3::new(
            a.y * b.z - a.z * b.y,
            a.z * b.x - a.x * b.z,
            a.x * b.y - a.y * b.x,
        )
    }

    pub fn fnv1a_extend(mut hash: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    pub struct Tri {
        pub a: Vec3,
        pub b: Vec3,
        pub c: Vec3,
        pub n: Vec3,
        pub walkable: bool,
        pub floor: bool,
        pub lo: [f32; 3],
        pub hi: [f32; 3],
    }

    pub struct HolePoly {
        pub pts: Vec<[f32; 2]>,
        pub lo: [f32; 2],
        pub hi: [f32; 2],
    }

    pub struct GroundSurfaces {
        pub tris: Vec<Tri>,
        pub holes: Vec<HolePoly>,
        pub x0: f32,
        pub z0: f32,
        pub nx: usize,
        pub nz: usize,
        pub start: Vec<u32>,
        pub items: Vec<u32>,
        pub low_y: f32,
        pub fingerprint: u64,
    }

    pub fn polygon_contains(pts: &[[f32; 2]], x: f32, z: f32) -> bool {
        let mut inside = false;
        let mut j = pts.len() - 1;
        for i in 0..pts.len() {
            let (pi, pj) = (pts[i], pts[j]);
            if (pi[1] > z) != (pj[1] > z) {
                let cross_x = pi[0] + (pj[0] - pi[0]) * (z - pi[1]) / (pj[1] - pi[1]);
                if x < cross_x {
                    inside = !inside;
                }
            }
            j = i;
        }
        inside
    }

    impl GroundSurfaces {
        pub fn build(
            triangles: &[[[f32; 3]; 3]],
            solid: &[[[f32; 3]; 3]],
            holes: &[Vec<[f32; 2]>],
        ) -> Result<Self, ()> {
            if triangles.len() + solid.len() > MAX_SURFACE_TRIANGLES {
                return Err(());
            }
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mut tris = Vec::with_capacity(triangles.len() + solid.len());
            let given = triangles
                .iter()
                .map(|t| (t, true))
                .chain(solid.iter().map(|t| (t, false)));
            for (t, can_floor) in given {
                if !t.iter().flatten().all(|v| v.is_finite()) {
                    return Err(());
                }
                for v in t.iter().flatten() {
                    h = fnv1a_extend(h, &v.to_bits().to_le_bytes());
                }
                let (a, b, c) = (v3(t[0]), v3(t[1]), v3(t[2]));
                let n = cross(sub(b, a), sub(c, a));
                let len = dot(n, n).sqrt();
                if len.is_nan() || len <= 1e-9 {
                    continue;
                }
                let n = scale(n, 1.0 / len);
                let mut lo = [f32::MAX; 3];
                let mut hi = [f32::MIN; 3];
                for p in t {
                    for i in 0..3 {
                        lo[i] = lo[i].min(p[i]);
                        hi[i] = hi[i].max(p[i]);
                    }
                }
                let walkable = if can_floor {
                    n.y.abs() >= WALKABLE_NY
                } else {
                    n.y <= -WALKABLE_NY
                };
                tris.push(Tri {
                    a,
                    b,
                    c,
                    n,
                    walkable,
                    floor: can_floor && walkable,
                    lo,
                    hi,
                });
            }
            h = fnv1a_extend(h, &(holes.len() as u64).to_le_bytes());
            let mut polys = Vec::with_capacity(holes.len());
            for p in holes {
                if p.len() < 3 || !p.iter().flatten().all(|v| v.is_finite()) {
                    return Err(());
                }
                let mut lo = [f32::MAX; 2];
                let mut hi = [f32::MIN; 2];
                h = fnv1a_extend(h, &(p.len() as u64).to_le_bytes());
                for q in p {
                    for k in 0..2 {
                        lo[k] = lo[k].min(q[k]);
                        hi[k] = hi[k].max(q[k]);
                        h = fnv1a_extend(h, &q[k].to_bits().to_le_bytes());
                    }
                }
                polys.push(HolePoly {
                    pts: p.clone(),
                    lo,
                    hi,
                });
            }
            let (mut x0, mut z0, mut x1, mut z1) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            let mut low_y = f32::MAX;
            for (i, t) in tris.iter().enumerate() {
                if i == 0 {
                    (x0, z0, x1, z1) = (t.lo[0], t.lo[2], t.hi[0], t.hi[2]);
                }
                x0 = x0.min(t.lo[0]);
                z0 = z0.min(t.lo[2]);
                x1 = x1.max(t.hi[0]);
                z1 = z1.max(t.hi[2]);
                low_y = low_y.min(t.lo[1]);
            }
            let nx = (((x1 - x0) / SURFACE_CELL) as usize)
                .saturating_add(1)
                .min(1 << 14);
            let nz = (((z1 - z0) / SURFACE_CELL) as usize)
                .saturating_add(1)
                .min(1 << 14);
            let cells = nx.checked_mul(nz).filter(|n| *n <= MAX_SURFACE_CELLS).ok_or(())?;
            let mut s = GroundSurfaces {
                tris,
                holes: polys,
                x0,
                z0,
                nx,
                nz,
                start: Vec::new(),
                items: Vec::new(),
                low_y,
                fingerprint: h,
            };
            let mut references = 0usize;
            for t in &s.tris {
                let (cx0, cz0) = s.cell(t.lo[0], t.lo[2]);
                let (cx1, cz1) = s.cell(t.hi[0], t.hi[2]);
                let count = (cx1 - cx0 + 1) * (cz1 - cz0 + 1);
                references = references
                    .checked_add(count)
                    .filter(|n| *n <= MAX_SURFACE_REFERENCES)
                    .ok_or(())?;
            }
            let mut pairs: Vec<(u32, u32)> = Vec::with_capacity(references);
            for (i, t) in s.tris.iter().enumerate() {
                let (cx0, cz0) = s.cell(t.lo[0], t.lo[2]);
                let (cx1, cz1) = s.cell(t.hi[0], t.hi[2]);
                for cz in cz0..=cz1 {
                    for cx in cx0..=cx1 {
                        pairs.push(((cz * s.nx + cx) as u32, i as u32));
                    }
                }
            }
            pairs.sort_unstable();
            s.start = vec![0; cells + 1];
            for &(c, _) in &pairs {
                s.start[c as usize + 1] += 1;
            }
            for c in 0..cells {
                s.start[c + 1] += s.start[c];
            }
            s.items = pairs.into_iter().map(|(_, i)| i).collect();
            Ok(s)
        }

        pub fn merged_with_holes(
            &self,
            extra: &[[[f32; 3]; 3]],
            walls: &[[[f32; 3]; 3]],
            extra_holes: &[Vec<[f32; 2]>],
        ) -> Result<GroundSurfaces, ()> {
            let corners = |t: &Tri| {
                [
                    [t.a.x, t.a.y, t.a.z],
                    [t.b.x, t.b.y, t.b.z],
                    [t.c.x, t.c.y, t.c.z],
                ]
            };
            let solid_of = |t: &&Tri| t.walkable && !t.floor;
            let mut tris: Vec<[[f32; 3]; 3]> = Vec::with_capacity(self.tris.len() + extra.len());
            tris.extend(self.tris.iter().filter(|t| !solid_of(t)).map(corners));
            tris.extend_from_slice(extra);
            let mut solid: Vec<[[f32; 3]; 3]> = Vec::with_capacity(walls.len());
            solid.extend(self.tris.iter().filter(solid_of).map(corners));
            solid.extend_from_slice(walls);
            let mut holes: Vec<Vec<[f32; 2]>> = self.holes.iter().map(|h| h.pts.clone()).collect();
            holes.extend(extra_holes.iter().cloned());
            let mut s = GroundSurfaces::build(&tris, &solid, &holes)?;
            s.fingerprint = self.fingerprint;
            Ok(s)
        }

        pub fn same_query_grid(&self, previous: &Self) -> bool {
            self.x0.to_bits() == previous.x0.to_bits()
                && self.z0.to_bits() == previous.z0.to_bits()
                && self.nx == previous.nx
                && self.nz == previous.nz
        }

        pub fn changed_bounds(&self, previous: &Self) -> Vec<([f32; 2], [f32; 2])> {
            fn key(t: &Tri) -> [u32; 10] {
                [
                    t.a.x.to_bits(),
                    t.a.y.to_bits(),
                    t.a.z.to_bits(),
                    t.b.x.to_bits(),
                    t.b.y.to_bits(),
                    t.b.z.to_bits(),
                    t.c.x.to_bits(),
                    t.c.y.to_bits(),
                    t.c.z.to_bits(),
                    u32::from(t.floor),
                ]
            }
            let mut old: Vec<_> = previous.tris.iter().map(|t| (key(t), t)).collect();
            let mut new: Vec<_> = self.tris.iter().map(|t| (key(t), t)).collect();
            old.sort_unstable_by_key(|t| t.0);
            new.sort_unstable_by_key(|t| t.0);
            let bounded_grid = |s: &Self| {
                [
                    s.x0,
                    s.z0,
                    s.x0 + s.nx as f32 * SURFACE_CELL,
                    s.z0 + s.nz as f32 * SURFACE_CELL,
                ]
                .iter()
                .all(|v| v.abs() <= 1e6 + SURFACE_CELL)
            };
            let bounded_queries = bounded_grid(self) && bounded_grid(previous);
            let redundant = |t: &Tri| {
                !t.floor
                    || bounded_queries
                        && [t.a, t.b, t.c]
                            .iter()
                            .all(|p| [p.x, p.y, p.z].iter().all(|v| v.abs() <= 1e6))
            };
            old.dedup_by(|a, b| a.0 == b.0 && redundant(a.1));
            new.dedup_by(|a, b| a.0 == b.0 && redundant(a.1));
            let mut bounds = Vec::new();
            let (mut i, mut j) = (0, 0);
            while i < old.len() || j < new.len() {
                let changed = match (old.get(i), new.get(j)) {
                    (Some(a), Some(b)) if a.0 == b.0 => {
                        i += 1;
                        j += 1;
                        continue;
                    }
                    (Some(a), Some(b)) if a.0 < b.0 => {
                        i += 1;
                        a.1
                    }
                    (Some(a), None) => {
                        i += 1;
                        a.1
                    }
                    (_, Some(b)) => {
                        j += 1;
                        b.1
                    }
                    (None, None) => break,
                };
                bounds.push(([changed.lo[0], changed.lo[2]], [changed.hi[0], changed.hi[2]]));
            }
            if !self.same_query_grid(previous) {
                for t in &previous.tris {
                    bounds.extend([
                        ([t.lo[0], t.lo[2]], [t.lo[0], t.hi[2]]),
                        ([t.hi[0], t.lo[2]], [t.hi[0], t.hi[2]]),
                        ([t.lo[0], t.lo[2]], [t.hi[0], t.lo[2]]),
                        ([t.lo[0], t.hi[2]], [t.hi[0], t.hi[2]]),
                    ]);
                }
            }
            let hole_keys = |s: &Self| {
                s.holes
                    .iter()
                    .map(|h| {
                        h.pts
                            .iter()
                            .map(|p| [p[0].to_bits(), p[1].to_bits()])
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            if hole_keys(self) != hole_keys(previous) {
                bounds.extend(previous.holes.iter().chain(&self.holes).map(|h| (h.lo, h.hi)));
            }
            bounds
        }

        pub fn in_hole(&self, x: f32, z: f32) -> bool {
            self.holes.iter().any(|h| {
                x >= h.lo[0] && x <= h.hi[0] && z >= h.lo[1] && z <= h.hi[1] && polygon_contains(&h.pts, x, z)
            })
        }

        fn cell(&self, x: f32, z: f32) -> (usize, usize) {
            let cx = ((x - self.x0) / SURFACE_CELL).max(0.0) as usize;
            let cz = ((z - self.z0) / SURFACE_CELL).max(0.0) as usize;
            (cx.min(self.nx - 1), cz.min(self.nz - 1))
        }

        fn outside(&self, x: f32, z: f32) -> bool {
            self.tris.is_empty()
                || x < self.x0
                || z < self.z0
                || x > self.x0 + self.nx as f32 * SURFACE_CELL
                || z > self.z0 + self.nz as f32 * SURFACE_CELL
        }

        fn at(&self, x: f32, z: f32) -> &[u32] {
            if self.outside(x, z) {
                return &[];
            }
            let (cx, cz) = self.cell(x, z);
            let c = cz * self.nx + cx;
            &self.items[self.start[c] as usize..self.start[c + 1] as usize]
        }

        pub fn within(&self, x0: f32, z0: f32, x1: f32, z1: f32, out: &mut Vec<u32>) {
            out.clear();
            if self.tris.is_empty()
                || x1 < self.x0
                || z1 < self.z0
                || x0 > self.x0 + self.nx as f32 * SURFACE_CELL
                || z0 > self.z0 + self.nz as f32 * SURFACE_CELL
            {
                return;
            }
            let (cx0, cz0) = self.cell(x0, z0);
            let (cx1, cz1) = self.cell(x1, z1);
            for cz in cz0..=cz1 {
                for cx in cx0..=cx1 {
                    let c = cz * self.nx + cx;
                    out.extend_from_slice(&self.items[self.start[c] as usize..self.start[c + 1] as usize]);
                }
            }
            out.sort_unstable();
            out.dedup();
        }

        fn any_within(&self, x0: f32, z0: f32, x1: f32, z1: f32, mut test: impl FnMut(&Tri) -> bool) -> bool {
            if self.tris.is_empty()
                || x1 < self.x0
                || z1 < self.z0
                || x0 > self.x0 + self.nx as f32 * SURFACE_CELL
                || z0 > self.z0 + self.nz as f32 * SURFACE_CELL
            {
                return false;
            }
            let (cx0, cz0) = self.cell(x0, z0);
            let (cx1, cz1) = self.cell(x1, z1);
            for cz in cz0..=cz1 {
                for cx in cx0..=cx1 {
                    let c = cz * self.nx + cx;
                    for &i in &self.items[self.start[c] as usize..self.start[c + 1] as usize] {
                        if test(&self.tris[i as usize]) {
                            return true;
                        }
                    }
                }
            }
            false
        }

        fn height_on(t: &Tri, x: f32, z: f32) -> Option<f32> {
            let det = (t.b.x - t.a.x) * (t.c.z - t.a.z) - (t.c.x - t.a.x) * (t.b.z - t.a.z);
            if det.abs() < 1e-9 {
                return None;
            }
            let la = ((t.b.x - x) * (t.c.z - z) - (t.c.x - x) * (t.b.z - z)) / det;
            let lb = ((t.c.x - x) * (t.a.z - z) - (t.a.x - x) * (t.c.z - z)) / det;
            let lc = 1.0 - la - lb;
            if la < -EDGE_SLACK || lb < -EDGE_SLACK || lc < -EDGE_SLACK {
                return None;
            }
            Some(la * t.a.y + lb * t.b.y + lc * t.c.y)
        }

        pub fn highest_floor(&self, x: f32, z: f32, reach: f32) -> Option<(f32, Vec3)> {
            let mut best: Option<(f32, Vec3)> = None;
            for &i in self.at(x, z) {
                let t = &self.tris[i as usize];
                if !t.floor || t.lo[1] > reach {
                    continue;
                }
                if let Some(h) = Self::height_on(t, x, z)
                    && h <= reach
                    && best.is_none_or(|b| h > b.0)
                {
                    let n = if t.n.y < 0.0 { scale(t.n, -1.0) } else { t.n };
                    best = Some((h, n));
                }
            }
            best
        }

        pub fn standing_floor(&self, x: f32, z: f32, reach: f32) -> Option<f32> {
            let mut best: Option<f32> = None;
            for &i in self.at(x, z) {
                let t = &self.tris[i as usize];
                if !t.floor || t.n.y <= 0.0 || t.lo[1] > reach {
                    continue;
                }
                if let Some(h) = Self::height_on(t, x, z)
                    && h <= reach
                    && best.is_none_or(|b| h > b)
                {
                    best = Some(h);
                }
            }
            best
        }

        pub fn overhead(&self, x: f32, z: f32, y: f32, reach: f32) -> Option<f32> {
            let (lo, hi) = (y + 0.25, y + reach);
            let mut best: Option<f32> = None;
            for &i in self.at(x, z) {
                let t = &self.tris[i as usize];
                let roof = t.floor || (t.walkable && t.n.y < 0.0);
                if !roof || t.hi[1] < lo || t.lo[1] > hi {
                    continue;
                }
                if let Some(h) = Self::height_on(t, x, z)
                    && h > lo
                    && h <= hi
                    && best.is_none_or(|b| h < b)
                {
                    best = Some(h);
                }
            }
            best
        }

        pub fn segment_hit(&self, p0: Vec3, d: Vec3, scratch: &mut Vec<u32>) -> Option<f32> {
            let p1 = add(p0, d);
            self.within(
                p0.x.min(p1.x),
                p0.z.min(p1.z),
                p0.x.max(p1.x),
                p0.z.max(p1.z),
                scratch,
            );
            let mut best: Option<f32> = None;
            for &i in scratch.iter() {
                let t = &self.tris[i as usize];
                let (lo_y, hi_y) = (p0.y.min(p1.y), p0.y.max(p1.y));
                if t.hi[1] < lo_y || t.lo[1] > hi_y {
                    continue;
                }
                let (e1, e2) = (sub(t.b, t.a), sub(t.c, t.a));
                let pv = cross(d, e2);
                let det = dot(e1, pv);
                if det.abs() < 1e-12 {
                    continue;
                }
                let inv = 1.0 / det;
                let tv = sub(p0, t.a);
                let u = dot(tv, pv) * inv;
                if !(0.0..=1.0).contains(&u) {
                    continue;
                }
                let qv = cross(tv, e1);
                let v = dot(d, qv) * inv;
                if v < 0.0 || u + v > 1.0 {
                    continue;
                }
                let s = dot(e2, qv) * inv;
                if (0.0..=1.0).contains(&s) && best.is_none_or(|b| s < b) {
                    best = Some(s);
                }
            }
            best
        }

        pub fn footprints(&self) -> Vec<([f32; 2], [f32; 2])> {
            let tris = self.tris.iter().map(|t| ([t.lo[0], t.lo[2]], [t.hi[0], t.hi[2]]));
            tris.chain(self.holes.iter().map(|h| (h.lo, h.hi))).collect()
        }

        pub fn floors_at(&self, x: f32, z: f32, out: &mut Vec<f32>) {
            out.clear();
            for &i in self.at(x, z) {
                let t = &self.tris[i as usize];
                if t.floor
                    && let Some(h) = Self::height_on(t, x, z)
                {
                    out.push(h);
                }
            }
        }

        pub fn roof_near(&self, at: Vec3, height: f32, radius: f32) -> bool {
            self.any_within(at.x - radius, at.z - radius, at.x + radius, at.z + radius, |t| {
                if !(t.floor || (t.walkable && t.n.y < 0.0)) {
                    return false;
                }
                let poly = clip_slab(&[t.a, t.b, t.c], at.y + 0.25, at.y + height);
                poly.len() >= 2 && segment_polygon_distance(&poly, (at.x, at.z), (at.x, at.z)) < radius
            })
        }

        pub fn wall_near(&self, a: (f32, f32), b: (f32, f32), y0: f32, y1: f32, r: f32) -> bool {
            self.any_within(
                a.0.min(b.0) - r,
                a.1.min(b.1) - r,
                a.0.max(b.0) + r,
                a.1.max(b.1) + r,
                |t| {
                    if t.floor || t.hi[1] < y0 || t.lo[1] > y1 {
                        return false;
                    }
                    let poly = clip_slab(&[t.a, t.b, t.c], y0, y1);
                    poly.len() >= 2 && segment_polygon_distance(&poly, a, b) < r
                },
            )
        }
    }

    #[derive(Default)]
    pub struct SlabPolygon {
        pub points: [Vec3; 8],
        pub len: usize,
    }

    impl SlabPolygon {
        fn push(&mut self, point: Vec3) {
            self.points[self.len] = point;
            self.len += 1;
        }
    }

    impl std::ops::Deref for SlabPolygon {
        type Target = [Vec3];
        fn deref(&self) -> &Self::Target {
            &self.points[..self.len]
        }
    }

    pub fn clip_slab(poly: &[Vec3; 3], y0: f32, y1: f32) -> SlabPolygon {
        fn clip(pts: &[Vec3], keep: impl Fn(f32) -> f32) -> SlabPolygon {
            let mut out = SlabPolygon::default();
            for i in 0..pts.len() {
                let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
                let (da, db) = (keep(a.y), keep(b.y));
                if da >= 0.0 {
                    out.push(a);
                }
                if (da >= 0.0) != (db >= 0.0) {
                    let t = da / (da - db);
                    out.push(add(a, scale(sub(b, a), t)));
                }
            }
            out
        }
        let lower = clip(poly, |y| y - y0);
        if lower.is_empty() {
            return lower;
        }
        clip(&lower, |y| y1 - y)
    }

    fn polygon_contains_xz(pts: &[Vec3], x: f32, z: f32) -> bool {
        let mut inside = false;
        let mut j = pts.len() - 1;
        for i in 0..pts.len() {
            let (pi, pj) = (pts[i], pts[j]);
            if (pi.z > z) != (pj.z > z) {
                let cross_x = pi.x + (pj.x - pi.x) * (z - pi.z) / (pj.z - pi.z);
                if x < cross_x {
                    inside = !inside;
                }
            }
            j = i;
        }
        inside
    }

    pub fn closest_xz(poly: &[Vec3], x: f32, z: f32) -> (f32, (f32, f32)) {
        let mut area = 0.0;
        for i in 0..poly.len() {
            let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
            area += a.x * b.z - b.x * a.z;
        }
        if area.abs() > 1e-6 && polygon_contains_xz(poly, x, z) {
            return (0.0, (x, z));
        }
        let mut best = (f32::MAX, (x, z));
        for i in 0..poly.len() {
            let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
            let (ex, ez) = (b.x - a.x, b.z - a.z);
            let l2 = ex * ex + ez * ez;
            let t = if l2 > 0.0 {
                (((x - a.x) * ex + (z - a.z) * ez) / l2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let (qx, qz) = (a.x + ex * t, a.z + ez * t);
            let d = ((x - qx) * (x - qx) + (z - qz) * (z - qz)).sqrt();
            if d < best.0 {
                best = (d, (qx, qz));
            }
        }
        best
    }

    pub fn ride_axis(h0: f32, hp: f32, hm: f32, y: f32) -> f32 {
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

    pub fn orient(a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    }

    pub fn point_segment_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
        let (ex, ez) = (b.0 - a.0, b.1 - a.1);
        let l2 = ex * ex + ez * ez;
        let t = if l2 > 0.0 {
            (((p.0 - a.0) * ex + (p.1 - a.1) * ez) / l2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (qx, qz) = (a.0 + ex * t, a.1 + ez * t);
        ((p.0 - qx) * (p.0 - qx) + (p.1 - qz) * (p.1 - qz)).sqrt()
    }

    pub fn segment_distance(a: (f32, f32), b: (f32, f32), c: (f32, f32), d: (f32, f32)) -> f32 {
        let (d1, d2) = (orient(c, d, a), orient(c, d, b));
        let (d3, d4) = (orient(a, b, c), orient(a, b, d));
        if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
            && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
        {
            return 0.0;
        }
        point_segment_distance(a, c, d)
            .min(point_segment_distance(b, c, d))
            .min(point_segment_distance(c, a, b))
            .min(point_segment_distance(d, a, b))
    }

    pub fn segment_polygon_distance(poly: &[Vec3], a: (f32, f32), b: (f32, f32)) -> f32 {
        let mut best = closest_xz(poly, a.0, a.1).0;
        for i in 0..poly.len() {
            let (p, q) = (poly[i], poly[(i + 1) % poly.len()]);
            best = best.min(segment_distance(a, b, (p.x, p.z), (q.x, q.z)));
            if best <= 0.0 {
                break;
            }
        }
        best
    }

    type RawTri = [[f32; 3]; 3];

    struct Class {
        name: String,
        floors: Vec<RawTri>,
        walls: Vec<RawTri>,
    }

    pub struct ObjectGround {
        classes: Vec<Class>,
        pub fingerprint: u64,
    }

    #[derive(Default)]
    pub struct Placed {
        pub floors: Vec<RawTri>,
        pub walls: Vec<RawTri>,
    }

    impl ObjectGround {
        pub fn with_walls(classes: Vec<(String, Vec<RawTri>, Vec<RawTri>)>) -> Result<Self, ()> {
            if classes.len() > MAX_OBJECT_GROUND_CLASSES {
                return Err(());
            }
            let mut out: Vec<Class> = Vec::with_capacity(classes.len());
            for (name, floors, walls) in classes {
                let name = name.trim().to_ascii_lowercase();
                if floors.len() > MAX_CLASS_GROUND_TRIANGLES || walls.len() > MAX_CLASS_WALL_TRIANGLES {
                    return Err(());
                }
                let fine = |v: &f32| v.is_finite() && v.abs() <= MAX_CLASS_EXTENT;
                if !floors.iter().chain(&walls).flatten().flatten().all(fine) {
                    return Err(());
                }
                if name.is_empty() || out.iter().any(|c| c.name == name) {
                    continue;
                }
                let keep =
                    |t: Vec<RawTri>| -> Vec<RawTri> { t.into_iter().filter(|t| area2(t) > 1e-9).collect() };
                out.push(Class {
                    name,
                    floors: keep(floors),
                    walls: keep(walls),
                });
            }
            out.sort_by(|a, b| a.name.cmp(&b.name));
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            h = fnv1a_extend(h, b"object-ground/2");
            h = fnv1a_extend(h, &(out.len() as u64).to_le_bytes());
            for c in &out {
                h = fnv1a_extend(h, &(c.name.len() as u64).to_le_bytes());
                h = fnv1a_extend(h, c.name.as_bytes());
                for tris in [&c.floors, &c.walls] {
                    h = fnv1a_extend(h, &(tris.len() as u64).to_le_bytes());
                    for v in tris.iter().flatten().flatten() {
                        h = fnv1a_extend(h, &v.to_bits().to_le_bytes());
                    }
                }
            }
            Ok(ObjectGround {
                classes: out,
                fingerprint: h,
            })
        }

        pub fn index_of(&self, name: &str) -> Option<usize> {
            let key = name.trim().as_bytes();
            self.classes
                .binary_search_by(|c| c.name.bytes().cmp(key.iter().map(u8::to_ascii_lowercase)))
                .ok()
        }

        pub fn place(
            &self,
            index: usize,
            t: &Transform,
            floor_room: usize,
            wall_room: usize,
            out: &mut Placed,
        ) -> (usize, usize) {
            let r = &t.rotation;
            let at = |p: [f32; 3]| -> Vec3 {
                add(
                    t.position,
                    add(add(scale(r.right, p[0]), scale(r.up, p[1])), scale(r.front, p[2])),
                )
            };
            let mirror = dot(cross(r.right, r.up), r.front) < 0.0;
            let (mut floors, mut walls) = (0, 0);
            let class = &self.classes[index];
            for tri in class.floors.iter().chain(&class.walls) {
                let (a, b, c) = (at(tri[0]), at(tri[1]), at(tri[2]));
                let n = cross(sub(b, a), sub(c, a));
                let len = dot(n, n).sqrt();
                if len.is_nan() || len <= 1e-9 {
                    continue;
                }
                let up = if mirror { -n.y } else { n.y };
                let ny = up / len;
                let (a, b, c) = ([a.x, a.y, a.z], [b.x, b.y, b.z], [c.x, c.y, c.z]);
                if ny >= OBJECT_FLOOR_NY {
                    if floors < floor_room {
                        out.floors.push([a, b, c]);
                        floors += 1;
                    }
                } else if walls < wall_room {
                    out.walls.push(if mirror { [a, c, b] } else { [a, b, c] });
                    walls += 1;
                }
            }
            (floors, walls)
        }
    }

    pub fn outward_ny(t: &RawTri) -> f32 {
        let v = |p: [f32; 3]| Vec3::new(p[0], p[1], p[2]);
        let n = cross(sub(v(t[1]), v(t[0])), sub(v(t[2]), v(t[0])));
        let len = dot(n, n).sqrt();
        if len > 1e-9 { n.y / len } else { 0.0 }
    }

    pub fn area2(t: &RawTri) -> f32 {
        let v = |p: [f32; 3]| Vec3::new(p[0], p[1], p[2]);
        let n = cross(sub(v(t[1]), v(t[0])), sub(v(t[2]), v(t[0])));
        dot(n, n).sqrt()
    }

    pub fn extend_object_key(mut key: u64, index: u32, class: usize, t: &Transform) -> u64 {
        key = fnv1a_extend(key, &index.to_le_bytes());
        key = fnv1a_extend(key, &(class as u32).to_le_bytes());
        let r = &t.rotation;
        for v in [t.position, r.right, r.up, r.front] {
            for c in [v.x, v.y, v.z] {
                key = fnv1a_extend(key, &c.to_bits().to_le_bytes());
            }
        }
        key
    }
}

fn rand_f32(rng: &mut Rng, lo: f32, hi: f32) -> f32 {
    lo + rng.f32() * (hi - lo)
}

fn rand_tri(rng: &mut Rng, spread: f32) -> [[f32; 3]; 3] {
    let cx = rand_f32(rng, -spread, spread);
    let cy = rand_f32(rng, -20.0, 40.0);
    let cz = rand_f32(rng, -spread, spread);
    let mut pts = [[0.0f32; 3]; 3];
    for p in &mut pts {
        p[0] = cx + rand_f32(rng, -12.0, 12.0);
        p[1] = cy + rand_f32(rng, -10.0, 10.0);
        p[2] = cz + rand_f32(rng, -12.0, 12.0);
    }
    // Make about half of triangles roughly horizontal so floor/ceiling queries hit often.
    if rng.bool() {
        let base_y = pts[0][1];
        pts[1][1] = base_y + rand_f32(rng, -1.5, 1.5);
        pts[2][1] = base_y + rand_f32(rng, -1.5, 1.5);
    }
    pts
}

fn rand_hole(rng: &mut Rng, spread: f32) -> Vec<[f32; 2]> {
    let n = rng.range(3usize..7);
    let cx = rand_f32(rng, -spread, spread);
    let cz = rand_f32(rng, -spread, spread);
    (0..n)
        .map(|_| [cx + rand_f32(rng, -10.0, 10.0), cz + rand_f32(rng, -10.0, 10.0)])
        .collect()
}

fn opt_f32_bits(v: Option<f32>) -> Option<u32> {
    v.map(f32::to_bits)
}

#[test]
fn static_tri_set_queries_and_csr_match_reference_to_the_bit() {
    let params = partner_fixture();
    let mut rng = Rng::new(0x5354_4154_5452_0001);
    let soups = 40usize;
    let queries_per_soup = 300usize; // 40 * 300 = 12,000 cases per query!
    let mut total_cases = 0usize;

    let mut scr_a = Vec::new();
    let mut scr_b = Vec::new();
    let mut fl_a = Vec::new();
    let mut fl_b = Vec::new();

    for soup_idx in 0..soups {
        let n_tris = rng.range(1usize..45);
        let n_solid = rng.range(0usize..25);
        let n_holes = rng.range(0usize..6);
        let tris: Vec<_> = (0..n_tris).map(|_| rand_tri(&mut rng, 40.0)).collect();
        let solid: Vec<_> = (0..n_solid).map(|_| rand_tri(&mut rng, 40.0)).collect();
        let holes: Vec<_> = (0..n_holes).map(|_| rand_hole(&mut rng, 40.0)).collect();

        let eng = StaticTriSet::build(&tris, &solid, &holes, params).expect("engine build");
        let r = reference::GroundSurfaces::build(&tris, &solid, &holes).expect("ref build");

        assert_eq!(eng.fingerprint(), r.fingerprint, "soup {soup_idx} fingerprint");
        assert_eq!(eng.csr_starts(), r.start.as_slice(), "soup {soup_idx} csr starts");
        assert_eq!(eng.csr_items(), r.items.as_slice(), "soup {soup_idx} csr items");
        assert_eq!(eng.grid_dims(), (r.nx, r.nz), "soup {soup_idx} dims");
        assert_eq!(
            eng.grid_origin().map(f32::to_bits),
            [r.x0.to_bits(), r.z0.to_bits()],
            "soup {soup_idx} origin"
        );
        assert_eq!(eng.low_y().to_bits(), r.low_y.to_bits(), "soup {soup_idx} low_y");

        let fp_eng: Vec<_> = eng
            .footprints()
            .into_iter()
            .map(|(lo, hi)| (lo.map(f32::to_bits), hi.map(f32::to_bits)))
            .collect();
        let fp_ref: Vec<_> = r
            .footprints()
            .into_iter()
            .map(|(lo, hi)| (lo.map(f32::to_bits), hi.map(f32::to_bits)))
            .collect();
        assert_eq!(fp_eng, fp_ref, "soup {soup_idx} footprints");

        // Test merged_with_holes and changed_bounds against reference.
        let extra = [rand_tri(&mut rng, 45.0), rand_tri(&mut rng, 45.0)];
        let extra_walls = [rand_tri(&mut rng, 45.0)];
        let extra_holes = [rand_hole(&mut rng, 45.0)];
        let eng_m = eng
            .merged_with_holes(&extra, &extra_walls, &extra_holes)
            .expect("eng merge");
        let ref_m = r
            .merged_with_holes(&extra, &extra_walls, &extra_holes)
            .expect("ref merge");
        assert_eq!(eng_m.fingerprint(), ref_m.fingerprint);
        assert_eq!(eng_m.csr_starts(), ref_m.start.as_slice());
        assert_eq!(eng_m.csr_items(), ref_m.items.as_slice());
        assert_eq!(eng_m.same_query_grid(&eng), ref_m.same_query_grid(&r));
        let cb_eng: Vec<_> = eng_m
            .changed_bounds(&eng)
            .into_iter()
            .map(|(lo, hi)| (lo.map(f32::to_bits), hi.map(f32::to_bits)))
            .collect();
        let cb_ref: Vec<_> = ref_m
            .changed_bounds(&r)
            .into_iter()
            .map(|(lo, hi)| (lo.map(f32::to_bits), hi.map(f32::to_bits)))
            .collect();
        assert_eq!(cb_eng, cb_ref, "soup {soup_idx} changed_bounds");

        for q in 0..queries_per_soup {
            let x = rand_f32(&mut rng, -55.0, 55.0);
            let y = rand_f32(&mut rng, -25.0, 45.0);
            let z = rand_f32(&mut rng, -55.0, 55.0);
            let reach = rand_f32(&mut rng, -10.0, 60.0);

            assert_eq!(eng.in_hole(x, z), r.in_hole(x, z), "in_hole {soup_idx}/{q}");

            let hf_e = eng.highest_floor(x, z, reach);
            let hf_r = r.highest_floor(x, z, reach);
            assert_eq!(
                hf_e.map(|(h, n)| (h.to_bits(), n.map(f32::to_bits))),
                hf_r.map(|(h, n)| (h.to_bits(), [n.x.to_bits(), n.y.to_bits(), n.z.to_bits()])),
                "highest_floor {soup_idx}/{q}"
            );

            assert_eq!(
                opt_f32_bits(eng.standing_floor(x, z, reach)),
                opt_f32_bits(r.standing_floor(x, z, reach)),
                "standing_floor {soup_idx}/{q}"
            );

            let ov_reach = rand_f32(&mut rng, 1.0, 80.0);
            assert_eq!(
                opt_f32_bits(eng.overhead(x, z, y, ov_reach)),
                opt_f32_bits(r.overhead(x, z, y, ov_reach)),
                "overhead {soup_idx}/{q}"
            );

            eng.floors_at(x, z, &mut fl_a);
            r.floors_at(x, z, &mut fl_b);
            assert_eq!(
                fl_a.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                fl_b.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "floors_at {soup_idx}/{q}"
            );

            let dx = rand_f32(&mut rng, -30.0, 30.0);
            let dy = rand_f32(&mut rng, -30.0, 30.0);
            let dz = rand_f32(&mut rng, -30.0, 30.0);
            let sh_e = eng.segment_hit([x, y, z], [dx, dy, dz], &mut scr_a);
            let sh_r = r.segment_hit(
                reference::Vec3::new(x, y, z),
                reference::Vec3::new(dx, dy, dz),
                &mut scr_b,
            );
            assert_eq!(
                opt_f32_bits(sh_e),
                opt_f32_bits(sh_r),
                "segment_hit {soup_idx}/{q}"
            );

            let rad = rand_f32(&mut rng, 0.1, 6.0);
            let hgt = rand_f32(&mut rng, 0.5, 12.0);
            assert_eq!(
                eng.roof_near([x, y, z], hgt, rad),
                r.roof_near(reference::Vec3::new(x, y, z), hgt, rad),
                "roof_near {soup_idx}/{q}"
            );

            let px2 = x + rand_f32(&mut rng, -15.0, 15.0);
            let pz2 = z + rand_f32(&mut rng, -15.0, 15.0);
            let y1 = y + rand_f32(&mut rng, 0.1, 12.0);
            assert_eq!(
                eng.wall_near((x, z), (px2, pz2), y, y1, rad),
                r.wall_near((x, z), (px2, pz2), y, y1, rad),
                "wall_near {soup_idx}/{q}"
            );

            let x1 = x + rand_f32(&mut rng, 0.0, 20.0);
            let z1 = z + rand_f32(&mut rng, 0.0, 20.0);
            eng.within(x, z, x1, z1, &mut scr_a);
            r.within(x, z, x1, z1, &mut scr_b);
            assert_eq!(scr_a, scr_b, "within {soup_idx}/{q}");

            total_cases += 1;
        }
    }
    assert!(total_cases >= 10_000, "only ran {total_cases} cases");
}

#[test]
fn poly2_helpers_match_reference_to_the_bit() {
    let mut rng = Rng::new(0x504F_4C59_3230_0002);
    let cases = 12_000usize;
    for k in 0..cases {
        let tri = rand_tri(&mut rng, 20.0);
        let y0 = rand_f32(&mut rng, -25.0, 35.0);
        let y1 = y0 + rand_f32(&mut rng, 0.0, 15.0);
        let ref_tri = [
            reference::v3(tri[0]),
            reference::v3(tri[1]),
            reference::v3(tri[2]),
        ];

        let poly_e = clip_slab(&tri, y0, y1);
        let poly_r = reference::clip_slab(&ref_tri, y0, y1);
        assert_eq!(poly_e.len(), poly_r.len(), "clip_slab len {k}");
        for (pe, pr) in poly_e.iter().zip(poly_r.iter()) {
            assert_eq!(
                [pe[0].to_bits(), pe[1].to_bits(), pe[2].to_bits()],
                [pr.x.to_bits(), pr.y.to_bits(), pr.z.to_bits()],
                "clip_slab vertex {k}"
            );
        }

        let x = rand_f32(&mut rng, -30.0, 30.0);
        let z = rand_f32(&mut rng, -30.0, 30.0);
        let (de, (qxe, qze)) = closest_xz(&poly_e, x, z);
        let (dr, (qxr, qzr)) = reference::closest_xz(&poly_r, x, z);
        assert_eq!(
            [de.to_bits(), qxe.to_bits(), qze.to_bits()],
            [dr.to_bits(), qxr.to_bits(), qzr.to_bits()],
            "closest_xz {k}"
        );

        let a = (x, z);
        let b = (rand_f32(&mut rng, -30.0, 30.0), rand_f32(&mut rng, -30.0, 30.0));
        let c = (rand_f32(&mut rng, -30.0, 30.0), rand_f32(&mut rng, -30.0, 30.0));
        let d = (rand_f32(&mut rng, -30.0, 30.0), rand_f32(&mut rng, -30.0, 30.0));

        assert_eq!(orient(a, b, c).to_bits(), reference::orient(a, b, c).to_bits());
        assert_eq!(
            point_segment_distance(a, b, c).to_bits(),
            reference::point_segment_distance(a, b, c).to_bits()
        );
        assert_eq!(
            segment_distance(a, b, c, d).to_bits(),
            reference::segment_distance(a, b, c, d).to_bits()
        );
        assert_eq!(
            segment_polygon_distance(&poly_e, a, b).to_bits(),
            reference::segment_polygon_distance(&poly_r, a, b).to_bits()
        );

        let h0 = rand_f32(&mut rng, -10.0, 50.0);
        let hp = if k.is_multiple_of(13) {
            h0 - 600.0
        } else {
            h0 + rand_f32(&mut rng, -5.0, 5.0)
        };
        let hm = if k.is_multiple_of(17) {
            h0 - 600.0
        } else {
            h0 + rand_f32(&mut rng, -5.0, 5.0)
        };
        assert_eq!(
            ride_axis(h0, hp, hm, h0, 2.0, 0.75, 500.0).to_bits(),
            reference::ride_axis(h0, hp, hm, h0).to_bits(),
            "ride_axis {k}"
        );

        let poly2d = [
            [tri[0][0], tri[0][2]],
            [tri[1][0], tri[1][2]],
            [tri[2][0], tri[2][2]],
        ];
        assert_eq!(
            polygon_contains(&poly2d, x, z),
            reference::polygon_contains(&poly2d, x, z),
            "polygon_contains {k}"
        );
    }
}

#[test]
fn mesh_ground_set_matches_reference_to_the_bit() {
    let params = partner_mesh_fixture();
    let mut rng = Rng::new(0x4D45_5348_4752_0003);
    let sets = 50usize;
    let placements_per_set = 220usize; // 50 * 220 = 11,000 cases!
    let mut total_cases = 0usize;

    for s_idx in 0..sets {
        let n_classes = rng.range(1usize..8);
        let mut classes = Vec::with_capacity(n_classes);
        for c in 0..n_classes {
            let name = format!(" Class_{c} ");
            let nf = rng.range(1usize..10);
            let nw = rng.range(0usize..10);
            let floors: Vec<_> = (0..nf).map(|_| rand_tri(&mut rng, 15.0)).collect();
            let walls: Vec<_> = (0..nw).map(|_| rand_tri(&mut rng, 15.0)).collect();
            classes.push((name, floors, walls));
        }

        let eng = MeshGroundSet::with_walls_and_params(classes.clone(), params).expect("eng mg");
        let r = reference::ObjectGround::with_walls(classes).expect("ref mg");
        assert_eq!(eng.fingerprint(), r.fingerprint, "set {s_idx} fingerprint");

        for p_idx in 0..placements_per_set {
            let class_idx = rng.range(0usize..n_classes);
            let lookup = format!("class_{class_idx}");
            assert_eq!(eng.index_of(&lookup), r.index_of(&lookup));

            let pos = [
                rand_f32(&mut rng, -200.0, 200.0),
                rand_f32(&mut rng, -50.0, 50.0),
                rand_f32(&mut rng, -200.0, 200.0),
            ];
            let basis = [
                [
                    rand_f32(&mut rng, -2.0, 2.0),
                    rand_f32(&mut rng, -2.0, 2.0),
                    rand_f32(&mut rng, -2.0, 2.0),
                ],
                [
                    rand_f32(&mut rng, -2.0, 2.0),
                    rand_f32(&mut rng, -2.0, 2.0),
                    rand_f32(&mut rng, -2.0, 2.0),
                ],
                [
                    rand_f32(&mut rng, -2.0, 2.0),
                    rand_f32(&mut rng, -2.0, 2.0),
                    rand_f32(&mut rng, -2.0, 2.0),
                ],
            ];
            let tf = reference::Transform {
                position: reference::v3(pos),
                rotation: reference::Mat3 {
                    right: reference::v3(basis[0]),
                    up: reference::v3(basis[1]),
                    front: reference::v3(basis[2]),
                },
            };
            let f_room = rng.range(0usize..20);
            let w_room = rng.range(0usize..20);
            let mut out_e = PlacedTriangles::default();
            let mut out_r = reference::Placed::default();
            let c_e = eng.place(class_idx, pos, basis, f_room, w_room, &mut out_e);
            let c_r = r.place(class_idx, &tf, f_room, w_room, &mut out_r);
            assert_eq!(c_e, c_r, "place counts {s_idx}/{p_idx}");
            assert_eq!(out_e.floors.len(), out_r.floors.len());
            assert_eq!(out_e.walls.len(), out_r.walls.len());
            for (te, tr) in out_e.floors.iter().zip(out_r.floors.iter()) {
                for (ve, vr) in te.iter().zip(tr.iter()) {
                    assert_eq!(ve.map(f32::to_bits), vr.map(f32::to_bits));
                }
            }
            for (te, tr) in out_e.walls.iter().zip(out_r.walls.iter()) {
                for (ve, vr) in te.iter().zip(tr.iter()) {
                    assert_eq!(ve.map(f32::to_bits), vr.map(f32::to_bits));
                }
            }

            let seed_key = rng.next_u64();
            assert_eq!(
                extend_placement_key(seed_key, p_idx as u32, class_idx, pos, basis),
                reference::extend_object_key(seed_key, p_idx as u32, class_idx, &tf),
                "extend_placement_key {s_idx}/{p_idx}"
            );

            let tri = rand_tri(&mut rng, 10.0);
            assert_eq!(outward_ny(&tri).to_bits(), reference::outward_ny(&tri).to_bits());
            assert_eq!(area2(&tri).to_bits(), reference::area2(&tri).to_bits());

            total_cases += 1;
        }
    }
    assert!(total_cases >= 10_000, "only ran {total_cases} cases");
}

#[test]
fn seeded_draws_match_the_reference_vectors() {
    assert!(pcg::reference_vectors_hold());
    assert!(pcg_range::range_vectors_hold());
}
