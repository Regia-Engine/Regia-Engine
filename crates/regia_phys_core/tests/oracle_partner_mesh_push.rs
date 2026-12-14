// SPDX-License-Identifier: MPL-2.0
//! Differential oracle for `regia_phys_core::motion::mesh_push` (ADR-14467).
//!
//! Module `source` holds a verbatim test-only copy of the static surface set the mesh push runs on
//! (`build`, `within`, `height_on`, `clip_slab`, `closest_xz`) with `push_out` and `sweep_roofs`.
//! Every test feeds seeded scenes of floors, walkable ceilings, walls, downward roofs and random
//! solid triangles from `tests/support/rng.rs` (at least 10 000 cases per function) through both
//! `source` and `regia_phys_core::motion::mesh_push` on a `StaticTriSet` built with
//! [`partner_fixture`] parameters, and checks every output by `to_bits`.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet, SurfaceLimits};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::mesh_push::{push_out, sweep_roofs};
use rng::Rng;

/// Parameter fixture reproducing the reference surface set and mesh push bit for bit.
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

#[allow(dead_code, clippy::all, clippy::disallowed_methods)]
#[rustfmt::skip]
mod source {
    pub const WALKABLE_NY: f32 = 0.7;
    pub const SURFACE_CELL: f32 = 8.0;
    pub const MAX_SURFACE_TRIANGLES: usize = 1 << 20;
    pub const MAX_SURFACE_CELLS: usize = 1 << 20;
    pub const MAX_SURFACE_REFERENCES: usize = 1 << 22;
    pub const EDGE_SLACK: f32 = 1e-5;
    pub const STEP_UP: f32 = 1.0;
    pub const HEAD_CLEARANCE: f32 = 1.5;
    pub const WALL_FOOT: f32 = 0.5;
    pub const WALL_PASSES: usize = 2;
    pub const HEAD_SLOP: f32 = 1e-3;
    pub const ROOF_NORMAL_EPSILON: f32 = 1e-5;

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

        fn cell(&self, x: f32, z: f32) -> (usize, usize) {
            let cx = ((x - self.x0) / SURFACE_CELL).max(0.0) as usize;
            let cz = ((z - self.z0) / SURFACE_CELL).max(0.0) as usize;
            (cx.min(self.nx - 1), cz.min(self.nz - 1))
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

        pub fn push_out(&self, p: &mut Vec3, v: &mut Vec3, r: f32, floor_y: f32, scratch: &mut Vec<u32>) {
            self.within(p.x - r, p.z - r, p.x + r, p.z + r, scratch);
            for _ in 0..WALL_PASSES {
                for &i in scratch.iter() {
                    let t = &self.tris[i as usize];
                    if t.walkable {
                        let low = if t.floor { p.y + STEP_UP } else { p.y };
                        if let Some(h) = Self::height_on(t, p.x, p.z)
                            && h > low
                            && h < p.y + HEAD_CLEARANCE
                        {
                            p.y = (h - HEAD_CLEARANCE).max(floor_y);
                            v.y = v.y.min(0.0);
                        }
                        continue;
                    }
                    if t.hi[1] <= floor_y + STEP_UP + 1e-3 {
                        continue;
                    }
                    let (y0, y1) = (p.y - WALL_FOOT, p.y + HEAD_CLEARANCE);
                    if t.hi[1] < y0 || t.lo[1] >= y1 - HEAD_SLOP {
                        continue;
                    }
                    let poly = clip_slab(&[t.a, t.b, t.c], y0, y1);
                    if poly.len() < 2 {
                        continue;
                    }
                    let (dist, q) = closest_xz(&poly, p.x, p.z);
                    if dist >= r {
                        continue;
                    }
                    let (dx, dz) = if dist > 1e-5 {
                        ((p.x - q.0) / dist, (p.z - q.1) / dist)
                    } else {
                        let side = if dot(t.n, sub(*p, t.a)) < 0.0 { -1.0 } else { 1.0 };
                        let (hx, hz) = (t.n.x * side, t.n.z * side);
                        let hl = (hx * hx + hz * hz).sqrt();
                        if hl < 1e-6 {
                            continue;
                        }
                        (hx / hl, hz / hl)
                    };
                    let push = r - dist;
                    p.x += dx * push;
                    p.z += dz * push;
                    let into = v.x * dx + v.z * dz;
                    if into < 0.0 {
                        v.x -= dx * into;
                        v.z -= dz * into;
                    }
                }
            }
        }

        pub fn sweep_roofs(&self, from: Vec3, p: &mut Vec3, v: &mut Vec3, scratch: &mut Vec<u32>) {
            self.within(from.x.min(p.x), from.z.min(p.z), from.x.max(p.x), from.z.max(p.z), scratch);
            let d = sub(*p, from);
            let mut first: Option<(f32, Vec3)> = None;
            for &i in scratch.iter() {
                let t = &self.tris[i as usize];
                if !t.floor && t.n.y >= -ROOF_NORMAL_EPSILON {
                    continue;
                }
                let gap = dot(t.n, sub(t.a, from)) / t.n.y;
                if gap <= if t.floor { STEP_UP } else { 0.0 } {
                    continue;
                }
                let rise = dot(t.n, d) / t.n.y;
                if rise <= 0.0 {
                    continue;
                }
                let time = ((gap - HEAD_CLEARANCE).max(0.0) / rise).clamp(0.0, 1.0);
                let contact = add(from, scale(d, time));
                if rise < gap - HEAD_CLEARANCE
                    || Self::height_on(t, contact.x, contact.z).is_none()
                    || first.is_some_and(|(at, _)| time >= at)
                {
                    continue;
                }
                let up = if t.n.y < 0.0 { scale(t.n, -1.0) } else { t.n };
                first = Some((time, up));
            }
            if let Some((time, up)) = first {
                let contact = add(from, scale(d, time));
                let remaining = scale(d, 1.0 - time);
                *p = add(contact, sub(remaining, scale(up, dot(remaining, up).max(0.0))));
                let into = dot(*v, up).max(0.0);
                *v = sub(*v, scale(up, into));
            }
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
}

/// Bit equality that accepts either zero sign: std `max`/`min` may return either zero when both
/// operands are zeros of opposite sign, while `regia_phys_core::float` returns canonical `+0.0`.
fn bits_match_zero_safe(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits() || (a == 0.0 && b == 0.0)
}

fn vec_bits_eq(a: Vec3, b: source::Vec3) -> bool {
    bits_match_zero_safe(a.x, b.x) && bits_match_zero_safe(a.y, b.y) && bits_match_zero_safe(a.z, b.z)
}

fn sv(v: Vec3) -> source::Vec3 {
    source::Vec3::new(v.x, v.y, v.z)
}

fn rf(rng: &mut Rng, lo: f32, hi: f32) -> f32 {
    lo + (hi - lo) * rng.f32()
}

fn rand_v(rng: &mut Rng, half: f32) -> Vec3 {
    Vec3::new(rf(rng, -half, half), rf(rng, -half, half), rf(rng, -half, half))
}

/// One triangle as three `[x, y, z]` corners, the layout the source copy takes.
type Tri = [[f32; 3]; 3];

fn quad(out: &mut Vec<Tri>, a: [f32; 3], b: [f32; 3], c: [f32; 3], d: [f32; 3]) {
    out.push([a, b, c]);
    out.push([a, c, d]);
}

/// A scene of floors (both windings), walkable ceilings, vertical and leaning walls, downward
/// roofs and random solid triangles inside a 24 m box around the origin.
fn rand_scene(rng: &mut Rng) -> (Vec<Tri>, Vec<Tri>) {
    let mut tris = Vec::new();
    let mut solid = Vec::new();
    let level = |rng: &mut Rng| rf(rng, -2.0, 6.0);
    for _ in 0..rng.range(0..4u32) {
        let (y, x0, z0) = (level(rng), rf(rng, -12.0, 4.0), rf(rng, -12.0, 4.0));
        let (x1, z1) = (x0 + rf(rng, 1.0, 10.0), z0 + rf(rng, 1.0, 10.0));
        let tilt = rf(rng, -0.3, 0.3);
        let (ya, yb) = (y, y + tilt * (x1 - x0));
        if rng.bool() {
            quad(&mut tris, [x0, ya, z0], [x0, ya, z1], [x1, yb, z1], [x1, yb, z0]);
        } else {
            quad(&mut tris, [x0, ya, z0], [x1, yb, z0], [x1, yb, z1], [x0, ya, z1]);
        }
    }
    for _ in 0..rng.range(0..3u32) {
        let (y, x0, z0) = (level(rng), rf(rng, -12.0, 4.0), rf(rng, -12.0, 4.0));
        let (x1, z1) = (x0 + rf(rng, 1.0, 8.0), z0 + rf(rng, 1.0, 8.0));
        let dip = rf(rng, -0.2, 0.2);
        quad(
            &mut solid,
            [x0, y, z0],
            [x1, y + dip, z0],
            [x1, y + dip, z1],
            [x0, y, z1],
        );
    }
    for _ in 0..rng.range(1..6u32) {
        let (xa, za) = (rf(rng, -10.0, 10.0), rf(rng, -10.0, 10.0));
        let (xb, zb) = (xa + rf(rng, -8.0, 8.0), za + rf(rng, -8.0, 8.0));
        let (y0, y1) = (level(rng) - 2.0, level(rng) + rf(rng, 0.0, 6.0));
        let lean = if rng.chance(0.3) { rf(rng, -1.0, 1.0) } else { 0.0 };
        let target = if rng.bool() { &mut tris } else { &mut solid };
        quad(
            target,
            [xa, y0, za],
            [xb, y0, zb],
            [xb + lean, y1, zb + lean],
            [xa + lean, y1, za + lean],
        );
    }
    for _ in 0..rng.range(0..3u32) {
        let (y, x0, z0) = (level(rng) + 2.0, rf(rng, -12.0, 4.0), rf(rng, -12.0, 4.0));
        let (x1, z1) = (x0 + rf(rng, 1.0, 9.0), z0 + rf(rng, 1.0, 9.0));
        let slope = rf(rng, -1.5, 1.5);
        quad(
            &mut solid,
            [x0, y, z0],
            [x1, y + slope * (x1 - x0), z0],
            [x1, y + slope * (x1 - x0), z1],
            [x0, y, z1],
        );
    }
    for _ in 0..rng.range(0..4u32) {
        let c = rand_v(rng, 8.0);
        let mut t = [[0.0; 3]; 3];
        for p in &mut t {
            let o = rand_v(rng, 3.0);
            *p = [c.x + o.x, c.y + o.y, c.z + o.z];
        }
        if rng.bool() { tris.push(t) } else { solid.push(t) }
    }
    if rng.chance(0.02) {
        tris.push([[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]]);
    }
    (tris, solid)
}

struct Built {
    port: StaticTriSet,
    source: source::GroundSurfaces,
}

fn build_both(rng: &mut Rng) -> Option<Built> {
    let (tris, solid) = rand_scene(rng);
    let port = StaticTriSet::build(&tris, &solid, &[], partner_fixture());
    let src = source::GroundSurfaces::build(&tris, &solid, &[]);
    assert_eq!(port.is_ok(), src.is_ok(), "build verdicts differ");
    Some(Built {
        port: port.ok()?,
        source: src.ok()?,
    })
}

#[test]
fn oracle_push_out() {
    let mut rng = Rng::new(0x6d65_7368_7075_7368);
    let (mut cases, mut pushed, mut ducked, mut untouched) = (0u32, 0u32, 0u32, 0u32);
    let (mut sp, mut ss) = (Vec::new(), Vec::new());
    for scene in 0..700 {
        let Some(b) = build_both(&mut rng) else { continue };
        for _ in 0..24 {
            let p0 = rand_v(&mut rng, 11.0);
            let p0 = Vec3::new(p0.x, rf(&mut rng, -3.0, 8.0), p0.z);
            let v0 = rand_v(&mut rng, 30.0);
            let r = rf(&mut rng, 0.05, 3.0);
            let floor_y = p0.y - rf(&mut rng, 0.0, 3.0);
            let (mut p, mut v) = (p0, v0);
            push_out(&b.port, &mut p, &mut v, r, floor_y, &mut sp);
            let (mut q, mut w) = (sv(p0), sv(v0));
            b.source.push_out(&mut q, &mut w, r, floor_y, &mut ss);
            assert!(
                vec_bits_eq(p, q) && vec_bits_eq(v, w),
                "push_out scene {scene}: port {p:?} {v:?} source {q:?} {w:?}"
            );
            assert_eq!(sp, ss, "push_out candidate lists differ");
            cases += 1;
            if p.y.to_bits() != p0.y.to_bits() {
                ducked += 1;
            }
            if p.x.to_bits() != p0.x.to_bits() || p.z.to_bits() != p0.z.to_bits() {
                pushed += 1;
            }
            if p == p0 && v == v0 {
                untouched += 1;
            }
        }
    }
    assert!(cases >= 10_000, "only {cases} push_out cases");
    assert!(pushed >= 500, "only {pushed} wall pushes");
    assert!(ducked >= 200, "only {ducked} ceiling clamps");
    assert!(untouched >= 500, "only {untouched} clear cases");
}

#[test]
fn oracle_sweep_roofs() {
    let mut rng = Rng::new(0x726f_6f66_7377_6570);
    let (mut cases, mut stopped) = (0u32, 0u32);
    let (mut sp, mut ss) = (Vec::new(), Vec::new());
    for scene in 0..700 {
        let Some(b) = build_both(&mut rng) else { continue };
        for _ in 0..24 {
            let f = rand_v(&mut rng, 11.0);
            let from = Vec3::new(f.x, rf(&mut rng, -4.0, 6.0), f.z);
            let d = rand_v(&mut rng, 4.0);
            let d = Vec3::new(d.x, rf(&mut rng, -3.0, 12.0), d.z);
            let p0 = Vec3::new(from.x + d.x, from.y + d.y, from.z + d.z);
            let v0 = rand_v(&mut rng, 30.0);
            let (mut p, mut v) = (p0, v0);
            sweep_roofs(&b.port, from, &mut p, &mut v, &mut sp);
            let (mut q, mut w) = (sv(p0), sv(v0));
            b.source.sweep_roofs(sv(from), &mut q, &mut w, &mut ss);
            assert!(
                vec_bits_eq(p, q) && vec_bits_eq(v, w),
                "sweep_roofs scene {scene}: port {p:?} {v:?} source {q:?} {w:?}"
            );
            assert_eq!(sp, ss, "sweep_roofs candidate lists differ");
            cases += 1;
            if p != p0 {
                stopped += 1;
            }
        }
    }
    assert!(cases >= 10_000, "only {cases} sweep_roofs cases");
    assert!(stopped >= 500, "only {stopped} roof stops");
}
