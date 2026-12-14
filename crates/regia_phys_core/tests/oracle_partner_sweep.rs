// SPDX-License-Identifier: MPL-2.0
//! Differential oracle for `regia_phys_core::motion::sweep` (ADR-14467).
//!
//! Module `source` holds verbatim test-only copies of the swept-contact functions (`sphere_entry`,
//! `earlier`, `sphere_piece`, `clip`, `pieces`, `swept_contact`) and the collision geometry they call
//! (`WorldPart`, `Skips`, `Geom`, `Ball`, `Apart`, `balls_meet_along`, `segment_part`,
//! `closest_on_segment`, `sphere_part`, `Supports`, `least`, `support`).
//!
//! Every test feeds seeded inputs from `tests/support/rng.rs` (at least 10 000 cases per family)
//! through both `source` and `regia_phys_core::motion::sweep` using [`partner_fixture`] parameters and
//! checks every output by `to_bits`. The world pieces are built once by the engine (`box_part`,
//! `world_parts`) and copied field for field into the reference types, so only the sweep logic is
//! under comparison here.
//!
//! One documented exception: where a float `min` fold returns a zero, std picks a host-dependent zero
//! sign while `regia_phys_core::float` returns canonical `+0.0`.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::collide::pool::{
    Geom, GeomPool, WorldPart, box_part as port_box_part, world_parts as port_world_parts,
};
use regia_phys_core::collide::sat::Supports;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::sweep::{SweepParams, Swept, pieces, sphere_entry, sphere_piece, swept_contact};
use regia_phys_core::portable::sin_cos_small;
use regia_phys_core::types::Basis3;
use rng::Rng;

/// Parameter fixture reproducing the reference sweep behavior bit for bit.
fn partner_fixture() -> SweepParams {
    SweepParams {
        face_slack: 1e-5,
        min_travel2: 1e-10,
    }
}

#[allow(
    dead_code,
    clippy::all,
    clippy::disallowed_methods,
    reason = "verbatim reference copy under differential comparison (ADR-14467)"
)]
#[rustfmt::skip]
mod source {
    use std::cell::Cell;

    pub const MAX_SUPPORT_PAIRS: usize = 64;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Vec3 {
        pub x: f32,
        pub y: f32,
        pub z: f32,
    }

    impl Vec3 {
        pub const ZERO: Vec3 = Vec3 { x: 0.0, y: 0.0, z: 0.0 };
        pub const fn new(x: f32, y: f32, z: f32) -> Vec3 {
            Vec3 { x, y, z }
        }
    }

    pub struct Body {
        pub position: Vec3,
        pub start: Vec3,
    }

    pub fn add(a: Vec3, b: Vec3) -> Vec3 { Vec3::new(a.x + b.x, a.y + b.y, a.z + b.z) }
    pub fn sub(a: Vec3, b: Vec3) -> Vec3 { Vec3::new(a.x - b.x, a.y - b.y, a.z - b.z) }
    pub fn scale(a: Vec3, k: f32) -> Vec3 { Vec3::new(a.x * k, a.y * k, a.z * k) }
    pub fn dot(a: Vec3, b: Vec3) -> f32 { a.x * b.x + a.y * b.y + a.z * b.z }

    pub struct WorldPart {
        pub verts: Vec<Vec3>,
        pub planes: Vec<(Vec3, f32)>,
        pub edges: Vec<[u16; 2]>,
        pub centre: Vec3,
        pub radius: f32,
    }

    impl WorldPart {
        pub fn contains(&self, q: Vec3) -> bool {
            self.planes.iter().all(|&(n, w)| dot(n, q) <= w)
        }
    }

    pub struct Skips<'a> {
        parts: &'a [WorldPart],
        at: Option<Vec3>,
        asked: Cell<u64>,
        bits: Cell<u64>,
    }

    impl<'a> Skips<'a> {
        pub fn new(parts: &'a [WorldPart], point: Option<Vec3>, position: Vec3) -> Self {
            let at = point.map(|s| sub(s, position));
            Skips { parts, at, asked: Cell::new(0), bits: Cell::new(0) }
        }

        pub fn has(&self, i: usize) -> bool {
            let Some(q) = self.at else { return false };
            if i >= 64 {
                return self.parts[i].contains(q);
            }
            let bit = 1u64 << i;
            if self.asked.get() & bit == 0 {
                self.asked.set(self.asked.get() | bit);
                if self.parts[i].contains(q) {
                    self.bits.set(self.bits.get() | bit);
                }
            }
            self.bits.get() & bit != 0
        }
    }

    pub enum Geom {
        Sphere { offset: Vec3, radius: f32 },
        Parts(Vec<WorldPart>, Ball),
    }

    impl Geom {
        pub fn parts(list: Vec<WorldPart>) -> Geom {
            let ball = Ball::of(&list);
            Geom::Parts(list, ball)
        }
    }

    pub fn balls_meet_along(x: &WorldPart, y: &WorldPart, rel: Vec3, d: Vec3) -> bool {
        let centres = sub(add(rel, y.centre), x.centre);
        let nearest = closest_on_segment(Vec3::ZERO, centres, add(centres, d));
        let reach = x.radius + y.radius;
        dot(nearest, nearest) <= reach * reach
    }

    pub fn wide(v: Vec3) -> [f64; 3] { [f64::from(v.x), f64::from(v.y), f64::from(v.z)] }
    pub fn wide_len(v: [f64; 3]) -> f64 { (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt() }

    #[derive(Clone, Copy, Debug)]
    pub struct Ball {
        pub centre: [f64; 3],
        pub radius: f64,
    }

    impl Ball {
        pub const ANY: Ball = Ball { centre: [0.0; 3], radius: f64::INFINITY };

        pub fn of(parts: &[WorldPart]) -> Ball {
            let fine = |p: &WorldPart| {
                [p.centre.x, p.centre.y, p.centre.z].iter().all(|v| v.is_finite())
                    && p.radius.is_finite()
                    && p.radius >= 0.0
            };
            if parts.is_empty() || !parts.iter().all(fine) {
                return Ball::ANY;
            }
            let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
            for p in parts {
                let c = wide(p.centre);
                for k in 0..3 {
                    lo[k] = lo[k].min(c[k]);
                    hi[k] = hi[k].max(c[k]);
                }
            }
            let centre = [0, 1, 2].map(|k| 0.5 * (lo[k] + hi[k]));
            let mut radius = 0.0f64;
            for p in parts {
                let c = wide(p.centre);
                let off = [c[0] - centre[0], c[1] - centre[1], c[2] - centre[2]];
                radius = radius.max(wide_len(off) + f64::from(p.radius));
            }
            Ball { centre, radius: radius * (1.0 + 1e-9) }
        }
    }

    pub struct Apart {
        to_b: [f64; 3],
        d: [f64; 3],
        a: Ball,
        b: Ball,
        margin: f64,
    }

    impl Apart {
        pub fn new(a: Ball, b: Ball, rel: Vec3, d: Vec3) -> Option<Apart> {
            let (r, d) = (wide(rel), wide(d));
            let to_b = [r[0] + b.centre[0], r[1] + b.centre[1], r[2] + b.centre[2]];
            let margin = 1e-3
                * (1.0
                    + wide_len(r)
                    + wide_len(a.centre)
                    + wide_len(b.centre)
                    + 2.0 * (a.radius + b.radius)
                    + wide_len(d));
            let all = to_b.iter().chain(&d).all(|v| v.is_finite());
            (all && margin.is_finite()).then_some(Apart { to_b, d, a, b, margin })
        }

        pub fn misses(&self, centre: [f64; 3], r: f64) -> bool {
            let e = [self.to_b[0] - centre[0], self.to_b[1] - centre[1], self.to_b[2] - centre[2]];
            let d = self.d;
            let dd = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
            let t = if dd > 0.0 {
                (-(e[0] * d[0] + e[1] * d[1] + e[2] * d[2]) / dd).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let nearest = [e[0] + d[0] * t, e[1] + d[1] * t, e[2] + d[2] * t];
            wide_len(nearest) > r + self.b.radius + self.margin
        }

        pub fn bodies(&self) -> bool { self.misses(self.a.centre, self.a.radius) }
        pub fn piece(&self, x: &WorldPart) -> bool { self.misses(wide(x.centre), f64::from(x.radius)) }
    }

    pub fn segment_part(p0: Vec3, d: Vec3, position: Vec3, part: &WorldPart, pad: f32) -> Option<f32> {
        let start = sub(p0, position);
        let (mut enter, mut exit) = (0.0f32, 1.0f32);
        for &(n, w) in &part.planes {
            let gap = w + pad - dot(n, start);
            let rate = dot(n, d);
            if rate == 0.0 {
                if gap < 0.0 {
                    return None;
                }
                continue;
            }
            let t = gap / rate;
            if rate < 0.0 {
                enter = enter.max(t);
            } else {
                exit = exit.min(t);
            }
            if enter > exit {
                return None;
            }
        }
        Some(enter)
    }

    pub fn closest_on_segment(q: Vec3, a: Vec3, b: Vec3) -> Vec3 {
        let ab = sub(b, a);
        let len2 = dot(ab, ab);
        if len2 <= 0.0 {
            return a;
        }
        let t = (dot(sub(q, a), ab) / len2).clamp(0.0, 1.0);
        add(a, scale(ab, t))
    }

    pub fn sphere_part(q: Vec3, r: f32, part: &WorldPart) -> Option<(Vec3, f32)> {
        let mut far = (f32::MIN, Vec3::ZERO);
        for &(n, w) in &part.planes {
            let s = dot(n, q) - w;
            if s > far.0 {
                far = (s, n);
            }
        }
        let (s, n) = far;
        if s > r {
            return None;
        }
        if s <= 0.0 {
            return Some((scale(n, -1.0), r - s));
        }
        let foot = sub(q, scale(n, s));
        let slack = 1e-4 * (1.0 + part.radius);
        if part.planes.iter().all(|&(m, w)| dot(m, foot) <= w + slack) {
            return Some((scale(n, -1.0), r - s));
        }
        let mut best = (f32::MAX, Vec3::ZERO);
        for e in &part.edges {
            let (Some(&a), Some(&b)) = (part.verts.get(e[0] as usize), part.verts.get(e[1] as usize)) else {
                continue;
            };
            let c = closest_on_segment(q, a, b);
            let d = sub(c, q);
            let d2 = dot(d, d);
            if d2 < best.0 {
                best = (d2, d);
            }
        }
        if best.0 >= r * r || best.0 == f32::MAX {
            return None;
        }
        let dist = best.0.sqrt();
        if dist <= 1e-6 {
            return Some((scale(n, -1.0), r - s));
        }
        Some((scale(best.1, 1.0 / dist), r - dist))
    }

    #[derive(Clone, Default)]
    pub struct Supports {
        keys: Vec<(u32, u32, u32)>,
        vals: Vec<f32>,
    }

    impl Supports {
        pub fn clear(&mut self) {
            self.keys.clear();
            self.vals.clear();
        }

        pub fn of(&mut self, parts: (usize, usize), len: usize) -> &mut [f32] {
            let key = (parts.0 as u32, parts.1 as u32);
            let start = match self.keys.iter().find(|k| (k.0, k.1) == key) {
                Some(k) => k.2 as usize,
                None if self.keys.len() < MAX_SUPPORT_PAIRS => {
                    let start = self.vals.len();
                    self.keys.push((key.0, key.1, start as u32));
                    self.vals.resize(start + len, f32::NAN);
                    start
                }
                None => return &mut [],
            };
            &mut self.vals[start..start + len]
        }
    }

    pub fn least(n: Vec3, verts: &[Vec3]) -> f32 {
        verts.iter().map(|v| dot(n, *v)).fold(f32::MAX, f32::min)
    }

    pub fn support(sup: &mut [f32], k: usize, f: impl FnOnce() -> f32) -> f32 {
        match sup.get_mut(k) {
            Some(s) if !s.is_nan() => *s,
            Some(s) => {
                *s = f();
                *s
            }
            None => f(),
        }
    }

    pub fn sphere_entry(q: Vec3, d: Vec3, radius: f32) -> Option<(f32, Vec3)> {
        let c = dot(q, q) - radius * radius;
        let a = dot(d, d);
        let b = dot(q, d);
        if c <= 0.0 || a <= 1e-12 || b >= 0.0 {
            return None;
        }
        let disc = b * b - a * c;
        if disc < 0.0 {
            return None;
        }
        let t = c / (-b + disc.sqrt());
        if !(0.0..=1.0).contains(&t) {
            return None;
        }
        let at = add(q, scale(d, t));
        let len = dot(at, at).sqrt();
        (len > 1e-6).then(|| (t, scale(at, -1.0 / len)))
    }

    fn earlier(best: &mut Option<(f32, Vec3)>, hit: Option<(f32, Vec3)>) {
        if let Some(hit) = hit
            && best.is_none_or(|b| hit.0 < b.0)
        {
            *best = Some(hit);
        }
    }

    pub fn sphere_piece(q: Vec3, d: Vec3, r: f32, p: &WorldPart) -> Option<(f32, Vec3)> {
        segment_part(q, d, Vec3::ZERO, p, r)?;
        if sphere_part(q, r, p).is_some() {
            return None;
        }
        let mut best = None;
        for &(n, w) in &p.planes {
            let rate = dot(n, d);
            if rate >= 0.0 {
                continue;
            }
            let t = (w + r - dot(n, q)) / rate;
            if !(0.0..=1.0).contains(&t) {
                continue;
            }
            let foot = sub(add(q, scale(d, t)), scale(n, r));
            if p.planes.iter().all(|&(m, u)| dot(m, foot) <= u + 1e-5) {
                earlier(&mut best, Some((t, scale(n, -1.0))));
            }
        }
        for &v in &p.verts {
            earlier(&mut best, sphere_entry(sub(q, v), d, r));
        }
        for &[i, j] in &p.edges {
            let (a, b) = (p.verts[i as usize], p.verts[j as usize]);
            let edge = sub(b, a);
            let len2 = dot(edge, edge);
            if len2 <= 1e-12 {
                continue;
            }
            let aq = sub(q, a);
            let perpendicular = |v| sub(v, scale(edge, dot(v, edge) / len2));
            if let Some((t, n)) = sphere_entry(perpendicular(aq), perpendicular(d), r) {
                let along = dot(add(aq, scale(d, t)), edge) / len2;
                if (0.0..=1.0).contains(&along) {
                    earlier(&mut best, Some((t, n)));
                }
            }
        }
        best
    }

    fn clip(gap: f32, rate: f32, n: Vec3, enter: &mut (f32, Vec3), exit: &mut f32) -> bool {
        if rate == 0.0 {
            return gap >= 0.0;
        }
        let t = -gap / rate;
        if rate > 0.0 {
            if t > enter.0 {
                *enter = (t, n);
            }
        } else {
            *exit = exit.min(t);
        }
        enter.0 <= *exit
    }

    pub fn pieces(
        x: &WorldPart,
        y: &WorldPart,
        rel: Vec3,
        d: Vec3,
        sup: &mut [f32],
    ) -> Option<(f32, Vec3)> {
        let (mut enter, mut exit) = ((0.0, Vec3::ZERO), 1.0f32);
        for (axis, &(n, w)) in x.planes.iter().enumerate() {
            let min_y = support(sup, axis, || least(n, &y.verts));
            if !clip(w - dot(n, rel) - min_y, -dot(n, d), n, &mut enter, &mut exit) {
                return None;
            }
        }
        for (axis, &(n, w)) in y.planes.iter().enumerate() {
            let min_x = support(sup, x.planes.len() + axis, || least(n, &x.verts));
            if !clip(dot(n, rel) + w - min_x, dot(n, d), scale(n, -1.0), &mut enter, &mut exit) {
                return None;
            }
        }
        (enter.0 > 0.0 && enter.0 <= 1.0).then_some(enter)
    }

    pub fn swept_contact(
        a: &Body,
        ga: &Geom,
        b: &Body,
        gb: &Geom,
        skip_in_a: Option<Vec3>,
        skip_in_b: Option<Vec3>,
        supports: &mut Supports,
    ) -> Option<(Vec3, f32)> {
        let da = sub(a.position, a.start);
        let db = sub(b.position, b.start);
        let travel = sub(da, db);
        if dot(travel, travel) < 1e-10 {
            return None;
        }
        let hit = match (ga, gb) {
            (Geom::Sphere { offset: oa, radius: ra }, Geom::Sphere { offset: ob, radius: rb }) => {
                sphere_entry(sub(add(a.start, *oa), add(b.start, *ob)), travel, ra + rb)
            }
            (Geom::Sphere { offset, radius }, Geom::Parts(parts, _)) => {
                let q = sub(add(a.start, *offset), b.start);
                let mut best = None;
                for p in parts {
                    if skip_in_b.is_some_and(|s| p.contains(sub(s, b.position))) {
                        continue;
                    }
                    earlier(&mut best, sphere_piece(q, travel, *radius, p));
                }
                best
            }
            (Geom::Parts(..), Geom::Sphere { .. }) => {
                return swept_contact(b, gb, a, ga, skip_in_b, skip_in_a, supports)
                    .map(|(n, d)| (scale(n, -1.0), d));
            }
            (Geom::Parts(pa, ball_a), Geom::Parts(pb, ball_b)) => {
                let rel = sub(b.start, a.start);
                let d = scale(travel, -1.0);
                let apart = Apart::new(*ball_a, *ball_b, rel, d);
                if apart.as_ref().is_some_and(Apart::bodies) {
                    return None;
                }
                let mut best = None;
                let skip_b = Skips::new(pb, skip_in_b, b.position);
                for (ix, x) in pa.iter().enumerate() {
                    if apart.as_ref().is_some_and(|f| f.piece(x)) {
                        continue;
                    }
                    if skip_in_a.is_some_and(|s| x.contains(sub(s, a.position))) {
                        continue;
                    }
                    for (iy, y) in pb.iter().enumerate() {
                        if balls_meet_along(x, y, rel, d) && !skip_b.has(iy) {
                            let sup = supports.of((ix, iy), x.planes.len() + y.planes.len());
                            earlier(&mut best, pieces(x, y, rel, d, sup));
                        }
                    }
                }
                best
            }
        }?;
        let depth = (1.0 - hit.0) * dot(travel, hit.1);
        (depth > 0.0).then_some((hit.1, depth))
    }
}

fn sv(v: Vec3) -> source::Vec3 {
    source::Vec3::new(v.x, v.y, v.z)
}

fn spart(p: &WorldPart) -> source::WorldPart {
    source::WorldPart {
        verts: p.verts.iter().map(|v| sv(*v)).collect(),
        planes: p.planes.iter().map(|&(n, w)| (sv(n), w)).collect(),
        edges: p.edges.clone(),
        centre: sv(p.centre),
        radius: p.radius,
    }
}

fn sgeom(g: &Geom) -> source::Geom {
    match g {
        Geom::Sphere { offset, radius } => source::Geom::Sphere {
            offset: sv(*offset),
            radius: *radius,
        },
        Geom::Parts(list, _) => source::Geom::parts(list.iter().map(spart).collect()),
    }
}

fn bits_match_zero_safe(port: f32, orig: f32) -> bool {
    port.to_bits() == orig.to_bits() || (port.to_bits() == 0 && orig == 0.0)
}

fn vec_bits_eq(p: Vec3, o: source::Vec3) -> bool {
    bits_match_zero_safe(p.x, o.x) && bits_match_zero_safe(p.y, o.y) && bits_match_zero_safe(p.z, o.z)
}

fn contact_bits_eq(port: Option<(Vec3, f32)>, orig: Option<(source::Vec3, f32)>) -> bool {
    match (port, orig) {
        (None, None) => true,
        (Some((pn, pd)), Some((on, od))) => vec_bits_eq(pn, on) && bits_match_zero_safe(pd, od),
        _ => false,
    }
}

fn hit_bits_eq(port: Option<(f32, Vec3)>, orig: Option<(f32, source::Vec3)>) -> bool {
    match (port, orig) {
        (None, None) => true,
        (Some((pt, pn)), Some((ot, on))) => bits_match_zero_safe(pt, ot) && vec_bits_eq(pn, on),
        _ => false,
    }
}

fn rand_vec(rng: &mut Rng, span: f32) -> Vec3 {
    Vec3::new(
        (rng.f32() * 2.0 - 1.0) * span,
        (rng.f32() * 2.0 - 1.0) * span,
        (rng.f32() * 2.0 - 1.0) * span,
    )
}

fn arr(v: Vec3) -> [f32; 3] {
    [v.x, v.y, v.z]
}

fn rand_basis(rng: &mut Rng) -> Basis3 {
    let yaw = (rng.f32() * 2.0 - 1.0) * 0.7;
    let pitch = (rng.f32() * 2.0 - 1.0) * 0.5;
    let (sy, cy) = sin_cos_small(yaw);
    let (sp, cp) = sin_cos_small(pitch);
    let right = Vec3::new(cy, 0.0, -sy);
    let up = Vec3::new(-sy * sp, cp, -cy * sp);
    let front = Vec3::new(sy * cp, sp, cy * cp);
    Basis3 { right, up, front }
}

/// Identity half the time so axis-aligned faces hit the `rate == 0` paths.
fn maybe_basis(rng: &mut Rng) -> Basis3 {
    if rng.f32() < 0.5 {
        Basis3 {
            right: Vec3::X,
            up: Vec3::Y,
            front: Vec3::Z,
        }
    } else {
        rand_basis(rng)
    }
}

fn make_random_model(rng: &mut Rng, n_parts: usize) -> CollisionModel {
    let params = HullParams::default();
    let mut parts = Vec::with_capacity(n_parts);
    for idx in 0..n_parts {
        let ox = (rng.f32() * 2.0 - 1.0) * 3.0;
        let oy = (rng.f32() * 2.0 - 1.0) * 2.0;
        let oz = (rng.f32() * 2.0 - 1.0) * 3.0;
        let hx = 0.4 + rng.f32() * 2.0;
        let hy = 0.4 + rng.f32() * 1.5;
        let hz = 0.4 + rng.f32() * 2.0;
        let mut pts = Vec::with_capacity(8);
        for sx in [-1.0f32, 1.0] {
            for sy in [-1.0f32, 1.0] {
                for sz in [-1.0f32, 1.0] {
                    pts.push([
                        ox + sx * hx + (rng.f32() - 0.5) * 0.15,
                        oy + sy * hy + (rng.f32() - 0.5) * 0.15,
                        oz + sz * hz + (rng.f32() - 0.5) * 0.15,
                    ]);
                }
            }
        }
        let p = ConvexPart::from_points(&format!("p{idx}"), &pts, &params).expect("convex part");
        parts.push(p);
    }
    CollisionModel::from_parts(parts).expect("model")
}

/// A random collision volume: a sphere, a thin or thick box, or a multi-piece hull.
fn rand_geom(rng: &mut Rng, pool: &mut GeomPool, models: &[CollisionModel]) -> Geom {
    match rng.next_u32() % 4 {
        0 => Geom::Sphere {
            offset: rand_vec(rng, 0.5),
            radius: 0.05 + rng.f32() * 2.0,
        },
        1 => {
            // Thin plates and poles: the shapes a discrete test tunnels through.
            let thin = rng.next_u32() % 3;
            let mut half = [
                0.05 + rng.f32() * 3.0,
                0.05 + rng.f32() * 3.0,
                0.05 + rng.f32() * 3.0,
            ];
            half[thin as usize] = 0.01 + rng.f32() * 0.05;
            Geom::parts(vec![port_box_part(
                &maybe_basis(rng),
                arr(rand_vec(rng, 0.3)),
                half,
            )])
        }
        2 => Geom::parts(vec![port_box_part(
            &maybe_basis(rng),
            arr(rand_vec(rng, 0.3)),
            [
                0.2 + rng.f32() * 2.0,
                0.2 + rng.f32() * 2.0,
                0.2 + rng.f32() * 2.0,
            ],
        )]),
        _ => {
            let model = &models[(rng.next_u32() as usize) % models.len()];
            Geom::parts(port_world_parts(model, &maybe_basis(rng), pool))
        }
    }
}

/// Start and end positions for a pair whose relative move usually crosses the other body.
fn rand_motion(rng: &mut Rng, case: usize) -> (Vec3, Vec3, Vec3, Vec3) {
    let b_start = rand_vec(rng, 50.0);
    let b_move = if case.is_multiple_of(3) {
        Vec3::ZERO
    } else {
        rand_vec(rng, 1.0)
    };
    let dir = rand_vec(rng, 1.0);
    let dist = 3.0 + rng.f32() * 15.0;
    let a_start = b_start + dir.scale(dist);
    let through = 0.2 + rng.f32() * 2.0;
    let mut a_end = a_start - dir.scale(dist * through) + rand_vec(rng, 1.5);
    if case.is_multiple_of(97) {
        // Near-zero relative travel exercises the travel floor.
        a_end = a_start + b_move + rand_vec(rng, 1e-5);
    }
    (a_start, a_end, b_start, b_start + b_move)
}

#[test]
fn oracle_sphere_entry() {
    let mut rng = Rng::new(0x0d40_0001);
    let mut hits = 0usize;
    for case in 0..20_000usize {
        let q = rand_vec(&mut rng, 10.0);
        let d = if case.is_multiple_of(41) {
            rand_vec(&mut rng, 1e-6)
        } else {
            q.scale(-(0.2 + rng.f32() * 2.0)) + rand_vec(&mut rng, 3.0)
        };
        let r = 0.05 + rng.f32() * 6.0;
        let p = sphere_entry(q, d, r);
        let s = source::sphere_entry(sv(q), sv(d), r);
        hits += usize::from(p.is_some());
        assert!(
            hit_bits_eq(p, s),
            "sphere_entry case {case}: port {p:?} source {s:?}"
        );
    }
    assert!(hits > 2_000, "too few entries exercised: {hits}");
}

#[test]
fn oracle_sphere_piece() {
    let mut rng = Rng::new(0x0d40_0002);
    let models: Vec<CollisionModel> = (0..8).map(|i| make_random_model(&mut rng, 1 + i % 4)).collect();
    let mut pool = GeomPool::new();
    let fixture = partner_fixture();
    let mut hits = 0usize;
    for case in 0..15_000usize {
        let parts = match rand_geom(&mut rng, &mut pool, &models) {
            Geom::Parts(list, _) => list,
            Geom::Sphere { .. } => vec![port_box_part(&rand_basis(&mut rng), [0.0; 3], [1.0, 0.02, 1.0])],
        };
        let part = &parts[case % parts.len()];
        let src = spart(part);
        let q = rand_vec(&mut rng, 8.0);
        let d = q.scale(-(0.3 + rng.f32() * 2.0)) + rand_vec(&mut rng, 2.0);
        let r = 0.02 + rng.f32() * 1.5;
        let p = sphere_piece(q, d, r, part, fixture.face_slack);
        let s = source::sphere_piece(sv(q), sv(d), r, &src);
        hits += usize::from(p.is_some());
        assert!(
            hit_bits_eq(p, s),
            "sphere_piece case {case}: port {p:?} source {s:?}"
        );

        // Both support layouts: uncached, then cached across two calls.
        let other = &parts[(case + 1) % parts.len()];
        let so = spart(other);
        let rel = rand_vec(&mut rng, 6.0);
        let dd = rel.scale(-(0.3 + rng.f32() * 2.0)) + rand_vec(&mut rng, 1.0);
        let pp = pieces(part, other, rel, dd, &mut []);
        let sp = source::pieces(&src, &so, sv(rel), sv(dd), &mut []);
        assert!(
            hit_bits_eq(pp, sp),
            "pieces case {case}: port {pp:?} source {sp:?}"
        );
        let mut psup = vec![f32::NAN; part.planes.len() + other.planes.len()];
        let mut ssup = psup.clone();
        for round in 0..2 {
            let pp = pieces(part, other, rel, dd, &mut psup);
            let sp = source::pieces(&src, &so, sv(rel), sv(dd), &mut ssup);
            assert!(hit_bits_eq(pp, sp), "cached pieces case {case} round {round}");
        }
        for (k, (a, b)) in psup.iter().zip(&ssup).enumerate() {
            assert!(
                bits_match_zero_safe(*a, *b) || (a.is_nan() && b.is_nan()),
                "support {k} case {case}"
            );
        }
    }
    assert!(hits > 1_500, "too few sphere-piece hits exercised: {hits}");
}

#[test]
fn oracle_swept_contact() {
    let mut rng = Rng::new(0x0d40_0003);
    let models: Vec<CollisionModel> = (0..8).map(|i| make_random_model(&mut rng, 1 + i % 5)).collect();
    let mut pool = GeomPool::new();
    let fixture = partner_fixture();
    let mut port_sup = Supports::new(source::MAX_SUPPORT_PAIRS);
    let mut src_sup = source::Supports::default();
    let mut hits = [0usize; 4];
    for case in 0..24_000usize {
        let ga = rand_geom(&mut rng, &mut pool, &models);
        let gb = rand_geom(&mut rng, &mut pool, &models);
        let (sa, ea, sb, eb) = rand_motion(&mut rng, case);
        let skip_a = case.is_multiple_of(7).then(|| ea + rand_vec(&mut rng, 0.5));
        let skip_b = case.is_multiple_of(5).then(|| eb + rand_vec(&mut rng, 0.5));
        let a = Swept {
            start: sa,
            position: ea,
            geom: &ga,
            skip_in: skip_a,
        };
        let b = Swept {
            start: sb,
            position: eb,
            geom: &gb,
            skip_in: skip_b,
        };
        let (src_ga, src_gb) = (sgeom(&ga), sgeom(&gb));
        let src_a = source::Body {
            position: sv(ea),
            start: sv(sa),
        };
        let src_b = source::Body {
            position: sv(eb),
            start: sv(sb),
        };
        port_sup.clear();
        src_sup.clear();
        // The second round reads the supports the first round cached.
        for round in 0..2 {
            let p = swept_contact(&a, &b, &mut port_sup, &fixture);
            let s = source::swept_contact(
                &src_a,
                &src_ga,
                &src_b,
                &src_gb,
                skip_a.map(sv),
                skip_b.map(sv),
                &mut src_sup,
            );
            assert!(
                contact_bits_eq(p, s),
                "swept_contact case {case} round {round}: port {p:?} source {s:?}"
            );
            if round == 0 && p.is_some() {
                let kind = match (&ga, &gb) {
                    (Geom::Sphere { .. }, Geom::Sphere { .. }) => 0,
                    (Geom::Sphere { .. }, Geom::Parts(..)) => 1,
                    (Geom::Parts(..), Geom::Sphere { .. }) => 2,
                    (Geom::Parts(..), Geom::Parts(..)) => 3,
                };
                hits[kind] += 1;
            }
        }
        if let Geom::Parts(list, _) = ga {
            pool.give_back(list);
        }
        if let Geom::Parts(list, _) = gb {
            pool.give_back(list);
        }
    }
    for (kind, n) in hits.iter().enumerate() {
        assert!(*n > 300, "pairing {kind} exercised only {n} hits");
    }
}
