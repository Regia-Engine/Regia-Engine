// SPDX-License-Identifier: MPL-2.0
//! Radial impulse and force tests against a brute-force world (spheres and axis-aligned boxes): each
//! falloff rule, occlusion, the application points, controllers, layers, the escape hook, force blasts
//! across a snapshot, every invalid parameter class through every entry point, every field of a field
//! snapshot corrupted one at a time (and each damaged frame), bit-identical replay at 1, 2, 4, 8 and 16
//! evaluation workers in both modes, and a locked det golden.

use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Vec3, clamp};
use regia_phys_core::radial::{
    ActiveBlast, ApplicationPoint, BOX3D_MIN_DIRECTION_SQ, BodyScale, Falloff, MAX_CURVE_KNOTS,
    MAX_FIELD_BLASTS, NoHooks, Occlusion, RadialBodies, RadialBodyKind, RadialClosestPoint, RadialError,
    RadialField, RadialHit, RadialHooks, RadialOverlap, RadialOverride, RadialParams, RadialPlan, RadialRay,
    RadialSample, RayHit, SampleResult, ShapeRef, Strength, explode,
};
use regia_phys_core::state;
use regia_phys_core::state::{DetReadLimits, DetState, DetStateError, DetWriter, HEADER_LEN, SnapshotKind};
use regia_phys_core::{DetMath, Mode, PinnedLibm};

/// `π` as the nearest f32.
const PI: f32 = std::f32::consts::PI;

#[derive(Clone, Debug)]
enum Geom {
    Sphere { r: f32 },
    Cuboid { half: Vec3 },
}

#[derive(Clone, Debug)]
struct Shape {
    id: u32,
    offset: Vec3,
    geom: Geom,
    layers: u64,
    scale: f32,
}

#[derive(Clone, Debug)]
struct Body {
    id: u32,
    kind: RadialBodyKind,
    pos: Vec3,
    vel: Vec3,
    ang: Vec3,
    mass: f32,
    inv_mass: f32,
    inv_inertia: f32,
    awake: bool,
    shapes: Vec<Shape>,
}

/// Bodies held in insertion order (not id order), so the core's sorting is what orders the result.
#[derive(Clone, Debug, Default)]
struct TestWorld {
    bodies: Vec<Body>,
}

impl TestWorld {
    fn add(&mut self, id: u32, kind: RadialBodyKind, pos: Vec3, mass: f32, shapes: Vec<Shape>) {
        let inv = if kind == RadialBodyKind::Dynamic && mass > 0.0 {
            1.0 / mass
        } else {
            0.0
        };
        self.bodies.push(Body {
            id,
            kind,
            pos,
            vel: Vec3::ZERO,
            ang: Vec3::ZERO,
            mass,
            inv_mass: inv,
            inv_inertia: inv,
            awake: false,
            shapes,
        });
    }

    fn body(&self, id: u32) -> Option<&Body> {
        self.bodies.iter().find(|b| b.id == id)
    }

    fn shape(&self, body: u32, shape: u32) -> Option<(&Body, &Shape)> {
        let b = self.body(body)?;
        Some((b, b.shapes.iter().find(|s| s.id == shape)?))
    }

    fn vel(&self, id: u32) -> Vec3 {
        self.body(id).map_or(Vec3::ZERO, |b| b.vel)
    }

    /// Positions advance by `dt · vel` (enough state for a force blast's later ticks to see motion).
    fn step(&mut self, dt: f32) {
        for b in &mut self.bodies {
            if b.kind == RadialBodyKind::Dynamic {
                b.pos += dt * b.vel;
            }
        }
    }
}

impl StateHash for TestWorld {
    fn hash_into(&self, mix: &mut Mix) {
        let mut ids: Vec<usize> = (0..self.bodies.len()).collect();
        ids.sort_by_key(|&i| self.bodies[i].id);
        for i in ids {
            let b = &self.bodies[i];
            mix.u64(u64::from(b.id));
            b.pos.hash_into(mix);
            b.vel.hash_into(mix);
            b.ang.hash_into(mix);
            mix.u64(u64::from(b.awake));
        }
    }
}

fn sphere(id: u32, offset: Vec3, r: f32) -> Shape {
    Shape {
        id,
        offset,
        geom: Geom::Sphere { r },
        layers: 1,
        scale: 1.0,
    }
}

fn cuboid(id: u32, offset: Vec3, half: Vec3) -> Shape {
    Shape {
        id,
        offset,
        geom: Geom::Cuboid { half },
        layers: 1,
        scale: 1.0,
    }
}

fn sqrt(x: f32) -> f32 {
    PinnedLibm.sqrt(x)
}

impl RadialBodies for TestWorld {
    fn kind(&self, body: u32) -> RadialBodyKind {
        self.body(body).map_or(RadialBodyKind::Static, |b| b.kind)
    }
    fn center_of_mass(&self, body: u32) -> Vec3 {
        self.body(body).map_or(Vec3::ZERO, |b| b.pos)
    }
    fn mass(&self, body: u32) -> f32 {
        self.body(body).map_or(0.0, |b| b.mass)
    }
    fn apply_impulse_at_point(&mut self, body: u32, impulse: Vec3, point: Vec3, wake: bool) {
        if let Some(b) = self.bodies.iter_mut().find(|b| b.id == body) {
            b.vel += b.inv_mass * impulse;
            let r = point - b.pos;
            b.ang += b.inv_inertia * r.cross(impulse);
            b.awake |= wake;
        }
    }
}

impl RadialOverlap for TestWorld {
    /// Brute force over bounding spheres, newest body first and every hit twice, so the core's sort and
    /// dedup are exercised.
    fn overlap_sphere(&self, center: Vec3, radius: f32, mask: u64, out: &mut Vec<ShapeRef>) {
        for b in self.bodies.iter().rev() {
            for s in b.shapes.iter().rev() {
                if s.layers & mask == 0 {
                    continue;
                }
                let bound = match s.geom {
                    Geom::Sphere { r } => r,
                    Geom::Cuboid { half } => half.length(),
                };
                if (b.pos + s.offset - center).length() <= radius + bound {
                    let r = ShapeRef {
                        body: b.id,
                        shape: s.id,
                        layers: s.layers,
                    };
                    out.push(r);
                    out.push(r);
                }
            }
        }
    }
}

impl RadialClosestPoint for TestWorld {
    fn closest_point(&self, body: u32, shape: u32, p: Vec3) -> (Vec3, f32) {
        let Some((b, s)) = self.shape(body, shape) else {
            return (p, f32::INFINITY);
        };
        let c = b.pos + s.offset;
        match s.geom {
            Geom::Sphere { r } => {
                let v = p - c;
                let l = v.length();
                if l <= r {
                    (p, 0.0)
                } else {
                    (c + (r / l) * v, l - r)
                }
            }
            Geom::Cuboid { half } => {
                let lo = c - half;
                let hi = c + half;
                let q = Vec3::new(
                    clamp(p.x, lo.x, hi.x),
                    clamp(p.y, lo.y, hi.y),
                    clamp(p.z, lo.z, hi.z),
                );
                (q, (p - q).length())
            }
        }
    }
    fn centroid(&self, body: u32, shape: u32) -> Vec3 {
        self.shape(body, shape)
            .map_or(Vec3::ZERO, |(b, s)| b.pos + s.offset)
    }
    fn projected_area(&self, body: u32, shape: u32, dir: Vec3) -> f32 {
        match self.shape(body, shape).map(|(_, s)| &s.geom) {
            Some(Geom::Sphere { r }) => PI * r * r,
            Some(Geom::Cuboid { half }) => {
                let n = dir.abs();
                4.0 * (n.x * half.y * half.z + n.y * half.x * half.z + n.z * half.x * half.y)
            }
            None => 0.0,
        }
    }
    fn shape_scale(&self, body: u32, shape: u32) -> f32 {
        self.shape(body, shape).map_or(0.0, |(_, s)| s.scale)
    }
}

impl RadialRay for TestWorld {
    fn cast_ray(&self, from: Vec3, to: Vec3, mask: u64) -> Option<RayHit> {
        let d = to - from;
        let mut best: Option<RayHit> = None;
        for b in &self.bodies {
            for s in &b.shapes {
                if s.layers & mask == 0 {
                    continue;
                }
                let c = b.pos + s.offset;
                let t = match s.geom {
                    Geom::Sphere { r } => ray_sphere(from, d, c, r),
                    Geom::Cuboid { half } => ray_box(from, d, c - half, c + half),
                };
                let Some(t) = t else { continue };
                let hit = RayHit {
                    body: b.id,
                    shape: s.id,
                    fraction: t,
                };
                best = match best {
                    Some(o) if (o.fraction, o.body, o.shape) <= (t, b.id, s.id) => Some(o),
                    _ => Some(hit),
                };
            }
        }
        best
    }
}

fn ray_sphere(from: Vec3, d: Vec3, c: Vec3, r: f32) -> Option<f32> {
    let f = from - c;
    let cc = f.dot(f) - r * r;
    if cc <= 0.0 {
        return Some(0.0);
    }
    let a = d.dot(d);
    let b = f.dot(d);
    let disc = b * b - a * cc;
    if a <= 0.0 || disc < 0.0 {
        return None;
    }
    let t = (-b - sqrt(disc)) / a;
    (0.0..=1.0).contains(&t).then_some(t)
}

fn ray_box(from: Vec3, d: Vec3, lo: Vec3, hi: Vec3) -> Option<f32> {
    let mut t0 = 0.0f32;
    let mut t1 = 1.0f32;
    for (o, dd, l, h) in [
        (from.x, d.x, lo.x, hi.x),
        (from.y, d.y, lo.y, hi.y),
        (from.z, d.z, lo.z, hi.z),
    ] {
        if dd == 0.0 {
            if o < l || o > h {
                return None;
            }
            continue;
        }
        let a = (l - o) / dd;
        let b = (h - o) / dd;
        t0 = det_max(t0, det_min(a, b));
        t1 = det_min(t1, det_max(a, b));
        if t0 > t1 {
            return None;
        }
    }
    Some(t0)
}

/// One dynamic unit sphere of mass 2 at `pos`, id 1.
fn lone_ball(pos: Vec3) -> TestWorld {
    let mut w = TestWorld::default();
    w.add(
        1,
        RadialBodyKind::Dynamic,
        pos,
        2.0,
        vec![sphere(0, Vec3::ZERO, 0.5)],
    );
    w
}

struct TestHooks;

impl RadialHooks for TestHooks {
    fn falloff(&self, hook: u32, distance: f32, _radius: f32, outer: f32) -> f32 {
        match hook {
            7 => 0.3,
            8 => 1.0 - distance / outer,
            _ => 1.0,
        }
    }
    fn occlusion(&self, hook: u32, _center: Vec3, point: Vec3, _body: u32, _shape: Option<u32>) -> f32 {
        if hook == 5 && point.z > 0.0 { 0.0 } else { 1.0 }
    }
    fn body_scale(&self, hook: u32, body: u32) -> f32 {
        if hook == 2 { 0.5 * body as f32 } else { 1.0 }
    }
    fn escape(&self, hook: u32, sample: &RadialSample) -> RadialOverride {
        match (hook, sample.body) {
            (1, 2) => RadialOverride::Skip,
            (1, 3) => RadialOverride::Replace {
                impulse: Vec3::new(0.0, 9.0, 0.0),
                point: sample.point,
            },
            (1, 4) => RadialOverride::Replace {
                impulse: Vec3::new(f32::NAN, 0.0, 0.0),
                point: sample.point,
            },
            _ => RadialOverride::Keep,
        }
    }
}

fn com_params(falloff: Falloff) -> RadialParams {
    let mut p = RadialParams::new(Vec3::ZERO, 2.0, 2.0, Strength::Impulse(10.0));
    p.falloff = falloff;
    p
}

fn push_x(falloff: Falloff, hooks: &dyn RadialHooks) -> f32 {
    let mut w = lone_ball(Vec3::new(3.0, 0.0, 0.0));
    let out = explode(&mut w, hooks, &com_params(falloff)).expect("valid params");
    assert_eq!(out.pushed.len(), 1);
    assert_eq!(out.pushed[0].point, Vec3::new(3.0, 0.0, 0.0));
    assert_eq!(w.vel(1).x, out.pushed[0].impulse.x * 0.5);
    out.pushed[0].impulse.x
}

#[test]
fn each_falloff_rule_gives_its_documented_factor() {
    // d = 3, radius 2, outer 4, base 10, direction +x exactly.
    assert_eq!(push_x(Falloff::None, &NoHooks), 10.0);
    assert_eq!(push_x(Falloff::Linear, &NoHooks), 10.0 * 0.5);
    assert_eq!(
        push_x(Falloff::InverseSquare { reference: 1.0 }, &NoHooks),
        10.0 * (1.0f32 / 9.0)
    );
    assert_eq!(push_x(Falloff::InverseSquare { reference: 3.5 }, &NoHooks), 10.0);
    let knots = vec![[0.0, 1.0], [0.5, 0.5], [1.0, 0.0]];
    assert_eq!(push_x(Falloff::Curve { knots }, &NoHooks), 10.0 * 0.25);
    assert_eq!(push_x(Falloff::Hook(7), &TestHooks), 10.0 * 0.3f32);
    assert_eq!(push_x(Falloff::Hook(8), &TestHooks), 10.0 * (1.0 - 3.0f32 / 4.0));
}

#[test]
fn linear_falloff_is_full_inside_the_radius_and_nothing_beyond_outer() {
    let p = com_params(Falloff::Linear);
    let mut near = lone_ball(Vec3::new(0.0, 1.5, 0.0));
    let out = explode(&mut near, &NoHooks, &p).expect("valid params");
    assert_eq!(out.pushed[0].impulse, Vec3::new(0.0, 10.0, 0.0));
    assert!(near.body(1).is_some_and(|b| b.awake));
    // The sphere's bound reaches the query, but its center of mass is past `outer`.
    let mut far = lone_ball(Vec3::new(4.25, 0.0, 0.0));
    let out = explode(&mut far, &NoHooks, &p).expect("valid params");
    assert!(out.pushed.is_empty());
    assert!(far.body(1).is_some_and(|b| !b.awake));
}

#[test]
fn box3d_member_pushes_each_shape_at_its_closest_point() {
    let mut w = TestWorld::default();
    let half = Vec3::new(0.5, 0.5, 0.5);
    w.add(
        4,
        RadialBodyKind::Dynamic,
        Vec3::new(3.0, 0.8, 0.0),
        1.0,
        vec![cuboid(0, Vec3::ZERO, half)],
    );
    let p = RadialParams::box3d(Vec3::ZERO, 2.0, 2.0, 1.5, u64::MAX);
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    // The documented order, step by step.
    let q = Vec3::new(2.5, 0.3, 0.0);
    let d = q.length();
    let n = q.normalize();
    let area = 4.0 * (n.x * half.y * half.z + n.y * half.x * half.z + n.z * half.x * half.y);
    let f = clamp((4.0 - d) / 2.0, 0.0, 1.0);
    let m = (((1.5 * area) * f) * 1.0) * 1.0;
    assert_eq!(
        out.pushed,
        vec![RadialHit {
            body: 4,
            shape: Some(0),
            impulse: n.scale(m),
            point: q,
        }]
    );
    // Off-center point: the push also spins the body.
    assert_ne!(w.body(4).map(|b| b.ang), Some(Vec3::ZERO));
}

#[test]
fn closest_point_uses_the_centroid_inside_and_skips_zero_scale_shapes() {
    let mut w = TestWorld::default();
    let mut hidden = sphere(1, Vec3::new(0.0, 0.0, 1.0), 0.25);
    hidden.scale = 0.0;
    w.add(
        1,
        RadialBodyKind::Dynamic,
        Vec3::new(0.5, 0.0, 0.0),
        1.0,
        vec![sphere(0, Vec3::ZERO, 1.0), hidden],
    );
    let mut p = RadialParams::new(Vec3::ZERO, 1.0, 0.0, Strength::Impulse(4.0));
    p.application = ApplicationPoint::ClosestPoint;
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    // The center is inside shape 0: the point is its centroid, the direction +x.
    assert_eq!(
        out.pushed,
        vec![RadialHit {
            body: 1,
            shape: Some(0),
            impulse: Vec3::new(4.0, 0.0, 0.0),
            point: Vec3::new(0.5, 0.0, 0.0),
        }]
    );
}

#[test]
fn fallback_direction_when_the_point_is_the_origin() {
    let mut w = lone_ball(Vec3::ZERO);
    let mut p = com_params(Falloff::None);
    p.fallback_direction = Vec3::new(0.0, 0.0, -1.0);
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    assert_eq!(out.pushed[0].impulse, Vec3::new(0.0, 0.0, -10.0));
}

/// The direction's one floor is the parameter. Above `min_direction_sq` the direction is
/// `s · v` with `s = 1 / sqrt(v · v)` and no second fixed floor, at any length; at or under it the
/// fallback is used, so an exact center never divides by zero.
#[test]
fn direction_floor_is_the_parameter_alone() {
    // Squared length about 1e-36: a normal f32, below linalg's own zero floor (about 1.2e-35).
    let tiny = Vec3::new(1e-18, 0.0, 0.0);
    let mut p = RadialParams::new(Vec3::ZERO, 1.0, 0.0, Strength::Impulse(2.0));
    p.falloff = Falloff::None;
    p.min_direction_sq = 0.0;
    let unit = {
        let s = 1.0 / sqrt(tiny.length_squared());
        Vec3::new(s * tiny.x, s * tiny.y, s * tiny.z)
    };
    assert!(
        unit.x > 0.99 && unit.x < 1.01 && unit.y == 0.0 && unit.z == 0.0,
        "the documented expression is a unit +x push: {unit:?}"
    );

    // Center of mass: an impulse and a force tick both push along +x.
    let mut w = lone_ball(tiny);
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    assert_eq!(out.pushed.len(), 1);
    assert_eq!(out.pushed[0].impulse, unit.scale(2.0));
    let mut f = RadialField::new();
    f.start_force(p.clone(), 2).expect("valid");
    let out = f.apply_tick(&mut w, &NoHooks, 0.5).expect("valid dt");
    assert_eq!(out[0].1.pushed[0].impulse, unit.scale(1.0));

    // Closest point: the center is inside the sphere, so the point is the centroid at `tiny`.
    p.application = ApplicationPoint::ClosestPoint;
    let mut w = lone_ball(tiny);
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    assert_eq!(out.pushed.len(), 1);
    assert_eq!(out.pushed[0].impulse, unit.scale(2.0));
    assert_eq!(out.pushed[0].point, tiny);

    // An exact center with the floor at zero takes the fallback (no `1 / 0`), at either point.
    p.fallback_direction = Vec3::new(0.0, 0.0, -1.0);
    for application in [ApplicationPoint::CenterOfMass, ApplicationPoint::ClosestPoint] {
        p.application = application;
        let mut w = lone_ball(Vec3::ZERO);
        let out = explode(&mut w, &NoHooks, &p).expect("valid params");
        assert_eq!(
            out.pushed[0].impulse,
            Vec3::new(0.0, 0.0, -2.0),
            "{application:?}"
        );
    }

    // The default members keep their own floor: the same tiny offset is under it, so it falls back.
    p.fallback_direction = Vec3::Y;
    let mut default = p.clone();
    default.min_direction_sq = BOX3D_MIN_DIRECTION_SQ;
    let mut w = lone_ball(tiny);
    let out = explode(&mut w, &NoHooks, &default).expect("valid params");
    assert_eq!(out.pushed[0].impulse, Vec3::new(0.0, 2.0, 0.0));
    assert_eq!(
        RadialParams::new(Vec3::ZERO, 1.0, 0.0, Strength::Impulse(1.0)).min_direction_sq,
        BOX3D_MIN_DIRECTION_SQ
    );
    assert_eq!(
        RadialParams::box3d(Vec3::ZERO, 1.0, 0.0, 1.0, u64::MAX).min_direction_sq,
        BOX3D_MIN_DIRECTION_SQ
    );

    // No second floor at any length: `1e-18` to `1e19` (squared lengths `1e-36` to `1e38`, all
    // normal f32) each give the documented expression, within a few ulp of unit.
    let mut m = 1.0f32;
    for _ in 0..18 {
        m /= 10.0;
    }
    let mut floor_zero = p.clone();
    floor_zero.min_direction_sq = 0.0;
    floor_zero.application = ApplicationPoint::CenterOfMass;
    for k in -18..=19 {
        let v = Vec3::new(m, 0.0, 0.0);
        let s = 1.0 / sqrt(v.length_squared());
        let n = Vec3::new(s * v.x, s * v.y, s * v.z);
        assert!(
            (n.x - 1.0).abs() <= 4.0 * f32::EPSILON && n.y == 0.0 && n.z == 0.0,
            "10^{k}: {n:?}"
        );
        // The blast reaches twice as far as the body, so the distance test cannot round it out.
        floor_zero.radius = m;
        floor_zero.falloff_width = m;
        let mut w = lone_ball(v);
        let out = explode(&mut w, &NoHooks, &floor_zero).expect("valid params");
        assert_eq!(out.pushed.len(), 1, "10^{k}");
        assert_eq!(out.pushed[0].impulse, n.scale(2.0), "10^{k}");
        m *= 10.0;
    }
}

#[test]
fn upward_bias_tilts_the_direction_but_not_the_distance() {
    let mut w = lone_ball(Vec3::new(3.0, 0.0, 0.0));
    let mut p = com_params(Falloff::Linear);
    p.upward_bias = 1.0;
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    let n = Vec3::new(3.0, 1.0, 0.0).normalize();
    assert_eq!(out.pushed[0].impulse, n.scale(10.0 * 0.5));
}

#[test]
fn strength_per_mass_is_a_velocity_change() {
    let mut w = lone_ball(Vec3::new(1.0, 0.0, 0.0));
    let mut p = com_params(Falloff::None);
    p.strength = Strength::PerMass(3.0);
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    assert_eq!(out.pushed[0].impulse, Vec3::new(6.0, 0.0, 0.0));
    assert_eq!(w.vel(1), Vec3::new(3.0, 0.0, 0.0));
    // A negative strength pulls.
    p.strength = Strength::Impulse(-2.0);
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    assert_eq!(out.pushed[0].impulse, Vec3::new(-2.0, 0.0, 0.0));
}

/// A ball behind a static wall (id 9) and one in the open.
fn walled() -> TestWorld {
    let mut w = TestWorld::default();
    w.add(
        9,
        RadialBodyKind::Static,
        Vec3::new(1.5, 0.0, 0.0),
        0.0,
        vec![cuboid(0, Vec3::ZERO, Vec3::new(0.1, 1.0, 1.0))],
    );
    w.add(
        1,
        RadialBodyKind::Dynamic,
        Vec3::new(3.0, 0.0, 0.0),
        1.0,
        vec![sphere(0, Vec3::ZERO, 0.5)],
    );
    w.add(
        2,
        RadialBodyKind::Dynamic,
        Vec3::new(-3.0, 0.0, 0.0),
        1.0,
        vec![sphere(0, Vec3::ZERO, 0.5)],
    );
    w
}

#[test]
fn ray_occlusion_scales_blocked_samples_only() {
    for (blocked, expect) in [(0.0f32, 0.0f32), (0.25, 10.0 * 0.25)] {
        let mut w = walled();
        let mut p = com_params(Falloff::None);
        p.occlusion = Occlusion::Ray {
            mask: u64::MAX,
            blocked_scale: blocked,
        };
        let out = explode(&mut w, &NoHooks, &p).expect("valid params");
        let ids: Vec<u32> = out.pushed.iter().map(|h| h.body).collect();
        assert_eq!(ids, vec![1, 2], "ascending body id, the static wall not pushed");
        assert_eq!(out.pushed[0].impulse.x, expect);
        assert_eq!(out.pushed[1].impulse.x, -10.0);
        // A blocked body is still woken: it was in range.
        assert!(w.body(1).is_some_and(|b| b.awake));
    }
    // The wall's layer left out of the ray mask: nothing blocks.
    let mut w = walled();
    let mut p = com_params(Falloff::None);
    p.occlusion = Occlusion::Ray {
        mask: 2,
        blocked_scale: 0.0,
    };
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    assert_eq!(out.pushed[0].impulse.x, 10.0);
}

#[test]
fn occlusion_hook_body_scale_hook_and_escape_hook() {
    let mut w = TestWorld::default();
    for id in 1..=5 {
        let z = if id == 5 { 1.0 } else { 0.0 };
        w.add(
            id,
            RadialBodyKind::Dynamic,
            Vec3::new(1.0, 0.0, z),
            1.0,
            vec![sphere(0, Vec3::ZERO, 0.1)],
        );
    }
    let mut p = com_params(Falloff::None);
    p.occlusion = Occlusion::Hook(5);
    p.body_scale = BodyScale::Hook(2);
    p.escape = Some(1);
    let out = explode(&mut w, &TestHooks, &p).expect("valid params");
    let got: Vec<(u32, Vec3)> = out.pushed.iter().map(|h| (h.body, h.impulse)).collect();
    // 1: scale 0.5. 2: skipped. 3: replaced. 4: replaced with a NaN, dropped. 5: occluded by the hook.
    assert_eq!(
        got,
        vec![
            (1, Vec3::new(5.0, 0.0, 0.0)),
            (3, Vec3::new(0.0, 9.0, 0.0)),
            (5, Vec3::ZERO),
        ]
    );
    assert!(w.body(2).is_some_and(|b| !b.awake));
    assert!(w.body(4).is_some_and(|b| !b.awake));
}

#[test]
fn controllers_are_reported_not_pushed_and_layers_filter() {
    let mut w = TestWorld::default();
    w.add(
        3,
        RadialBodyKind::Controller,
        Vec3::new(1.0, 0.0, 0.0),
        80.0,
        vec![sphere(0, Vec3::ZERO, 0.4)],
    );
    let mut other = sphere(0, Vec3::ZERO, 0.4);
    other.layers = 4;
    w.add(
        2,
        RadialBodyKind::Dynamic,
        Vec3::new(0.0, 1.0, 0.0),
        1.0,
        vec![other],
    );
    w.add(
        1,
        RadialBodyKind::Kinematic,
        Vec3::new(0.0, -1.0, 0.0),
        1.0,
        vec![sphere(0, Vec3::ZERO, 0.4)],
    );
    let mut p = com_params(Falloff::None);
    p.mask = 1;
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    assert!(out.pushed.is_empty());
    assert_eq!(
        out.controllers,
        vec![RadialHit {
            body: 3,
            shape: None,
            impulse: Vec3::new(10.0, 0.0, 0.0),
            point: Vec3::new(1.0, 0.0, 0.0),
        }]
    );
    assert_eq!(w.vel(3), Vec3::ZERO);
    p.mask = 5;
    let out = explode(&mut w, &NoHooks, &p).expect("valid params");
    assert_eq!(out.pushed.iter().map(|h| h.body).collect::<Vec<_>>(), vec![2]);
}

/// The code a refusal names, as an owned string (so every entry point can be compared alike).
fn code_of<T>(r: Result<T, RadialError>) -> Result<(), String> {
    r.map(|_| ()).map_err(|e| e.code().to_owned())
}

/// One way to break otherwise valid parameters.
type Break = fn(&mut RadialParams);

/// One way to break otherwise valid parameters, per `RadialError` of the parameters, with the code
/// it must be refused with.
fn broken_params() -> Vec<(&'static str, Break)> {
    vec![
        ("non_finite_center", |p| p.center.x = f32::NAN),
        ("non_finite_center", |p| p.center.y = f32::NEG_INFINITY),
        ("bad_radius", |p| p.radius = -1.0),
        ("bad_radius", |p| p.radius = f32::NAN),
        ("bad_radius", |p| p.radius = f32::INFINITY),
        // Each is finite; their sum is not.
        ("bad_radius", |p| {
            p.radius = f32::MAX;
            p.falloff_width = f32::MAX;
        }),
        ("bad_falloff_width", |p| p.falloff_width = -0.5),
        ("bad_falloff_width", |p| p.falloff_width = f32::NAN),
        ("bad_falloff_width", |p| p.falloff_width = f32::INFINITY),
        ("bad_reference", |p| {
            p.falloff = Falloff::InverseSquare { reference: -1.0 }
        }),
        ("bad_reference", |p| {
            p.falloff = Falloff::InverseSquare { reference: f32::NAN }
        }),
        ("bad_reference", |p| {
            p.falloff = Falloff::InverseSquare {
                reference: f32::INFINITY,
            }
        }),
        ("curve_empty", |p| p.falloff = Falloff::Curve { knots: vec![] }),
        ("curve_too_long", |p| {
            p.falloff = Falloff::Curve {
                knots: (0..=MAX_CURVE_KNOTS).map(|i| [i as f32, 1.0]).collect(),
            };
        }),
        ("curve_non_finite", |p| {
            p.falloff = Falloff::Curve {
                knots: vec![[0.0, 1.0], [f32::NAN, 0.0]],
            };
        }),
        ("curve_non_finite", |p| {
            p.falloff = Falloff::Curve {
                knots: vec![[0.0, 1.0], [0.5, f32::INFINITY]],
            };
        }),
        ("curve_unsorted", |p| {
            p.falloff = Falloff::Curve {
                knots: vec![[0.5, 1.0], [0.5, 0.0]],
            };
        }),
        ("curve_unsorted", |p| {
            p.falloff = Falloff::Curve {
                knots: vec![[0.75, 1.0], [0.5, 0.0]],
            };
        }),
        ("non_finite_strength", |p| {
            p.strength = Strength::Impulse(f32::NAN)
        }),
        ("non_finite_strength", |p| {
            p.strength = Strength::PerArea(f32::INFINITY)
        }),
        ("non_finite_strength", |p| {
            p.strength = Strength::PerMass(f32::NEG_INFINITY)
        }),
        ("non_finite_bias", |p| p.upward_bias = f32::NAN),
        ("non_finite_bias", |p| p.upward_bias = f32::INFINITY),
        ("non_finite_bias", |p| p.up = Vec3::new(0.0, f32::NAN, 0.0)),
        ("non_finite_bias", |p| p.up = Vec3::new(0.0, 0.0, f32::INFINITY)),
        ("non_finite_fallback", |p| p.fallback_direction.y = f32::NAN),
        ("non_finite_fallback", |p| p.fallback_direction.z = f32::INFINITY),
        ("bad_min_direction", |p| p.min_direction_sq = -1.0),
        ("bad_min_direction", |p| p.min_direction_sq = f32::NAN),
        ("bad_min_direction", |p| p.min_direction_sq = f32::INFINITY),
        ("bad_blocked_scale", |p| p.occlusion = occlusion_ray(f32::NAN)),
        ("bad_blocked_scale", |p| {
            p.occlusion = occlusion_ray(f32::INFINITY)
        }),
        ("bad_blocked_scale", |p| {
            p.occlusion = occlusion_ray(f32::NEG_INFINITY)
        }),
    ]
}

fn occlusion_ray(blocked_scale: f32) -> Occlusion {
    Occlusion::Ray {
        mask: 1,
        blocked_scale,
    }
}

#[test]
fn invalid_params_are_refused_with_a_code() {
    // Every entry point that takes parameters refuses each broken class with its code.
    let mut w = lone_ball(Vec3::new(1.0, 0.0, 0.0));
    for (code, break_it) in broken_params() {
        let mut p = com_params(Falloff::Linear);
        break_it(&mut p);
        assert_eq!(code_of(p.validate()), Err(code.to_owned()), "validate: {code}");
        assert_eq!(
            code_of(explode(&mut w, &NoHooks, &p)),
            Err(code.to_owned()),
            "explode: {code}"
        );
        assert_eq!(
            code_of(RadialPlan::new(&w, &p, Some(0.5))),
            Err(code.to_owned()),
            "force plan: {code}"
        );
        let mut f = RadialField::new();
        assert_eq!(
            code_of(f.start_force(p, 3)),
            Err(code.to_owned()),
            "start_force: {code}"
        );
        assert!(f.blasts().is_empty(), "a refused blast is not held: {code}");
    }
    // A refused blast pushes nothing and wakes nothing.
    assert_eq!(w.vel(1), Vec3::ZERO);
    assert!(!w.body(1).is_some_and(|b| b.awake));

    // The boundaries that pass: nothing here is refused.
    let mut edge = RadialParams::new(Vec3::ZERO, 0.0, 0.0, Strength::Impulse(-2.5));
    edge.falloff = Falloff::InverseSquare { reference: 0.0 };
    edge.min_direction_sq = 0.0;
    edge.fallback_direction = Vec3::ZERO;
    edge.upward_bias = -1.5;
    edge.up = Vec3::ZERO;
    edge.occlusion = occlusion_ray(2.5);
    assert_eq!(edge.validate(), Ok(()));
    let mut full_curve = edge.clone();
    full_curve.falloff = Falloff::Curve {
        knots: (0..MAX_CURVE_KNOTS).map(|i| [i as f32, 1.0]).collect(),
    };
    assert_eq!(full_curve.validate(), Ok(()));
    let mut w = lone_ball(Vec3::new(0.5, 0.0, 0.0));
    assert_eq!(code_of(explode(&mut w, &NoHooks, &edge)), Ok(()));
}

#[test]
fn field_refusals_name_their_code() {
    let mut w = lone_ball(Vec3::new(1.0, 0.0, 0.0));
    let mut f = RadialField::new();
    assert_eq!(
        code_of(f.start_force(com_params(Falloff::Linear), 0)),
        Err("zero_ticks".to_owned())
    );
    assert!(f.blasts().is_empty());
    for dt in [0.0f32, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(
            code_of(f.apply_tick(&mut w, &NoHooks, dt)),
            Err("bad_dt".to_owned()),
            "apply_tick with dt {dt}"
        );
        assert_eq!(
            code_of(RadialPlan::new(&w, &com_params(Falloff::Linear), Some(dt))),
            Err("bad_dt".to_owned()),
            "a force plan with dt {dt}"
        );
    }
    assert!(f.blasts().is_empty(), "a refused tick runs no blast");
    f.start_force(com_params(Falloff::None), 2).expect("valid");
    assert_eq!(
        code_of(f.apply_tick(&mut w, &NoHooks, 0.0)),
        Err("bad_dt".to_owned())
    );
    assert_eq!(
        f.blasts()[0].remaining_ticks,
        2,
        "a refused tick counts no tick down"
    );
    assert_eq!(w.vel(1), Vec3::ZERO, "a refused tick pushes nothing");

    // The field holds at most MAX_FIELD_BLASTS blasts.
    let mut full = RadialField::new();
    for _ in 0..MAX_FIELD_BLASTS {
        full.start_force(com_params(Falloff::None), 4).expect("valid");
    }
    assert_eq!(
        code_of(full.start_force(com_params(Falloff::None), 4)),
        Err("field_full".to_owned())
    );
    assert_eq!(full.blasts().len(), MAX_FIELD_BLASTS);
    // A cancelled blast frees its place.
    assert!(full.cancel(9));
    assert_eq!(
        full.start_force(com_params(Falloff::None), 4),
        Ok(MAX_FIELD_BLASTS as u32)
    );
    // A tick that runs out of ticks frees places too.
    for _ in 0..4 {
        full.apply_tick(&mut w, &NoHooks, 0.25).expect("valid dt");
    }
    assert!(full.blasts().is_empty());

    // A restored field whose next id is u32::MAX has no id left to hand out.
    let mut body = DetWriter::new();
    body.u32(u32::MAX);
    body.u32(0);
    let exhausted: RadialField = state::from_bytes(&body.into_bytes().expect("bytes"), Default::default())
        .expect("a field with no blast and no id left is well formed");
    assert!(exhausted.blasts().is_empty());
    let mut exhausted = exhausted;
    assert_eq!(
        code_of(exhausted.start_force(com_params(Falloff::None), 1)),
        Err("ids_exhausted".to_owned())
    );
    assert!(exhausted.blasts().is_empty());
}

/// A test-local generator (64-bit LCG, high bits) for scene inputs.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 40) as u32
    }
    /// Uniform in `[lo, hi)` on a 1/1024 grid.
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * ((self.next() & 1023) as f32 / 1024.0)
    }
}

/// Two hundred bodies of mixed kind, one to three shapes each, some on layer 2.
fn scene(seed: u64) -> TestWorld {
    let mut g = Lcg(seed);
    let mut w = TestWorld::default();
    for i in 0..200u32 {
        let id = (i * 37) % 211;
        let kind = match g.next() % 10 {
            0 => RadialBodyKind::Controller,
            1 => RadialBodyKind::Static,
            _ => RadialBodyKind::Dynamic,
        };
        let pos = Vec3::new(g.range(-8.0, 8.0), g.range(-2.0, 6.0), g.range(-8.0, 8.0));
        let mut shapes = Vec::new();
        for s in 0..1 + g.next() % 3 {
            let offset = Vec3::new(g.range(-0.5, 0.5), g.range(-0.5, 0.5), g.range(-0.5, 0.5));
            let mut shape = if g.next().is_multiple_of(2) {
                sphere(s, offset, g.range(0.1, 0.8))
            } else {
                let h = Vec3::new(g.range(0.1, 0.6), g.range(0.1, 0.6), g.range(0.1, 0.6));
                cuboid(s, offset, h)
            };
            shape.layers = if g.next().is_multiple_of(7) { 2 } else { 1 };
            shapes.push(shape);
        }
        w.add(id, kind, pos, g.range(0.5, 20.0), shapes);
    }
    w
}

fn scene_params(application: ApplicationPoint) -> RadialParams {
    let mut p = RadialParams::new(Vec3::new(0.5, 0.25, -0.75), 3.0, 4.0, Strength::PerArea(12.0));
    p.application = application;
    p.upward_bias = 0.75;
    p.mask = 1;
    p.occlusion = Occlusion::Ray {
        mask: 1,
        blocked_scale: 0.375,
    };
    p.falloff = Falloff::Curve {
        knots: vec![[0.0, 1.0], [0.4, 0.8], [0.7, 0.3], [1.0, 0.0]],
    };
    p
}

/// Evaluate the plan in `workers` chunks on scoped threads (the Fast-mode pattern), else one serial
/// pass (Strict).
fn evaluate(plan: &RadialPlan, world: &TestWorld, mode: Mode, workers: usize) -> Vec<SampleResult> {
    if mode == Mode::Strict || workers <= 1 {
        return plan.evaluate_all(world, &NoHooks);
    }
    let mut out: Vec<SampleResult> = vec![None; plan.len()];
    let chunk = plan.len().div_ceil(workers).max(1);
    std::thread::scope(|s| {
        for (i, part) in out.chunks_mut(chunk).enumerate() {
            s.spawn(move || plan.evaluate_range(world, &NoHooks, i * chunk, part));
        }
    });
    out
}

/// A run of ten blasts (both application points) with a step between, returning the world and
/// every outcome's hash folded.
fn run(mode: Mode, workers: usize) -> (u64, u64) {
    let mut w = scene(0x5eed_0001);
    let mut outcomes = Mix::new_raw(0);
    for i in 0..10 {
        let app = if i % 2 == 0 {
            ApplicationPoint::ClosestPoint
        } else {
            ApplicationPoint::CenterOfMass
        };
        let plan = RadialPlan::new(&w, &scene_params(app), None).expect("valid params");
        let evaluated = evaluate(&plan, &w, mode, workers);
        let out = plan.apply(&mut w, &evaluated);
        out.hash_into(&mut outcomes);
        w.step(1.0 / 60.0);
    }
    (w.state_hash(), outcomes.finish())
}

#[test]
fn same_hash_in_strict_and_fast_at_every_worker_count() {
    let reference = run(Mode::Strict, 1);
    for mode in [Mode::Strict, Mode::Fast] {
        for workers in [1, 2, 4, 8, 16] {
            assert_eq!(run(mode, workers), reference, "{mode:?} at {workers} workers");
        }
    }
    // The scene does push things.
    let mut w = scene(0x5eed_0001);
    let out = explode(&mut w, &NoHooks, &scene_params(ApplicationPoint::ClosestPoint)).expect("valid");
    assert!(out.pushed.len() > 10 && !out.controllers.is_empty());
}

#[test]
fn replay_is_bit_identical_and_independent_of_insertion_order() {
    assert_eq!(run(Mode::Strict, 1), run(Mode::Strict, 1));
    let p = scene_params(ApplicationPoint::ClosestPoint);
    let mut a = scene(0x5eed_0002);
    let mut b = a.clone();
    b.bodies.reverse();
    for body in &mut b.bodies {
        body.shapes.reverse();
    }
    let oa = explode(&mut a, &NoHooks, &p).expect("valid");
    let ob = explode(&mut b, &NoHooks, &p).expect("valid");
    assert_eq!(oa, ob);
    assert_eq!(a.state_hash(), b.state_hash());
}

fn field_params() -> RadialParams {
    let mut p = scene_params(ApplicationPoint::CenterOfMass);
    p.strength = Strength::Impulse(40.0);
    p.falloff = Falloff::Linear;
    p
}

/// Step `ticks` ticks: field push at the start of each step, then the step.
fn field_steps(w: &mut TestWorld, f: &mut RadialField, ticks: u32, out: &mut Mix) {
    for _ in 0..ticks {
        for (id, o) in f.apply_tick(w, &NoHooks, 1.0 / 60.0).expect("valid dt") {
            out.u64(u64::from(id));
            o.hash_into(out);
        }
        w.step(1.0 / 60.0);
    }
}

#[test]
fn force_blast_restored_from_a_snapshot_steps_like_the_straight_run() {
    let mut straight_w = scene(0x5eed_0003);
    let mut straight_f = RadialField::new();
    let a = straight_f.start_force(field_params(), 12).expect("valid");
    let mut second = field_params();
    second.center = Vec3::new(-2.0, 0.0, 3.0);
    second.application = ApplicationPoint::ClosestPoint;
    let b = straight_f.start_force(second, 5).expect("valid");
    assert_eq!((a, b), (0, 1));

    let mut straight_out = Mix::new_raw(1);
    field_steps(&mut straight_w, &mut straight_f, 4, &mut straight_out);
    let bytes = state::snapshot(&straight_f, 4).expect("snapshot");
    let saved_world = straight_w.clone();
    let mut tail = Mix::new_raw(2);
    field_steps(&mut straight_w, &mut straight_f, 10, &mut tail);
    assert!(straight_f.blasts().is_empty(), "both blasts ran out");

    let (tick, mut restored_f): (u64, RadialField) = state::restore(&bytes).expect("restore");
    assert_eq!(tick, 4);
    let mut restored_w = saved_world;
    let mut restored_tail = Mix::new_raw(2);
    field_steps(&mut restored_w, &mut restored_f, 10, &mut restored_tail);
    assert_eq!(restored_w.state_hash(), straight_w.state_hash());
    assert_eq!(restored_tail.finish(), tail.finish());
    assert_eq!(restored_f.state_hash(), straight_f.state_hash());
}

#[test]
fn field_tick_delivers_force_times_dt_and_cancel_stops_it() {
    let mut w = lone_ball(Vec3::new(1.0, 0.0, 0.0));
    let mut f = RadialField::new();
    let mut p = com_params(Falloff::None);
    p.strength = Strength::Impulse(6.0);
    let id = f.start_force(p, 3).expect("valid");
    let out = f.apply_tick(&mut w, &NoHooks, 0.5).expect("valid dt");
    assert_eq!(out[0].0, id);
    assert_eq!(out[0].1.pushed[0].impulse, Vec3::new(3.0, 0.0, 0.0));
    assert!(f.cancel(id));
    assert!(!f.cancel(id));
    assert!(f.apply_tick(&mut w, &NoHooks, 0.5).expect("valid dt").is_empty());
    // An instantaneous blast adds no state: the field stays empty and hashes as empty.
    assert_eq!(f.state_hash(), {
        let mut g = RadialField::new();
        let id = g.start_force(com_params(Falloff::None), 1).expect("valid");
        assert!(g.cancel(id));
        g.state_hash()
    });
}

/// A field of two blasts that together use every enum arm, every application point and both tick
/// counts, started through the public API so its ids are real.
fn two_blast_field() -> RadialField {
    let mut first = RadialParams::new(Vec3::new(1.0, -2.0, 3.0), 4.0, 0.5, Strength::PerMass(2.5));
    first.falloff = Falloff::Curve {
        knots: vec![[0.0, 1.0], [0.5, 0.5], [1.0, 0.0]],
    };
    first.application = ApplicationPoint::ClosestPoint;
    first.upward_bias = 0.75;
    first.fallback_direction = Vec3::new(0.0, 0.0, -1.0);
    first.min_direction_sq = 1e-6;
    first.occlusion = Occlusion::Ray {
        mask: 7,
        blocked_scale: 0.25,
    };
    first.body_scale = BodyScale::Hook(9);
    first.mask = 0x0123_4567_89ab_cdef;
    first.wake = false;
    first.escape = Some(3);
    let mut second = RadialParams::new(Vec3::new(-5.0, 0.5, 0.0), 0.0, 2.0, Strength::Impulse(-3.0));
    second.falloff = Falloff::InverseSquare { reference: 1.5 };
    second.upward_bias = -0.25;
    second.up = Vec3::X;
    second.min_direction_sq = 0.0;
    second.occlusion = Occlusion::Hook(5);
    let mut f = RadialField::new();
    assert_eq!(f.start_force(first, 5).expect("valid"), 0);
    assert_eq!(f.start_force(second, 1).expect("valid"), 1);
    f
}

/// The byte span of one field of the snapshot body, by name.
type Span = (String, usize, usize);

/// One corruption of the snapshot body: the field, the offset inside it, the bytes written there,
/// the code the restore is refused with and a piece of the error's detail.
type Damage<'a> = (&'a str, usize, &'a [u8], &'a str, &'a str);

/// What a free-data corruption changes in the restored blasts.
type Change = fn(&mut [ActiveBlast]);

/// Write one named field.
fn put(w: &mut DetWriter, spans: &mut Vec<Span>, name: String, write: impl FnOnce(&mut DetWriter)) {
    let start = w.written();
    write(w);
    spans.push((name, start, w.written() - start));
}

/// The snapshot body of `f` written again here field by field in `save`'s order, with the span of
/// every field (the second blast's fields end in `1`). The caller checks the bytes against the real
/// encoder's, so a span cannot drift onto another field.
fn body_layout(f: &RadialField, next_id: u32) -> (Vec<u8>, Vec<Span>) {
    let blasts = f.blasts();
    assert_eq!(blasts.len(), 2);
    let mut w = DetWriter::new();
    let mut s = Vec::new();
    put(&mut w, &mut s, "next_id".to_owned(), |w| w.u32(next_id));
    put(&mut w, &mut s, "count".to_owned(), |w| w.u32(2));
    for (i, blast) in blasts.iter().enumerate() {
        let p = &blast.params;
        let name = |base: &str| format!("{base}{i}");
        put(&mut w, &mut s, name("id"), |w| w.u32(blast.id));
        put(&mut w, &mut s, name("ticks"), |w| w.u32(blast.remaining_ticks));
        put(&mut w, &mut s, name("center"), |w| {
            w.f32(p.center.x);
            w.f32(p.center.y);
            w.f32(p.center.z);
        });
        put(&mut w, &mut s, name("radius"), |w| w.f32(p.radius));
        put(&mut w, &mut s, name("width"), |w| w.f32(p.falloff_width));
        put(&mut w, &mut s, name("falloff_tag"), |w| {
            w.u8(match &p.falloff {
                Falloff::Curve { .. } => 3,
                Falloff::InverseSquare { .. } => 2,
                other => panic!("the sample uses curve and inverse-square, not {other:?}"),
            })
        });
        match &p.falloff {
            Falloff::Curve { knots } => {
                put(&mut w, &mut s, name("knot_count"), |w| w.u32(knots.len() as u32));
                put(&mut w, &mut s, name("knots"), |w| {
                    for k in knots {
                        w.f32(k[0]);
                        w.f32(k[1]);
                    }
                });
            }
            Falloff::InverseSquare { reference } => {
                put(&mut w, &mut s, name("reference"), |w| w.f32(*reference));
            }
            other => panic!("unexpected falloff {other:?}"),
        }
        put(&mut w, &mut s, name("application"), |w| {
            w.u8(match p.application {
                ApplicationPoint::CenterOfMass => 0,
                ApplicationPoint::ClosestPoint => 1,
            })
        });
        put(&mut w, &mut s, name("strength_tag"), |w| {
            w.u8(match p.strength {
                Strength::Impulse(_) => 0,
                Strength::PerArea(_) => 1,
                Strength::PerMass(_) => 2,
            })
        });
        put(&mut w, &mut s, name("strength"), |w| {
            w.f32(match p.strength {
                Strength::Impulse(k) | Strength::PerArea(k) | Strength::PerMass(k) => k,
            })
        });
        put(&mut w, &mut s, name("bias"), |w| w.f32(p.upward_bias));
        put(&mut w, &mut s, name("up"), |w| {
            w.f32(p.up.x);
            w.f32(p.up.y);
            w.f32(p.up.z);
        });
        put(&mut w, &mut s, name("fallback"), |w| {
            w.f32(p.fallback_direction.x);
            w.f32(p.fallback_direction.y);
            w.f32(p.fallback_direction.z);
        });
        put(&mut w, &mut s, name("min_direction_sq"), |w| {
            w.f32(p.min_direction_sq)
        });
        put(&mut w, &mut s, name("occlusion_tag"), |w| {
            w.u8(match p.occlusion {
                Occlusion::Ray { .. } => 1,
                Occlusion::Hook(_) => 2,
                Occlusion::None => panic!("the sample uses ray and hook occlusion"),
            })
        });
        match p.occlusion {
            Occlusion::Ray { mask, blocked_scale } => {
                put(&mut w, &mut s, name("ray_mask"), |w| w.u64(mask));
                put(&mut w, &mut s, name("blocked_scale"), |w| w.f32(blocked_scale));
            }
            Occlusion::Hook(id) => put(&mut w, &mut s, name("occlusion_hook"), |w| w.u32(id)),
            Occlusion::None => unreachable!(),
        }
        put(&mut w, &mut s, name("body_scale_tag"), |w| {
            w.u8(match p.body_scale {
                BodyScale::One => 0,
                BodyScale::Hook(_) => 1,
            })
        });
        if let BodyScale::Hook(id) = p.body_scale {
            put(&mut w, &mut s, name("scale_hook"), |w| w.u32(id));
        }
        put(&mut w, &mut s, name("mask"), |w| w.u64(p.mask));
        put(&mut w, &mut s, name("wake"), |w| w.bool(p.wake));
        put(&mut w, &mut s, name("escape_tag"), |w| {
            w.u8(u8::from(p.escape.is_some()))
        });
        if let Some(id) = p.escape {
            put(&mut w, &mut s, name("escape_hook"), |w| w.u32(id));
        }
    }
    (w.into_bytes().expect("bytes"), s)
}

/// The body with the `offset..offset + with.len()` bytes of the field `name` replaced.
fn corrupt(body: &[u8], spans: &[Span], name: &str, offset: usize, with: &[u8]) -> Vec<u8> {
    let at = spans
        .iter()
        .position(|(n, _, _)| n == name)
        .unwrap_or_else(|| panic!("no field {name}"));
    let (_, start, len) = &spans[at];
    let (start, len) = (*start, *len);
    assert!(offset + with.len() <= len, "{name} is {len} bytes");
    let mut out = body.to_vec();
    out[start + offset..start + offset + with.len()].copy_from_slice(with);
    out
}

/// A framed snapshot of the field holding `body`, with a matching frame hash.
fn framed(body: &[u8]) -> Vec<u8> {
    state::frame_bytes(
        SnapshotKind::State,
        RadialField::STATE_TAG,
        RadialField::STATE_VERSION,
        7,
        body,
    )
    .expect("frame")
}

/// Restore a framed snapshot: the field, or `(code, detail)` of the refusal.
fn restored(bytes: &[u8]) -> Result<RadialField, (&'static str, String)> {
    state::restore::<RadialField>(bytes)
        .map(|(tick, f)| {
            assert_eq!(tick, 7);
            f
        })
        .map_err(|e| {
            let detail = match &e {
                DetStateError::BadValue { detail } => detail.clone(),
                other => other.to_string(),
            };
            (e.code(), detail)
        })
}

/// Every field of the field's snapshot body, corrupted one at a time. A field whose value the
/// loader checks is refused with the code of what it broke; a field that is free data (a mask, a
/// hook id) round-trips to exactly the changed value and nothing else changes.
#[test]
fn corrupt_field_snapshot_is_refused() {
    let f = two_blast_field();
    let (body, spans) = body_layout(&f, 2);
    assert_eq!(
        body,
        state::to_bytes(&f).expect("bytes"),
        "the layout is the encoder's"
    );
    let names: Vec<&str> = spans.iter().map(|s| s.0.as_str()).collect();
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "field names are unique");

    let nan = f32::NAN.to_le_bytes();
    let inf = f32::INFINITY.to_le_bytes();
    let refused: &[Damage] = &[
        // next_id: every id must be below it.
        (
            "next_id",
            0,
            &1u32.to_le_bytes(),
            "bad_value",
            "ids not ascending below next_id",
        ),
        (
            "next_id",
            0,
            &0u32.to_le_bytes(),
            "bad_value",
            "ids not ascending below next_id",
        ),
        // The count: over the cap, past the bytes, or short of them.
        (
            "count",
            0,
            &((MAX_FIELD_BLASTS + 1) as u32).to_le_bytes(),
            "bad_value",
            "more than MAX_FIELD_BLASTS",
        ),
        ("count", 0, &3u32.to_le_bytes(), "truncated", ""),
        ("count", 0, &1u32.to_le_bytes(), "trailing_bytes", ""),
        // The ids: ascending, and below next_id.
        (
            "id0",
            0,
            &1u32.to_le_bytes(),
            "bad_value",
            "ids not ascending below next_id",
        ),
        (
            "id1",
            0,
            &0u32.to_le_bytes(),
            "bad_value",
            "ids not ascending below next_id",
        ),
        (
            "id1",
            0,
            &5u32.to_le_bytes(),
            "bad_value",
            "ids not ascending below next_id",
        ),
        // Ticks left.
        ("ticks0", 0, &0u32.to_le_bytes(), "bad_value", "no ticks left"),
        ("ticks1", 0, &0u32.to_le_bytes(), "bad_value", "no ticks left"),
        // Each validated parameter, in either blast.
        ("center0", 0, &nan, "bad_value", "non_finite_center"),
        ("center1", 8, &inf, "bad_value", "non_finite_center"),
        ("radius0", 0, &(-1.0f32).to_le_bytes(), "bad_value", "bad_radius"),
        ("radius1", 0, &inf, "bad_value", "bad_radius"),
        ("width0", 0, &nan, "bad_value", "bad_falloff_width"),
        (
            "width1",
            0,
            &(-2.0f32).to_le_bytes(),
            "bad_value",
            "bad_falloff_width",
        ),
        ("falloff_tag0", 0, &[5], "bad_value", "radial falloff tag 5"),
        ("falloff_tag1", 0, &[255], "bad_value", "radial falloff tag 255"),
        (
            "knot_count0",
            0,
            &((MAX_CURVE_KNOTS + 1) as u32).to_le_bytes(),
            "bad_value",
            "longer than MAX_CURVE_KNOTS",
        ),
        ("knots0", 0, &nan, "bad_value", "curve_non_finite"),
        ("knots0", 12, &inf, "bad_value", "curve_non_finite"),
        ("knots0", 8, &0.0f32.to_le_bytes(), "bad_value", "curve_unsorted"),
        (
            "reference1",
            0,
            &(-1.5f32).to_le_bytes(),
            "bad_value",
            "bad_reference",
        ),
        ("reference1", 0, &nan, "bad_value", "bad_reference"),
        ("application0", 0, &[2], "bad_value", "radial application tag 2"),
        ("application1", 0, &[7], "bad_value", "radial application tag 7"),
        ("strength_tag0", 0, &[3], "bad_value", "radial strength tag 3"),
        ("strength_tag1", 0, &[4], "bad_value", "radial strength tag 4"),
        ("strength0", 0, &inf, "bad_value", "non_finite_strength"),
        ("strength1", 0, &nan, "bad_value", "non_finite_strength"),
        ("bias0", 0, &inf, "bad_value", "non_finite_bias"),
        ("bias1", 0, &nan, "bad_value", "non_finite_bias"),
        ("up0", 4, &nan, "bad_value", "non_finite_bias"),
        ("up1", 8, &inf, "bad_value", "non_finite_bias"),
        ("fallback0", 8, &nan, "bad_value", "non_finite_fallback"),
        ("fallback1", 0, &inf, "bad_value", "non_finite_fallback"),
        (
            "min_direction_sq0",
            0,
            &(-1.0f32).to_le_bytes(),
            "bad_value",
            "bad_min_direction",
        ),
        ("min_direction_sq1", 0, &nan, "bad_value", "bad_min_direction"),
        ("occlusion_tag0", 0, &[3], "bad_value", "radial occlusion tag 3"),
        ("occlusion_tag1", 0, &[9], "bad_value", "radial occlusion tag 9"),
        ("blocked_scale0", 0, &nan, "bad_value", "bad_blocked_scale"),
        ("blocked_scale0", 0, &inf, "bad_value", "bad_blocked_scale"),
        ("body_scale_tag0", 0, &[2], "bad_value", "radial body scale tag 2"),
        ("body_scale_tag1", 0, &[5], "bad_value", "radial body scale tag 5"),
        ("wake0", 0, &[2], "bad_value", "bool byte 2"),
        ("wake1", 0, &[255], "bad_value", "bool byte 255"),
        ("escape_tag0", 0, &[2], "bad_value", "radial escape tag 2"),
        ("escape_tag1", 0, &[8], "bad_value", "radial escape tag 8"),
    ];
    let mut covered: Vec<&str> = Vec::new();
    for &(name, at, with, code, detail) in refused {
        let damaged = corrupt(&body, &spans, name, at, with);
        assert_ne!(damaged, body, "{name} at {at}: the patch changed nothing");
        let (got_code, got_detail) = restored(&framed(&damaged))
            .err()
            .unwrap_or_else(|| panic!("{name} at {at} with {with:?} was restored"));
        assert_eq!(got_code, code, "{name} at {at}: {got_detail}");
        assert!(
            got_detail.contains(detail),
            "{name} at {at}: detail {got_detail:?} lacks {detail:?}"
        );
        // The unframed body is refused the same way.
        let got = state::from_bytes::<RadialField>(&damaged, Default::default());
        assert_eq!(
            got.as_ref().map_err(DetStateError::code),
            Err(code),
            "{name}: unframed"
        );
        if !covered.contains(&name) {
            covered.push(name);
        }
    }

    // Free data: a changed value is a different, valid field and nothing else moves.
    let before: Vec<ActiveBlast> = f.blasts().to_vec();
    let free: [(&str, &[u8], Change); 6] = [
        ("ray_mask0", &8u64.to_le_bytes(), |b| {
            b[0].params.occlusion = Occlusion::Ray {
                mask: 8,
                blocked_scale: 0.25,
            };
        }),
        ("mask0", &0u64.to_le_bytes(), |b| b[0].params.mask = 0),
        ("mask1", &0u64.to_le_bytes(), |b| b[1].params.mask = 0),
        ("scale_hook0", &11u32.to_le_bytes(), |b| {
            b[0].params.body_scale = BodyScale::Hook(11)
        }),
        ("escape_hook0", &4u32.to_le_bytes(), |b| {
            b[0].params.escape = Some(4)
        }),
        ("occlusion_hook1", &6u32.to_le_bytes(), |b| {
            b[1].params.occlusion = Occlusion::Hook(6)
        }),
    ];
    for &(name, with, change) in &free {
        let damaged = corrupt(&body, &spans, name, 0, with);
        let back = restored(&framed(&damaged)).unwrap_or_else(|e| panic!("{name} is free data: {e:?}"));
        let mut expect = before.clone();
        change(&mut expect);
        assert_eq!(back.blasts(), expect.as_slice(), "{name}");
        if !covered.contains(&name) {
            covered.push(name);
        }
    }
    // next_id upwards is free too: the next blast takes the changed id.
    let up = corrupt(&body, &spans, "next_id", 0, &7u32.to_le_bytes());
    let mut back = restored(&framed(&up)).expect("a higher next_id is valid");
    assert_eq!(back.blasts(), before.as_slice());
    assert_eq!(back.start_force(com_params(Falloff::None), 1), Ok(7));

    // Every field was covered by one of the two lists.
    for (name, _, _) in &spans {
        assert!(
            covered.contains(&name.as_str()),
            "field {name} has no corruption case"
        );
    }

    // Every proper prefix of the body is refused: nothing short of the whole decodes.
    for n in 0..body.len() {
        assert!(
            state::from_bytes::<RadialField>(&body[..n], Default::default()).is_err(),
            "a body cut to {n} bytes restored"
        );
    }
}

/// The frame around a field snapshot: each damaged header field names why it was refused.
#[test]
fn damaged_field_frames_are_refused() {
    let f = two_blast_field();
    let good = state::snapshot(&f, 7).expect("snapshot");
    let (tick, back) = state::restore::<RadialField>(&good).expect("a good snapshot restores");
    assert_eq!((tick, back), (7, f));
    let code = |bytes: &[u8]| {
        state::restore::<RadialField>(bytes)
            .map(|_| ())
            .map_err(|e| e.code())
    };
    // Damaged body: the frame hash no longer matches.
    let mut bytes = good.clone();
    bytes[HEADER_LEN] ^= 1;
    assert_eq!(code(&bytes), Err("bad_hash"));
    // Cut short, or with a byte too many.
    assert_eq!(code(&good[..good.len() - 1]), Err("truncated"));
    let mut bytes = good.clone();
    bytes.push(0);
    assert_eq!(code(&bytes), Err("trailing_bytes"));
    assert_eq!(code(&[]), Err("truncated"));
    // Over the reader's size limit.
    let tiny = DetReadLimits {
        max_bytes: HEADER_LEN,
        max_len: u32::MAX,
    };
    assert_eq!(
        state::restore_with::<RadialField>(&good, tiny).map_err(|e| e.code()),
        Err("length_limit")
    );
    // Over the reader's element limit (the blast count is 2).
    let none = DetReadLimits {
        max_bytes: 1 << 20,
        max_len: 1,
    };
    assert_eq!(
        state::restore_with::<RadialField>(&good, none).map_err(|e| e.code()),
        Err("length_limit")
    );
    // Wrong magic: not a snapshot at all, whatever follows.
    let mut bytes = good.clone();
    bytes[0..4].copy_from_slice(b"RGDX");
    assert_eq!(code(&bytes), Err("bad_tag"));
    // The frame's own version word.
    let body = &good[HEADER_LEN..];
    let frame = |kind: SnapshotKind, tag: [u8; 8], version: u32| {
        state::frame_bytes(kind, tag, version, 7, body).expect("frame")
    };
    let mut other_layout = frame(
        SnapshotKind::State,
        RadialField::STATE_TAG,
        RadialField::STATE_VERSION,
    );
    other_layout[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert_eq!(code(&other_layout), Err("bad_version"));
    // An envelope kind this build does not know.
    let mut unknown_kind = frame(
        SnapshotKind::State,
        RadialField::STATE_TAG,
        RadialField::STATE_VERSION,
    );
    unknown_kind[6..8].copy_from_slice(&9u16.to_le_bytes());
    assert_eq!(code(&unknown_kind), Err("bad_value"));
    // Another state's tag, or a later layout of this one: the frame hash was recomputed for each,
    // so the tag or the version is what refuses them.
    assert_eq!(
        code(&frame(
            SnapshotKind::State,
            *b"other\0\0\0",
            RadialField::STATE_VERSION
        )),
        Err("bad_tag")
    );
    assert_eq!(
        code(&frame(
            SnapshotKind::State,
            RadialField::STATE_TAG,
            RadialField::STATE_VERSION + 1
        )),
        Err("bad_version")
    );
    // Another envelope kind around the same body.
    let harness = frame(
        SnapshotKind::Harness,
        RadialField::STATE_TAG,
        RadialField::STATE_VERSION,
    );
    assert_eq!(code(&harness), Err("bad_value"));
}

/// The locked word of the det golden: the scene run's world hash and outcome hash folded. Every
/// supported target must reproduce it.
const RADIAL_GOLDEN: u64 = 0xa481_578d_59a4_8abd;

#[test]
fn radial_det_golden() {
    let (world, outcomes) = run(Mode::Strict, 1);
    let mut field_w = scene(0x5eed_0004);
    let mut field = RadialField::new();
    field.start_force(field_params(), 6).expect("valid");
    let mut field_out = Mix::new_raw(3);
    field_steps(&mut field_w, &mut field, 8, &mut field_out);
    let mut mix = Mix::new_raw(u64::from_le_bytes(*b"RGRADIAL"));
    mix.u64(world);
    mix.u64(outcomes);
    mix.u64(field_w.state_hash());
    mix.u64(field_out.finish());
    let got = mix.finish();
    println!("radial golden {got:#018x}");
    assert_eq!(got, RADIAL_GOLDEN, "radial golden moved: got {got:#018x}");
}
