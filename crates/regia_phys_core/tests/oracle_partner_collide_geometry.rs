// SPDX-License-Identifier: MPL-2.0
//! Differential oracle for `regia_phys_core::collide` (ADR-14310).
//!
//! Module `source` holds verbatim test-only copies of the collision geometry functions (`bounds_of`,
//! `rotate`, `world_parts`, `box_part_in`, `Ball::of`, `Apart`, `balls_meet`, `balls_meet_along`,
//! `segment_part`, `Skips`, `sphere_sphere`, `sphere_part`, `SeparatorMemo`, `Supports`,
//! `part_part_supported`, `narrow`, `overlap`, `cell_key`, `cell_of`, `body_cells`, the sorted-cell
//! broadphase pair loop, and `hulls_fingerprint`).
//!
//! Every test feeds seeded inputs from `tests/support/rng.rs` (at least 10 000 cases per family)
//! through both `source` and `regia_phys_core::collide` using [`partner_fixture`] parameters and
//! checks every output by `to_bits`.
//!
//! One documented exception: where a float `min`/`max`/`clamp` fold returns a zero, std picks a
//! host-dependent zero sign while `regia_phys_core::float` returns canonical `+0.0`.

#[path = "support/rng.rs"]
mod rng;

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::broad::{
    SortedCellBroadphase, body_cells as port_body_cells, cell_key as port_cell_key, cell_of as port_cell_of,
};
use regia_phys_core::collide::pair::{
    closest_on_segment as port_closest_on_segment, sphere_part_with_face_slack as port_sphere_part,
    sphere_sphere as port_sphere_sphere,
};
use regia_phys_core::collide::pool::{
    Apart as PortApart, Ball as PortBall, GeomPool as PortGeomPool, WorldPart as PortWorldPart,
    balls_meet as port_balls_meet, balls_meet_along as port_balls_meet_along, box_part as port_box_part,
    geom_of as port_geom_of, segment_part as port_segment_part, world_parts as port_world_parts,
};
use regia_phys_core::collide::sat::{
    PairMemo as PortPairMemo, SeparatorMemo as PortSeparatorMemo, Supports as PortSupports,
    narrow as port_narrow, overlap as port_overlap, part_part_supported as port_part_part_supported,
};
use regia_phys_core::collide::shape::{
    ColliderShape, HullRegistry, bounds_of as port_bounds_of, rotate as port_rotate,
};
use regia_phys_core::collide::{CollideBody, CollisionStats, ContactLimits, ContactParams};
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::portable::sin_cos_small;
use regia_phys_core::types::Basis3;
use rng::Rng;

/// Parameter fixture reproducing the reference geometry behavior bit for bit.
fn partner_fixture() -> ContactParams {
    ContactParams {
        cell: 16.0,
        separator_cache: true,
        edge_axes: false,
        up: Vec3::Y,
        collided_speed2: 0.0,
        sphere_face_slack: 1e-4,
        limits: ContactLimits {
            max_body_cells: 4096,
            max_grid_cells: 1 << 20,
            max_candidate_pairs: 1 << 20,
            max_separators: 16,
            max_support_pairs: 64,
        },
    }
}

#[allow(
    dead_code,
    clippy::all,
    clippy::disallowed_methods,
    reason = "verbatim reference copy under differential comparison (ADR-14310)"
)]
#[rustfmt::skip]
mod source {
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use regia_phys_core::geom::CollisionModel;

    pub const GRID_CELL: f32 = 16.0;
    pub const MAX_SEPARATORS: usize = 16;
    pub const MAX_SUPPORT_PAIRS: usize = 64;
    pub const MAX_BODY_CELLS: u64 = 4096;
    pub const MAX_GRID_CELLS: usize = 1 << 20;
    pub const MAX_CANDIDATE_PAIRS: usize = 1 << 20;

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

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Mat3 {
        pub right: Vec3,
        pub up: Vec3,
        pub front: Vec3,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Shape {
        None,
        Sphere { radius: f32 },
        Box { centre: [f32; 3], half: [f32; 3] },
        Hull { centre: [f32; 3], radius: f32, wall: f32 },
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct CollisionStats {
        pub bodies: usize,
        pub pairs: usize,
        pub contacts: usize,
        pub max_depth: f32,
        pub narrow_tests: usize,
        pub narrow_reused: usize,
        pub axis_tests: usize,
        pub axis_reused: usize,
        pub hulls: usize,
        pub hulls_kept: usize,
    }

    pub struct Body {
        pub position: Vec3,
        pub rotation: Mat3,
        pub shape: Shape,
        pub moving: bool,
        pub lo: [f32; 3],
        pub hi: [f32; 3],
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

    pub fn balls_meet(x: &WorldPart, y: &WorldPart, rel: Vec3) -> bool {
        let d = sub(add(rel, y.centre), x.centre);
        let reach = x.radius + y.radius;
        dot(d, d) < reach * reach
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

    pub fn rotate(rotation: &Mat3, v: [f32; 3]) -> Vec3 {
        add(add(scale(rotation.right, v[0]), scale(rotation.up, v[1])), scale(rotation.front, v[2]))
    }

    pub fn world_parts(model: &CollisionModel, rotation: &Mat3) -> Vec<WorldPart> {
        model
            .parts
            .iter()
            .map(|p| WorldPart {
                verts: p.vertices.iter().map(|v| rotate(rotation, *v)).collect(),
                planes: p.planes.iter().map(|q| (rotate(rotation, [q[0], q[1], q[2]]), q[3])).collect(),
                edges: p.edges.clone(),
                centre: rotate(rotation, p.centre),
                radius: p.radius,
            })
            .collect()
    }

    pub fn box_part(rotation: &Mat3, centre: [f32; 3], half: [f32; 3]) -> WorldPart {
        let mut verts = Vec::with_capacity(8);
        for sx in [-1.0f32, 1.0] {
            for sy in [-1.0f32, 1.0] {
                for sz in [-1.0f32, 1.0] {
                    let v = [centre[0] + sx * half[0], centre[1] + sy * half[1], centre[2] + sz * half[2]];
                    verts.push(rotate(rotation, v));
                }
            }
        }
        let axes = [rotation.right, rotation.up, rotation.front];
        let c = rotate(rotation, centre);
        let mut planes = Vec::with_capacity(6);
        for (k, axis) in axes.iter().enumerate() {
            planes.push((*axis, dot(*axis, c) + half[k]));
            let neg = scale(*axis, -1.0);
            planes.push((neg, dot(neg, c) + half[k]));
        }
        let mut edges = Vec::with_capacity(12);
        for a in 0u16..8 {
            for bit in [4u16, 2, 1] {
                if a & bit == 0 {
                    edges.push([a, a | bit]);
                }
            }
        }
        WorldPart {
            verts,
            planes,
            edges,
            centre: c,
            radius: (half[0] * half[0] + half[1] * half[1] + half[2] * half[2]).sqrt(),
        }
    }

    pub fn geom_of(body: &Body, hull: Option<&CollisionModel>) -> Geom {
        match (body.shape, hull) {
            (Shape::Hull { .. }, Some(model)) => Geom::parts(world_parts(model, &body.rotation)),
            (Shape::Hull { centre, radius, .. }, None) => {
                Geom::Sphere { offset: rotate(&body.rotation, centre), radius }
            }
            (Shape::Box { centre, half }, _) => Geom::parts(vec![box_part(&body.rotation, centre, half)]),
            (Shape::Sphere { radius }, _) => Geom::Sphere { offset: Vec3::ZERO, radius },
            (Shape::None, _) => Geom::Sphere { offset: Vec3::ZERO, radius: 0.0 },
        }
    }

    pub fn reference_point(body: &Body, geom: &Geom) -> Vec3 {
        match (geom, body.shape) {
            (Geom::Sphere { offset, .. }, _) => add(body.position, *offset),
            (Geom::Parts(..), Shape::Hull { centre, .. }) => add(body.position, rotate(&body.rotation, centre)),
            (Geom::Parts(..), _) => body.position,
        }
    }

    pub const STACK_DIRS: [(f32, f32); 8] = [
        (1.0, 0.0),
        (0.707_106_77, 0.707_106_77),
        (0.0, 1.0),
        (-0.707_106_77, 0.707_106_77),
        (-1.0, 0.0),
        (-0.707_106_77, -0.707_106_77),
        (0.0, -1.0),
        (0.707_106_77, -0.707_106_77),
    ];

    pub fn sphere_sphere(ca: Vec3, ra: f32, cb: Vec3, rb: f32, salt: usize) -> Option<(Vec3, f32)> {
        let d = sub(cb, ca);
        let reach = ra + rb;
        let d2 = dot(d, d);
        if d2 >= reach * reach {
            return None;
        }
        if d2 < 1e-8 {
            let (x, z) = STACK_DIRS[salt % STACK_DIRS.len()];
            return Some((Vec3::new(x, 0.0, z), reach));
        }
        let dist = d2.sqrt();
        Some((scale(d, 1.0 / dist), reach - dist))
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

    #[derive(Clone, Copy)]
    pub enum SeparatingAxis {
        First(usize),
        Second(usize),
    }

    #[derive(Clone, Copy)]
    pub struct Separator {
        pub parts: (usize, usize),
        pub axis: SeparatingAxis,
    }

    #[derive(Clone, Default)]
    pub struct SeparatorMemo {
        pub enabled: bool,
        pub entries: Vec<Separator>,
        pub next: usize,
    }

    impl SeparatorMemo {
        pub fn remember(&mut self, parts: (usize, usize), axis: SeparatingAxis) {
            if !self.enabled {
                return;
            }
            if let Some(entry) = self.entries.iter_mut().find(|entry| entry.parts == parts) {
                entry.axis = axis;
            } else if self.entries.len() < MAX_SEPARATORS {
                self.entries.push(Separator { parts, axis });
            } else {
                self.entries[self.next] = Separator { parts, axis };
                self.next = (self.next + 1) % MAX_SEPARATORS;
            }
        }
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

    fn least(n: Vec3, verts: &[Vec3]) -> f32 {
        verts.iter().map(|v| dot(n, *v)).fold(f32::MAX, f32::min)
    }

    fn support(sup: &mut [f32], k: usize, f: impl FnOnce() -> f32) -> f32 {
        match sup.get_mut(k) {
            Some(s) if !s.is_nan() => *s,
            Some(s) => {
                *s = f();
                *s
            }
            None => f(),
        }
    }

    fn first_axis_gap(x: &WorldPart, y: &WorldPart, rel: Vec3, axis: usize) -> f32 {
        let (n, w) = x.planes[axis];
        let base = dot(n, rel);
        let min_y = y.verts.iter().map(|v| base + dot(n, *v)).fold(f32::MAX, f32::min);
        w - min_y
    }

    fn first_axis_gap_from(x: &WorldPart, y: &WorldPart, rel: Vec3, axis: usize, sup: &mut [f32]) -> f32 {
        if sup.is_empty() {
            return first_axis_gap(x, y, rel, axis);
        }
        let (n, w) = x.planes[axis];
        let base = dot(n, rel);
        let s = support(sup, axis, || least(n, &y.verts));
        if base.is_finite() && s < f32::MAX { w - (base + s) } else { first_axis_gap(x, y, rel, axis) }
    }

    fn second_axis_gap_from(x: &WorldPart, y: &WorldPart, rel: Vec3, axis: usize, sup: &mut [f32]) -> f32 {
        let (m, u) = y.planes[axis];
        let max_y = dot(m, rel) + u;
        let min_x = support(sup, x.planes.len() + axis, || least(m, &x.verts));
        max_y - min_x
    }

    pub fn part_part_supported(
        x: &WorldPart,
        y: &WorldPart,
        rel: Vec3,
        parts: (usize, usize),
        memo: &mut SeparatorMemo,
        sup: &mut [f32],
        stats: &mut CollisionStats,
    ) -> Option<(Vec3, f32)> {
        if memo.enabled
            && let Some(entry) = memo.entries.iter().find(|entry| entry.parts == parts)
        {
            stats.axis_tests += 1;
            let gap = match entry.axis {
                SeparatingAxis::First(axis) => first_axis_gap_from(x, y, rel, axis, sup),
                SeparatingAxis::Second(axis) => second_axis_gap_from(x, y, rel, axis, sup),
            };
            if gap < 0.0 {
                stats.axis_reused += 1;
                return None;
            }
        }
        let mut best = (f32::MAX, Vec3::ZERO);
        for (axis, &(n, _)) in x.planes.iter().enumerate() {
            stats.axis_tests += 1;
            let o = first_axis_gap_from(x, y, rel, axis, sup);
            if o < 0.0 {
                memo.remember(parts, SeparatingAxis::First(axis));
                return None;
            }
            if o < best.0 {
                best = (o, n);
            }
        }
        for (axis, &(m, _)) in y.planes.iter().enumerate() {
            stats.axis_tests += 1;
            let o = second_axis_gap_from(x, y, rel, axis, sup);
            if o < 0.0 {
                memo.remember(parts, SeparatingAxis::Second(axis));
                return None;
            }
            if o < best.0 {
                best = (o, scale(m, -1.0));
            }
        }
        Some((best.1, best.0))
    }

    #[derive(Clone, Default)]
    pub struct PairMemo {
        pub separators: SeparatorMemo,
        pub supports: Supports,
    }

    impl PairMemo {
        pub fn reset(&mut self, separators: bool) {
            self.separators.enabled = separators;
            self.separators.entries.clear();
            self.separators.next = 0;
            self.supports.clear();
        }
    }

    pub fn narrow(
        a: (&Body, &Geom),
        b: (&Body, &Geom),
        salt: usize,
        skip_in_a: Option<Vec3>,
        skip_in_b: Option<Vec3>,
        memo: &mut PairMemo,
        stats: &mut CollisionStats,
    ) -> Option<(Vec3, f32)> {
        let (a, ga) = a;
        let (b, gb) = b;
        let deeper = |best: Option<(Vec3, f32)>, c: Option<(Vec3, f32)>| match (best, c) {
            (Some(x), Some(y)) if y.1 > x.1 => Some(y),
            (None, c) => c,
            (best, _) => best,
        };
        match (ga, gb) {
            (Geom::Sphere { offset: oa, radius: ra }, Geom::Sphere { offset: ob, radius: rb }) => {
                sphere_sphere(add(a.position, *oa), *ra, add(b.position, *ob), *rb, salt)
            }
            (Geom::Sphere { offset, radius }, Geom::Parts(parts, _)) => {
                let q = sub(add(a.position, *offset), b.position);
                let mut best = None;
                for p in parts {
                    if skip_in_b.is_some_and(|s| p.contains(sub(s, b.position))) {
                        continue;
                    }
                    let d = sub(q, p.centre);
                    let reach = radius + p.radius;
                    if dot(d, d) < reach * reach {
                        best = deeper(best, sphere_part(q, *radius, p));
                    }
                }
                best
            }
            (Geom::Parts(..), Geom::Sphere { .. }) => {
                narrow((b, gb), (a, ga), salt, skip_in_b, skip_in_a, memo, stats)
                    .map(|(n, d)| (scale(n, -1.0), d))
            }
            (Geom::Parts(pa, ball_a), Geom::Parts(pb, ball_b)) => {
                let rel = sub(b.position, a.position);
                let apart = Apart::new(*ball_a, *ball_b, rel, Vec3::ZERO);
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
                        if balls_meet(x, y, rel) && !skip_b.has(iy) {
                            let sup = memo.supports.of((ix, iy), x.planes.len() + y.planes.len());
                            let found = part_part_supported(x, y, rel, (ix, iy), &mut memo.separators, sup, stats);
                            best = deeper(best, found);
                        }
                    }
                }
                best
            }
        }
    }

    pub fn overlap(
        a: &Body,
        ga: &Geom,
        b: &Body,
        gb: &Geom,
        salt: usize,
        memo: &mut PairMemo,
        stats: &mut CollisionStats,
    ) -> Option<(Vec3, f32)> {
        let inside_b = (a.moving && !b.moving).then(|| reference_point(a, ga));
        let inside_a = (b.moving && !a.moving).then(|| reference_point(b, gb));
        narrow((a, ga), (b, gb), salt, inside_a, inside_b, memo, stats)
    }

    pub fn cell_key(x: i32, z: i32) -> u64 {
        let bias = i64::from(i32::MAX) + 1;
        (((i64::from(x) + bias) as u64) << 32) | (i64::from(z) + bias) as u64
    }

    pub fn cell_of(v: f32) -> i32 {
        (v / GRID_CELL).floor().clamp(-1.0e9, 1.0e9) as i32
    }

    pub fn body_cells(lo: [f32; 3], hi: [f32; 3]) -> Option<usize> {
        if !lo.into_iter().chain(hi).all(f32::is_finite) {
            return None;
        }
        let width = u64::try_from(i64::from(cell_of(hi[0])) - i64::from(cell_of(lo[0])) + 1).ok()?;
        let depth = u64::try_from(i64::from(cell_of(hi[2])) - i64::from(cell_of(lo[2])) + 1).ok()?;
        let count = width.checked_mul(depth)?;
        (count <= MAX_BODY_CELLS).then_some(count as usize)
    }

    pub fn bounds_of(position: Vec3, rotation: &Mat3, shape: Shape) -> ([f32; 3], [f32; 3]) {
        match shape {
            Shape::None => ([0.0; 3], [0.0; 3]),
            Shape::Sphere { radius } => (
                [position.x - radius, position.y - radius, position.z - radius],
                [position.x + radius, position.y + radius, position.z + radius],
            ),
            Shape::Box { centre, half } => {
                let r = rotation;
                let axes = [r.right, r.up, r.front];
                let mut c = [position.x, position.y, position.z];
                let mut ext = [0.0f32; 3];
                for (k, axis) in axes.iter().enumerate() {
                    c[0] += axis.x * centre[k];
                    c[1] += axis.y * centre[k];
                    c[2] += axis.z * centre[k];
                    ext[0] += axis.x.abs() * half[k];
                    ext[1] += axis.y.abs() * half[k];
                    ext[2] += axis.z.abs() * half[k];
                }
                ([c[0] - ext[0], c[1] - ext[1], c[2] - ext[2]], [c[0] + ext[0], c[1] + ext[1], c[2] + ext[2]])
            }
            Shape::Hull { centre, radius, .. } => {
                let c = add(position, rotate(rotation, centre));
                ([c.x - radius, c.y - radius, c.z - radius], [c.x + radius, c.y + radius, c.z + radius])
            }
        }
    }

    pub fn broadphase_pairs(bodies: &[Body]) -> (Vec<(u32, u32)>, bool) {
        if !bodies.iter().any(|b| b.moving) {
            return (Vec::new(), false);
        }
        let mut limited = false;
        let mut cells: Vec<(u64, u32)> = Vec::new();
        for (i, b) in bodies.iter().enumerate() {
            let Some(count) = body_cells(b.lo, b.hi) else { continue };
            if cells.len().saturating_add(count) > MAX_GRID_CELLS {
                limited = true;
                break;
            }
            let (x0, x1, z0, z1) = (cell_of(b.lo[0]), cell_of(b.hi[0]), cell_of(b.lo[2]), cell_of(b.hi[2]));
            for x in x0..=x1 {
                for z in z0..=z1 {
                    cells.push((cell_key(x, z), i as u32));
                }
            }
        }
        cells.sort_unstable();
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        'candidates: for (i, b) in bodies.iter().enumerate().filter(|(_, b)| b.moving) {
            if body_cells(b.lo, b.hi).is_none() {
                continue;
            }
            let (x0, x1, z0, z1) = (cell_of(b.lo[0]), cell_of(b.hi[0]), cell_of(b.lo[2]), cell_of(b.hi[2]));
            for x in x0..=x1 {
                for z in z0..=z1 {
                    let key = cell_key(x, z);
                    let from = cells.partition_point(|c| c.0 < key);
                    for &(_, j) in cells[from..].iter().take_while(|c| c.0 == key) {
                        let j = j as usize;
                        let o = &bodies[j];
                        let overlap = (0..3).all(|a| b.lo[a] <= o.hi[a] && o.lo[a] <= b.hi[a]);
                        if j != i && overlap && (!o.moving || j > i) {
                            if pairs.len() >= MAX_CANDIDATE_PAIRS {
                                limited = true;
                                break 'candidates;
                            }
                            pairs.push((i.min(j) as u32, i.max(j) as u32));
                        }
                    }
                }
            }
        }
        pairs.sort_unstable();
        pairs.dedup();
        (pairs, limited)
    }

    pub fn hulls_fingerprint(hulls: &BTreeMap<String, Arc<CollisionModel>>) -> u64 {
        if hulls.is_empty() {
            return 0;
        }
        let mut bytes = Vec::new();
        for (key, hull) in hulls.iter() {
            bytes.extend_from_slice(key.as_bytes());
            bytes.push(0);
            bytes.extend_from_slice(&hull.fingerprint().expect("encodes").to_le_bytes());
        }
        regia_phys_core::snap::fnv1a(&bytes)
    }
}

fn sv(v: Vec3) -> source::Vec3 {
    source::Vec3::new(v.x, v.y, v.z)
}

fn sm(b: Basis3) -> source::Mat3 {
    source::Mat3 {
        right: sv(b.right),
        up: sv(b.up),
        front: sv(b.front),
    }
}

fn ss(s: ColliderShape) -> source::Shape {
    match s {
        ColliderShape::None => source::Shape::None,
        ColliderShape::Sphere { radius } => source::Shape::Sphere { radius },
        ColliderShape::Box { centre, half } => source::Shape::Box { centre, half },
        ColliderShape::Hull { centre, radius, wall } => source::Shape::Hull { centre, radius, wall },
    }
}

fn bits_match_zero_safe(port: f32, orig: f32) -> bool {
    port.to_bits() == orig.to_bits() || (port.to_bits() == 0 && orig == 0.0)
}

fn contact_bits_eq(port: Option<(Vec3, f32)>, orig: Option<(source::Vec3, f32)>) -> bool {
    match (port, orig) {
        (None, None) => true,
        (Some((pn, pd)), Some((on, od))) => {
            bits_match_zero_safe(pn.x, on.x)
                && bits_match_zero_safe(pn.y, on.y)
                && bits_match_zero_safe(pn.z, on.z)
                && bits_match_zero_safe(pd, od)
        }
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

fn rand_basis(rng: &mut Rng) -> Basis3 {
    let yaw = (rng.f32() * 2.0 - 1.0) * 0.7;
    let pitch = (rng.f32() * 2.0 - 1.0) * 0.5;
    let (sy, cy) = sin_cos_small(yaw);
    let (sp, cp) = sin_cos_small(pitch);
    // Orthonormal right-handed basis built from yaw then pitch.
    let right = Vec3::new(cy, 0.0, -sy);
    let up = Vec3::new(-sy * sp, cp, -cy * sp);
    let front = Vec3::new(sy * cp, sp, cy * cp);
    Basis3 { right, up, front }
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
        let mut pts = Vec::with_capacity(12);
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

#[test]
fn oracle_bounds_and_rotate() {
    let mut rng = Rng::new(0x0600_0001);
    for case in 0..12_000u32 {
        let pos = rand_vec(&mut rng, 500.0);
        let rot = rand_basis(&mut rng);
        let v = [
            (rng.f32() * 2.0 - 1.0) * 10.0,
            (rng.f32() * 2.0 - 1.0) * 10.0,
            (rng.f32() * 2.0 - 1.0) * 10.0,
        ];
        let pr = port_rotate(&rot, v);
        let sr = source::rotate(&sm(rot), v);
        assert_eq!(
            [pr.x.to_bits(), pr.y.to_bits(), pr.z.to_bits()],
            [sr.x.to_bits(), sr.y.to_bits(), sr.z.to_bits()],
            "rotate case {case}"
        );

        let shape = match case % 4 {
            0 => ColliderShape::None,
            1 => ColliderShape::Sphere {
                radius: rng.f32() * 15.0,
            },
            2 => ColliderShape::Box {
                centre: v,
                half: [
                    0.1 + rng.f32() * 5.0,
                    0.1 + rng.f32() * 5.0,
                    0.1 + rng.f32() * 5.0,
                ],
            },
            _ => ColliderShape::Hull {
                centre: v,
                radius: 0.5 + rng.f32() * 12.0,
                wall: 0.5 + rng.f32() * 12.0,
            },
        };
        let (plo, phi) = port_bounds_of(pos, &rot, shape);
        let (slo, shi) = source::bounds_of(sv(pos), &sm(rot), ss(shape));
        assert_eq!(plo.map(f32::to_bits), slo.map(f32::to_bits), "bounds lo {case}");
        assert_eq!(phi.map(f32::to_bits), shi.map(f32::to_bits), "bounds hi {case}");
    }
}

#[test]
fn oracle_sphere_sphere() {
    let mut rng = Rng::new(0x0600_0002);
    let up = partner_fixture().up;
    for case in 0..15_000usize {
        let ca = rand_vec(&mut rng, 100.0);
        let cb = if case.is_multiple_of(17) {
            // Exact or near-coincident to exercise STACK_DIRS.
            ca + rand_vec(&mut rng, 1e-5)
        } else {
            ca + rand_vec(&mut rng, 6.0)
        };
        let ra = 0.2 + rng.f32() * 3.0;
        let rb = 0.2 + rng.f32() * 3.0;
        let p = port_sphere_sphere(ca, ra, cb, rb, case, up);
        let s = source::sphere_sphere(sv(ca), ra, sv(cb), rb, case);
        assert!(
            contact_bits_eq(p, s),
            "sphere_sphere case {case}: port={p:?} src={s:?}"
        );
    }
}

#[test]
fn oracle_sphere_part() {
    let mut rng = Rng::new(0x0600_0003);
    let mut pool = PortGeomPool::default();
    let mut models = Vec::new();
    for _ in 0..10 {
        models.push(make_random_model(&mut rng, 2));
    }

    for case in 0..15_000usize {
        let rot = rand_basis(&mut rng);
        let (p_part, s_part): (PortWorldPart, source::WorldPart) = if case.is_multiple_of(2) {
            let c = [
                (rng.f32() * 2.0 - 1.0) * 2.0,
                (rng.f32() * 2.0 - 1.0) * 2.0,
                (rng.f32() * 2.0 - 1.0) * 2.0,
            ];
            let h = [
                0.3 + rng.f32() * 2.5,
                0.3 + rng.f32() * 2.5,
                0.3 + rng.f32() * 2.5,
            ];
            (port_box_part(&rot, c, h), source::box_part(&sm(rot), c, h))
        } else {
            let m = &models[case % models.len()];
            let mut pp = port_world_parts(m, &rot, &mut pool);
            let mut sp = source::world_parts(m, &sm(rot));
            let idx = (case / 2) % pp.len();
            let p_one = pp.swap_remove(idx);
            let s_one = sp.swap_remove(idx);
            pool.give_back(pp);
            (p_one, s_one)
        };

        let q = rand_vec(&mut rng, 5.5);
        let r = 0.1 + rng.f32() * 2.5;
        let p_res = port_sphere_part(q, r, &p_part, partner_fixture().sphere_face_slack);
        let s_res = source::sphere_part(sv(q), r, &s_part);
        assert!(
            contact_bits_eq(p_res, s_res),
            "sphere_part case {case}: port={p_res:?} src={s_res:?}"
        );

        // Also check closest_on_segment on an edge of the part.
        if let Some(&[a, b]) = p_part.edges.first() {
            let pa = p_part.verts[a as usize];
            let pb = p_part.verts[b as usize];
            let pc = port_closest_on_segment(q, pa, pb);
            let sc = source::closest_on_segment(sv(q), sv(pa), sv(pb));
            assert!(
                bits_match_zero_safe(pc.x, sc.x)
                    && bits_match_zero_safe(pc.y, sc.y)
                    && bits_match_zero_safe(pc.z, sc.z),
                "closest_on_segment case {case}: port={pc:?} src={sc:?}"
            );
        }
    }
}

#[test]
fn oracle_sat_part_part_and_narrow_with_and_without_memo() {
    let mut rng = Rng::new(0x0600_0004);
    let params_cached = partner_fixture();
    let params_uncached = ContactParams {
        separator_cache: false,
        ..params_cached
    };

    let mut models = Vec::new();
    for _ in 0..8 {
        models.push(make_random_model(&mut rng, 3));
    }

    // 1. Direct part_part_supported (6,000 cases x 2 cache modes = 12,000 evaluations).
    for case in 0..6_000usize {
        let rot_a = rand_basis(&mut rng);
        let rot_b = rand_basis(&mut rng);
        let ca = [
            (rng.f32() * 2.0 - 1.0) * 1.5,
            (rng.f32() * 2.0 - 1.0) * 1.5,
            (rng.f32() * 2.0 - 1.0) * 1.5,
        ];
        let ha = [
            0.4 + rng.f32() * 2.0,
            0.4 + rng.f32() * 2.0,
            0.4 + rng.f32() * 2.0,
        ];
        let cb = [
            (rng.f32() * 2.0 - 1.0) * 1.5,
            (rng.f32() * 2.0 - 1.0) * 1.5,
            (rng.f32() * 2.0 - 1.0) * 1.5,
        ];
        let hb = [
            0.4 + rng.f32() * 2.0,
            0.4 + rng.f32() * 2.0,
            0.4 + rng.f32() * 2.0,
        ];
        let pa = port_box_part(&rot_a, ca, ha);
        let pb = port_box_part(&rot_b, cb, hb);
        let sa = source::box_part(&sm(rot_a), ca, ha);
        let sb = source::box_part(&sm(rot_b), cb, hb);

        for cached in [false, true] {
            let mut p_memo = PortSeparatorMemo::with_enabled(cached);
            let mut s_memo = source::SeparatorMemo {
                enabled: cached,
                ..Default::default()
            };
            let mut p_sup = PortSupports::default();
            let mut s_sup = source::Supports::default();
            let mut p_stats = CollisionStats::default();
            let mut s_stats = source::CollisionStats::default();

            let base_rel = rand_vec(&mut rng, 5.0);
            for step in 0..2 {
                let rel = base_rel + Vec3::new(step as f32 * 0.2, 0.0, step as f32 * -0.15);
                let ps = p_sup.of((0, 0), pa.planes.len() + pb.planes.len());
                let ss_buf = s_sup.of((0, 0), sa.planes.len() + sb.planes.len());
                let p_res =
                    port_part_part_supported((&pa, &pb), rel, (0, 0), &mut p_memo, ps, &mut p_stats, false);
                let s_res =
                    source::part_part_supported(&sa, &sb, sv(rel), (0, 0), &mut s_memo, ss_buf, &mut s_stats);
                assert!(
                    contact_bits_eq(p_res, s_res),
                    "part_part_supported case {case} cached={cached} step={step}: port={p_res:?} src={s_res:?}"
                );
                assert_eq!(p_stats.axis_tests, s_stats.axis_tests);
                assert_eq!(p_stats.axis_reused, s_stats.axis_reused);
            }
        }
    }

    // 2. Full narrow / overlap across Sphere, Box and multi-part Hull shapes (10,000 cases).
    let mut pool = PortGeomPool::default();
    for case in 0..10_000usize {
        let pos_a = rand_vec(&mut rng, 20.0);
        let pos_b = pos_a + rand_vec(&mut rng, 7.0);
        let rot_a = rand_basis(&mut rng);
        let rot_b = rand_basis(&mut rng);

        let make_shape =
            |k: usize, rng: &mut Rng, models: &[CollisionModel]| -> (ColliderShape, Option<usize>) {
                match k % 3 {
                    0 => (
                        ColliderShape::Sphere {
                            radius: 0.5 + rng.f32() * 2.5,
                        },
                        None,
                    ),
                    1 => (
                        ColliderShape::Box {
                            centre: [rng.f32() - 0.5, rng.f32() - 0.5, rng.f32() - 0.5],
                            half: [
                                0.5 + rng.f32() * 2.0,
                                0.5 + rng.f32() * 1.5,
                                0.5 + rng.f32() * 2.0,
                            ],
                        },
                        None,
                    ),
                    _ => {
                        let mi = (rng.next_u32() as usize) % models.len();
                        let m = &models[mi];
                        (
                            ColliderShape::Hull {
                                centre: m.centre,
                                radius: m.radius,
                                wall: m.radius,
                            },
                            Some(mi),
                        )
                    }
                }
            };

        let (sh_a, ma) = make_shape(case, &mut rng, &models);
        let (sh_b, mb) = make_shape(case / 3, &mut rng, &models);
        let moving_a = !case.is_multiple_of(5);
        let moving_b = !(case + 2).is_multiple_of(7);

        let body_a = CollideBody::new(
            EntityId {
                index: 1,
                generation: 0,
            },
            pos_a,
            rot_a,
            sh_a,
            1.0,
            moving_a,
            (),
        );
        let body_b = CollideBody::new(
            EntityId {
                index: 2,
                generation: 0,
            },
            pos_b,
            rot_b,
            sh_b,
            1.0,
            moving_b,
            (),
        );
        let src_a = source::Body {
            position: sv(pos_a),
            rotation: sm(rot_a),
            shape: ss(sh_a),
            moving: moving_a,
            lo: body_a.lo,
            hi: body_a.hi,
        };
        let src_b = source::Body {
            position: sv(pos_b),
            rotation: sm(rot_b),
            shape: ss(sh_b),
            moving: moving_b,
            lo: body_b.lo,
            hi: body_b.hi,
        };

        let p_ga = port_geom_of(&body_a, ma.map(|i| &models[i]), &mut pool);
        let p_gb = port_geom_of(&body_b, mb.map(|i| &models[i]), &mut pool);
        let s_ga = source::geom_of(&src_a, ma.map(|i| &models[i]));
        let s_gb = source::geom_of(&src_b, mb.map(|i| &models[i]));

        let params = if case.is_multiple_of(2) {
            &params_cached
        } else {
            &params_uncached
        };
        let mut p_memo = PortPairMemo::default();
        p_memo.reset(params);
        let mut s_memo = source::PairMemo::default();
        s_memo.reset(params.separator_cache);
        let mut p_stats = CollisionStats::default();
        let mut s_stats = source::CollisionStats::default();

        let p_ov = port_overlap(
            (&body_a, &p_ga),
            (&body_b, &p_gb),
            case,
            params,
            &mut p_memo,
            &mut p_stats,
        );
        let s_ov = source::overlap(&src_a, &s_ga, &src_b, &s_gb, case, &mut s_memo, &mut s_stats);
        assert!(
            contact_bits_eq(p_ov, s_ov),
            "overlap case {case}: port={p_ov:?} src={s_ov:?}"
        );
        assert_eq!(p_stats.axis_tests, s_stats.axis_tests);

        // Also test narrow with explicit skip points.
        let skip_a = Some(pos_b);
        let skip_b = None;
        let p_nw = port_narrow(
            (&body_a, &p_ga),
            (&body_b, &p_gb),
            case,
            (skip_a, skip_b),
            params,
            &mut p_memo,
            &mut p_stats,
        );
        let s_nw = source::narrow(
            (&src_a, &s_ga),
            (&src_b, &s_gb),
            case,
            skip_a.map(sv),
            None,
            &mut s_memo,
            &mut s_stats,
        );
        assert!(
            contact_bits_eq(p_nw, s_nw),
            "narrow case {case}: port={p_nw:?} src={s_nw:?}"
        );

        let mut geoms = vec![Some(p_ga), Some(p_gb)];
        pool.recycle(&mut geoms);
    }
}

#[test]
fn oracle_segment_part_and_ball_apart() {
    let mut rng = Rng::new(0x0600_0005);
    for case in 0..12_000usize {
        let rot = rand_basis(&mut rng);
        let c = [rng.f32() - 0.5, rng.f32() - 0.5, rng.f32() - 0.5];
        let h = [
            0.5 + rng.f32() * 2.0,
            0.5 + rng.f32() * 2.0,
            0.5 + rng.f32() * 2.0,
        ];
        let p_part = port_box_part(&rot, c, h);
        let s_part = source::box_part(&sm(rot), c, h);

        let pos = rand_vec(&mut rng, 50.0);
        let p0 = pos + rand_vec(&mut rng, 8.0);
        let d = rand_vec(&mut rng, 12.0);
        let pad = rng.f32() * 1.5;

        let p_hit = port_segment_part(p0, d, pos, &p_part, pad);
        let s_hit = source::segment_part(sv(p0), sv(d), sv(pos), &s_part, pad);
        match (p_hit, s_hit) {
            (None, None) => {}
            (Some(pt), Some(st)) => {
                assert!(
                    bits_match_zero_safe(pt, st),
                    "segment_part case {case}: port={pt:?} src={st:?}"
                );
            }
            _ => panic!("segment_part mismatch case {case}: port={p_hit:?} src={s_hit:?}"),
        }

        // Compare Ball::of, Apart, balls_meet and balls_meet_along.
        let p_b = port_box_part(&rand_basis(&mut rng), c, h);
        let s_b = source::box_part(&sm(rot), c, h);
        let _ = s_b;
        let rot2 = rand_basis(&mut rng);
        let p_other = port_box_part(&rot2, c, h);
        let s_other = source::box_part(&sm(rot2), c, h);
        let _ = p_b;

        let rel = rand_vec(&mut rng, 10.0);
        assert_eq!(
            port_balls_meet(&p_part, &p_other, rel),
            source::balls_meet(&s_part, &s_other, sv(rel)),
            "balls_meet case {case}"
        );
        assert_eq!(
            port_balls_meet_along(&p_part, &p_other, rel, d),
            source::balls_meet_along(&s_part, &s_other, sv(rel), sv(d)),
            "balls_meet_along case {case}"
        );

        let p_ba = PortBall::of(std::slice::from_ref(&p_part));
        let p_bb = PortBall::of(std::slice::from_ref(&p_other));
        let s_ba = source::Ball::of(std::slice::from_ref(&s_part));
        let s_bb = source::Ball::of(std::slice::from_ref(&s_other));
        assert_eq!(p_ba.radius.to_bits(), s_ba.radius.to_bits());
        let p_ap = PortApart::new(p_ba, p_bb, rel, d);
        let s_ap = source::Apart::new(s_ba, s_bb, sv(rel), sv(d));
        assert_eq!(
            p_ap.as_ref().map(PortApart::bodies),
            s_ap.as_ref().map(source::Apart::bodies)
        );
        assert_eq!(
            p_ap.as_ref().map(|a| a.piece(&p_part)),
            s_ap.as_ref().map(|a| a.piece(&s_part))
        );
    }
}

#[test]
fn oracle_sorted_cell_broadphase_and_cell_keys() {
    let mut rng = Rng::new(0x0600_0006);
    let params = partner_fixture();

    // Cell keys and cell_of over 10,000 values.
    for case in 0..10_000usize {
        let x = rng.next_u32() as i32;
        let z = rng.next_u32() as i32;
        assert_eq!(port_cell_key(x, z), source::cell_key(x, z), "cell_key {case}");
        let v = (rng.f32() * 2.0 - 1.0) * 50_000.0;
        assert_eq!(port_cell_of(v, params.cell), source::cell_of(v), "cell_of {case}");
    }

    // 200 multi-body scenes (20..120 bodies each, >13,000 bodies total).
    let mut bp = SortedCellBroadphase::from_params(&params);
    for scene in 0..200usize {
        let count = 20 + (rng.next_u32() as usize % 101);
        let mut p_bodies = Vec::with_capacity(count);
        let mut s_bodies = Vec::with_capacity(count);
        for i in 0..count {
            let pos = rand_vec(&mut rng, 80.0);
            let rot = rand_basis(&mut rng);
            let shape = match i % 3 {
                0 => ColliderShape::Sphere {
                    radius: 0.5 + rng.f32() * 8.0,
                },
                1 => ColliderShape::Box {
                    centre: [0.0; 3],
                    half: [
                        1.0 + rng.f32() * 6.0,
                        1.0 + rng.f32() * 4.0,
                        1.0 + rng.f32() * 6.0,
                    ],
                },
                _ => ColliderShape::Hull {
                    centre: [rng.f32() - 0.5, 0.0, rng.f32() - 0.5],
                    radius: 1.0 + rng.f32() * 7.0,
                    wall: 2.0,
                },
            };
            let moving = !i.is_multiple_of(4);
            let pb = CollideBody::new(
                EntityId {
                    index: i as u32,
                    generation: 0,
                },
                pos,
                rot,
                shape,
                1.0,
                moving,
                (),
            );
            assert_eq!(
                port_body_cells(pb.lo, pb.hi, params.cell, params.up, params.limits.max_body_cells),
                source::body_cells(pb.lo, pb.hi)
            );
            s_bodies.push(source::Body {
                position: sv(pos),
                rotation: sm(rot),
                shape: ss(shape),
                moving,
                lo: pb.lo,
                hi: pb.hi,
            });
            p_bodies.push(pb);
        }

        let mut p_pairs = Vec::new();
        let mut stats = CollisionStats::default();
        bp.collect_pairs(&p_bodies, &mut p_pairs, &mut stats);
        let (s_pairs, s_limited) = source::broadphase_pairs(&s_bodies);
        assert_eq!(p_pairs, s_pairs, "broadphase pairs mismatch in scene {scene}");
        assert_eq!(
            stats.broadphase_limited, s_limited,
            "limited flag mismatch in scene {scene}"
        );
        assert_eq!(stats.pairs, s_pairs.len());
    }
}

#[test]
fn oracle_hulls_fingerprint() {
    let mut rng = Rng::new(0x0600_0007);
    let mut models = Vec::new();
    for _ in 0..8 {
        models.push(make_random_model(&mut rng, 2));
    }
    let names = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
    ];
    for case in 0..10_000usize {
        let mut reg = HullRegistry::new();
        let mut map: BTreeMap<String, Arc<CollisionModel>> = BTreeMap::new();
        let n = (rng.next_u32() as usize) % (names.len() + 1);
        for _ in 0..n {
            let k = names[(rng.next_u32() as usize) % names.len()];
            let m = models[(rng.next_u32() as usize) % models.len()].clone();
            reg.register(k, m.clone());
            map.insert(k.to_ascii_lowercase(), Arc::new(m));
        }
        assert_eq!(
            reg.fingerprint().expect("fingerprint"),
            source::hulls_fingerprint(&map),
            "hulls_fingerprint case {case}"
        );
    }
}
