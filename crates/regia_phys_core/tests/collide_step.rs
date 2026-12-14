// SPDX-License-Identifier: MPL-2.0
//! Behavior of the hookable contact step `collide::step::step_contacts` (ADR-14454): crowds,
//! resting contact and stacks; swept cases through a sub-step sweep hook (thin hulls at any tick
//! phase, two thin bodies meeting head-on, a gap between hull parts, an extreme velocity); the
//! contact records; the pair filter and the response rules; parameter state round trips.

use std::sync::Arc;

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::pool::Geom;
use regia_phys_core::collide::response::{
    BodyLayers, ContactHooks, ContactPolicy, ContactSolver, NoHooks, PairFilter, PairResponse,
    ResponseParams, ResponseRule, StepParams,
};
use regia_phys_core::collide::sat::{PairMemo, overlap};
use regia_phys_core::collide::shape::ColliderShape;
use regia_phys_core::collide::step::{
    ContactScratch, ContactStatics, ImpulseSolver, ImpulseWorld, NoStatics, step_contacts,
};
use regia_phys_core::collide::{CollideBody, CollisionStats, ContactParams};
use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::{Vec3, sqrt};
use regia_phys_core::state;
use regia_phys_core::types::Basis3;

type Body = CollideBody<Option<Arc<CollisionModel>>>;

fn id(index: u32) -> EntityId {
    EntityId { index, generation: 0 }
}

/// Step parameters with the response numbers of the moved solver (four passes, 1 cm slop, 2 m push
/// per pass).
fn step_params() -> StepParams {
    StepParams {
        contact: ContactParams::default(),
        response: ResponseParams {
            solver_passes: 4,
            restitution: 0.2,
            friction: 0.3,
            keep: 0.0,
            rest_speed: 1.0,
            slop: 0.01,
            max_push: 2.0,
            vertical_normal: 0.7,
            min_horizontal: 0.25,
            fixed_body_mass: 1500.0,
            max_separator_pairs: 4096,
            rule: ResponseRule::Legacy,
            filter: PairFilter::default(),
        },
    }
}

fn body(index: u32, at: Vec3, shape: ColliderShape, mass: f32, moving: bool) -> Body {
    CollideBody::new(id(index), at, Basis3::IDENTITY, shape, mass, moving, None)
}

fn hull_body(index: u32, at: Vec3, model: &Arc<CollisionModel>, moving: bool) -> Body {
    let shape = ColliderShape::Hull {
        centre: [0.0; 3],
        radius: 8.0,
        wall: 1.0,
    };
    CollideBody::new(
        id(index),
        at,
        Basis3::IDENTITY,
        shape,
        1500.0,
        moving,
        Some(Arc::clone(model)),
    )
}

/// A one-part hull model, the box from `lo` to `hi`.
fn block(lo: [f32; 3], hi: [f32; 3]) -> CollisionModel {
    let mut pts = Vec::with_capacity(8);
    for x in [lo[0], hi[0]] {
        for y in [lo[1], hi[1]] {
            for z in [lo[2], hi[2]] {
                pts.push([x, y, z]);
            }
        }
    }
    let part = ConvexPart::from_points("block", &pts, &HullParams::default()).expect("convex block");
    CollisionModel::from_parts(vec![part]).expect("model")
}

/// Hooks for the tests: hulls from the body payload, chosen response numbers for moving and fixed
/// pairs, and optionally a sub-step sweep.
#[derive(Clone, Copy)]
struct TestHooks {
    sweep: bool,
    moving_restitution: f32,
    fixed_restitution: f32,
}

impl Default for TestHooks {
    fn default() -> Self {
        Self {
            sweep: true,
            moving_restitution: 0.5,
            fixed_restitution: 0.0,
        }
    }
}

impl ContactPolicy<Option<Arc<CollisionModel>>> for TestHooks {}

impl ContactHooks<Option<Arc<CollisionModel>>> for TestHooks {
    fn hull(&self, body: &Body) -> Option<Arc<CollisionModel>> {
        body.user.clone()
    }

    fn pair_response(&mut self, a: &Body, b: &Body, base: PairResponse) -> PairResponse {
        let restitution = if a.moving && b.moving {
            self.moving_restitution
        } else {
            self.fixed_restitution
        };
        PairResponse { restitution, ..base }
    }

    fn swept_overlap(
        &mut self,
        a: (&Body, &Geom),
        b: (&Body, &Geom),
        _memo: &mut PairMemo,
        params: &StepParams,
    ) -> Option<(Vec3, f32)> {
        if self.sweep {
            substep_sweep(a, b, &params.contact)
        } else {
            None
        }
    }
}

/// A sweep by sampling: both bodies move from `start` to `position` together; at the first of 64
/// samples where they overlap, the normal there and the depth the end positions need to reach that
/// sample's touching state along it.
fn substep_sweep(a: (&Body, &Geom), b: (&Body, &Geom), params: &ContactParams) -> Option<(Vec3, f32)> {
    const SAMPLES: u32 = 64;
    let (mut a0, mut b0) = (a.0.clone(), b.0.clone());
    let mut stats = CollisionStats::default();
    let mut memo = PairMemo::default();
    for k in 0..=SAMPLES {
        let t = k as f32 / SAMPLES as f32;
        a0.position = a.0.start + (a.0.position - a.0.start).scale(t);
        b0.position = b.0.start + (b.0.position - b.0.start).scale(t);
        memo.reset(params);
        if let Some((n, depth)) = overlap((&a0, a.1), (&b0, b.1), 0, params, &mut memo, &mut stats) {
            let ahead = (a.0.position - a0.position) - (b.0.position - b0.position);
            return Some((n, depth + ahead.dot(n)));
        }
    }
    None
}

/// Move every moving body by its velocity over `dt` (`start` = the old position).
fn integrate(bodies: &mut [Body], dt: f32) {
    for b in bodies.iter_mut().filter(|b| b.moving) {
        b.start = b.position;
        b.position += b.velocity.scale(dt);
    }
}

fn speed(v: Vec3) -> f32 {
    sqrt(v.dot(v))
}

/// A floor at a fixed height for the body centers.
struct Floor(f32);

impl ContactStatics for Floor {
    fn floor_after_motion(&self, _from: Vec3, _to: Vec3) -> f32 {
        self.0
    }
}

fn fold_bits(bodies: &[Body]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in bodies {
        for x in [
            b.position.x,
            b.position.y,
            b.position.z,
            b.velocity.x,
            b.velocity.y,
            b.velocity.z,
        ] {
            h = (h ^ u64::from(x.to_bits())).wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

fn crowd(models: &[Arc<CollisionModel>]) -> Vec<Body> {
    let mut bodies: Vec<Body> = (0..50u32)
        .map(|i| {
            let at = Vec3::new((i % 10) as f32 * 5.0, 2.0, (i / 10) as f32 * 5.0);
            if i % 3 == 0 {
                body(i + 1, at, ColliderShape::Sphere { radius: 1.8 }, 1500.0, true)
            } else {
                hull_body(i + 1, at, &models[(i % 2) as usize], true)
            }
        })
        .collect();
    let pillar = ColliderShape::Box {
        centre: [0.0, 4.0, 0.0],
        half: [6.0, 4.0, 3.0],
    };
    bodies.push(body(100, Vec3::new(25.0, 0.0, 40.0), pillar, 1.0, false));
    bodies
}

/// A deterministic push for body `i` at `tick`, from integers only.
fn crowd_push(i: usize, tick: u64) -> Vec3 {
    let k = (i as u64 * 7 + tick / 40 * 3) % 5;
    let turn = ((i as u64 + tick / 40) % 3) as f32 - 1.0;
    Vec3::new((k % 2) as f32 * 8.0 - 4.0 + turn * 2.0, 0.0, k as f32 * 2.0 - 4.0)
}

fn run_crowd(ticks: u64) -> (Vec<u64>, usize) {
    let models = [
        Arc::new(block([-1.5, -1.0, -2.5], [1.5, 1.0, 2.5])),
        Arc::new(block([-1.0, -1.0, -1.0], [1.0, 1.0, 1.0])),
    ];
    let mut bodies = crowd(&models);
    let params = step_params();
    let mut scratch = ContactScratch::new();
    let mut hooks = TestHooks::default();
    let dt = 1.0 / 30.0;
    let mut hashes = Vec::new();
    let mut contacts = 0;
    for tick in 0..ticks {
        for (i, b) in bodies.iter_mut().enumerate().filter(|(_, b)| b.moving) {
            let push = crowd_push(i, tick);
            b.velocity = (b.velocity + push.scale(dt)).scale(0.98);
            b.velocity.y = 0.0;
        }
        integrate(&mut bodies, dt);
        let stats = step_contacts(&mut bodies, &NoStatics, &params, &mut hooks, &mut scratch);
        contacts += stats.contacts;
        assert!(
            bodies
                .iter()
                .all(|b| b.position.x.is_finite() && b.velocity.x.is_finite()),
            "tick {tick}"
        );
        if tick % 100 == 0 {
            hashes.push(fold_bits(&bodies) ^ stats.pairs as u64);
        }
    }
    hashes.push(fold_bits(&bodies));
    (hashes, contacts)
}

#[test]
fn fifty_bodies_in_a_crowd_are_deterministic() {
    let (a, contacts_a) = run_crowd(1500);
    let (b, contacts_b) = run_crowd(1500);
    assert_eq!(a, b);
    assert_eq!(contacts_a, contacts_b);
    assert!(
        contacts_a > 1000,
        "the crowd really touched: {contacts_a} contacts"
    );
}

#[test]
fn resting_contact_is_stable_for_2000_ticks() {
    let wall = ColliderShape::Box {
        centre: [0.0, 4.0, 0.0],
        half: [10.0, 4.0, 2.0],
    };
    let mover = ColliderShape::Box {
        centre: [0.0; 3],
        half: [1.5, 1.0, 2.5],
    };
    let mut bodies = vec![
        body(1, Vec3::new(0.0, 0.0, 20.0), wall, 1.0, false),
        body(2, Vec3::new(0.0, 2.0, -40.0), mover, 1500.0, true),
        body(3, Vec3::new(30.0, 2.0, -40.0), mover, 1500.0, true),
    ];
    bodies[1].velocity = Vec3::new(0.0, 0.0, 12.0);
    let params = step_params();
    let mut scratch = ContactScratch::new();
    let mut hooks = TestHooks::default();
    let dt = 1.0 / 30.0;
    let mut at_1000 = Vec3::ZERO;
    for tick in 0..2000 {
        // Drive the mover at the wall: thrust towards it, drag across.
        let v = bodies[1].velocity;
        bodies[1].velocity = Vec3::new(v.x * 0.9, 0.0, (v.z + 3.0 * dt) * 0.99);
        integrate(&mut bodies, dt);
        let stats = step_contacts(&mut bodies, &NoStatics, &params, &mut hooks, &mut scratch);
        if tick == 1000 {
            at_1000 = bodies[1].position;
        }
        if tick > 400 {
            let v = bodies[1].velocity;
            assert!(
                v.x.abs() < 0.2 && v.y.abs() < 0.2 && v.z.abs() < 0.5,
                "tick {tick}: {v:?}"
            );
            assert!(stats.max_depth <= 0.01 + 0.05, "tick {tick}: {stats:?}");
            assert!(
                stats.contacts >= 1,
                "tick {tick}: it keeps pressing against the wall"
            );
        }
    }
    assert!(
        speed(bodies[1].position - at_1000) < 0.02,
        "{:?} {at_1000:?}",
        bodies[1].position
    );
    assert!(
        bodies[1].position.z < 20.0 - 2.0 - 2.5 + 0.02,
        "{:?}",
        bodies[1].position
    );
    assert_eq!(bodies[2].position.x, 30.0, "an untouched body is not disturbed");
}

#[test]
fn a_stack_of_spheres_comes_apart_without_exploding() {
    let centre = Vec3::new(40.0, 0.5, 40.0);
    let mut bodies: Vec<Body> = (0..30)
        .map(|i| body(i + 1, centre, ColliderShape::Sphere { radius: 0.5 }, 80.0, true))
        .collect();
    let params = step_params();
    let mut scratch = ContactScratch::new();
    let mut hooks = TestHooks::default();
    let dt = 1.0 / 30.0;
    let mut fastest = 0.0f32;
    for _ in 0..900 {
        for b in &mut bodies {
            b.velocity = (b.velocity - Vec3::new(0.0, 9.81 * dt, 0.0)).scale(0.95);
        }
        integrate(&mut bodies, dt);
        step_contacts(&mut bodies, &Floor(0.5), &params, &mut hooks, &mut scratch);
        for b in &bodies {
            fastest = det_max(fastest, speed(b.velocity));
        }
    }
    assert!(fastest < 7.0, "fastest {fastest} m/s");
    let mut closest = f32::MAX;
    for (i, a) in bodies.iter().enumerate() {
        assert!(
            a.position.x.is_finite() && a.position.y >= 0.5,
            "{:?}",
            a.position
        );
        assert!(speed(a.position - centre) < 25.0, "{:?}", a.position);
        for b in &bodies[i + 1..] {
            closest = det_min(closest, speed(a.position - b.position));
        }
    }
    assert!(closest >= 0.9, "closest pair {closest} m apart");
}

/// One tick of a thin mover fired at 40 m/s into a thin prop from a phase of the tick; the mover's
/// position and velocity after it.
fn thin_shot(phase: u32, hull_prop: bool, hooks: TestHooks) -> (Vec3, Vec3) {
    let mover_model = Arc::new(block([-1.0, -1.0, -0.05], [1.0, 1.0, 0.05]));
    let prop = if hull_prop {
        let model = Arc::new(block([-5.0, 0.0, -0.05], [5.0, 10.0, 0.05]));
        hull_body(1, Vec3::ZERO, &model, false)
    } else {
        let shape = ColliderShape::Box {
            centre: [0.0, 5.0, 0.0],
            half: [5.0, 5.0, 0.05],
        };
        body(1, Vec3::ZERO, shape, 1.0, false)
    };
    // Every phase starts clear of the prop (gap > 0.1 m) and ends past it within the 0.667 m tick.
    let z = -0.1 - (phase as f32 + 0.5) * 0.028;
    let mut mover = hull_body(2, Vec3::new(0.0, 1.0, z), &mover_model, true);
    mover.velocity = Vec3::new(0.0, 0.0, 40.0);
    let mut bodies = vec![prop, mover];
    integrate(&mut bodies, 1.0 / 60.0);
    let mut hooks = hooks;
    step_contacts(
        &mut bodies,
        &NoStatics,
        &step_params(),
        &mut hooks,
        &mut ContactScratch::new(),
    );
    (bodies[1].position, bodies[1].velocity)
}

#[test]
fn thin_hulls_cannot_cross_thin_props_at_any_tick_phase() {
    // A 10 cm hull and a 10 cm prop: together thinner than one 40 m/s tick (67 cm).
    for phase in 0..16 {
        for hull_prop in [false, true] {
            let (p, v) = thin_shot(phase, hull_prop, TestHooks::default());
            assert!(p.z <= -0.08, "phase {phase}, hull prop {hull_prop}: {p:?}");
            assert!(v.z <= 0.01 && v.z > -1.0, "stopped: {v:?}");
        }
    }
}

#[test]
fn without_a_sweep_hook_a_thin_hull_tunnels() {
    let hooks = TestHooks {
        sweep: false,
        ..TestHooks::default()
    };
    let crossed = (0..16)
        .filter(|&phase| thin_shot(phase, true, hooks).0.z > 0.08)
        .count();
    assert!(
        crossed > 0,
        "the endpoint test alone misses the crossing at some phase"
    );
}

#[test]
fn thin_bodies_cannot_swap_sides_in_one_tick() {
    let model = Arc::new(block([-1.0, -1.0, -0.05], [1.0, 1.0, 0.05]));
    let mut a = hull_body(1, Vec3::new(0.0, 1.0, -0.3), &model, true);
    let mut b = hull_body(2, Vec3::new(0.0, 1.0, 0.3), &model, true);
    a.velocity = Vec3::new(0.0, 0.0, 40.0);
    b.velocity = Vec3::new(0.0, 0.0, -40.0);
    let mut bodies = vec![a, b];
    integrate(&mut bodies, 1.0 / 60.0);
    let mut hooks = TestHooks::default();
    let mut scratch = ContactScratch::new();
    step_contacts(&mut bodies, &NoStatics, &step_params(), &mut hooks, &mut scratch);
    let (pa, pb) = (bodies[0].position, bodies[1].position);
    assert!(pa.z + 0.08 < pb.z, "{pa:?} {pb:?}");
    // Equal masses, restitution 0.5 above the rest speed: each rebounds at 20 m/s.
    assert!(
        bodies[0].velocity.z < -7.0 && bodies[1].velocity.z > 7.0,
        "{bodies:?}"
    );
    let records = scratch.records();
    assert_eq!(records.len(), 1);
    assert!((records[0].closing_speed - 80.0).abs() < 1e-3, "{records:?}");
}

#[test]
fn a_sweep_preserves_a_gap_between_hull_parts() {
    let mover = Arc::new(block([-1.0, -1.0, -0.05], [1.0, 1.0, 0.05]));
    let left = block([-5.0, 0.0, -0.05], [-1.2, 10.0, 0.05]);
    let right = block([1.2, 0.0, -0.05], [5.0, 10.0, 0.05]);
    let parts = left.parts.iter().chain(&right.parts).cloned().collect();
    let prop = Arc::new(CollisionModel::from_parts(parts).expect("parts"));
    let mut c = hull_body(2, Vec3::new(0.0, 1.0, -0.3), &mover, true);
    c.velocity = Vec3::new(0.0, 0.0, 40.0);
    let mut bodies = vec![hull_body(1, Vec3::ZERO, &prop, false), c];
    integrate(&mut bodies, 1.0 / 60.0);
    let mut hooks = TestHooks::default();
    let stats = step_contacts(
        &mut bodies,
        &NoStatics,
        &step_params(),
        &mut hooks,
        &mut ContactScratch::new(),
    );
    assert!(bodies[1].position.z > 0.3, "{:?}", bodies[1].position);
    assert!(bodies[1].velocity.z > 39.0);
    assert_eq!(stats.pairs, 1);
    assert_eq!(stats.contacts, 0);
}

#[test]
fn an_extreme_velocity_does_not_widen_the_swept_box_without_bound() {
    let prop = body(
        1,
        Vec3::new(0.0, 1.0, 360.0),
        ColliderShape::Sphere { radius: 2.0 },
        1.0,
        false,
    );
    let mut mover = body(
        2,
        Vec3::new(0.0, 1.0, 0.0),
        ColliderShape::Sphere { radius: 1.0 },
        1500.0,
        true,
    );
    mover.velocity = Vec3::new(0.0, 0.0, 100_000_000.0);
    let mut bodies = vec![prop, mover];
    integrate(&mut bodies, 1.0 / 60.0);
    let end = bodies[1].position;
    let mut hooks = TestHooks::default();
    let stats = step_contacts(
        &mut bodies,
        &NoStatics,
        &step_params(),
        &mut hooks,
        &mut ContactScratch::new(),
    );
    assert!(bodies[1].position.z.is_finite() && bodies[1].position.z > 1_000_000.0);
    assert_eq!(
        stats.pairs, 0,
        "motion outside the correction budget uses endpoint contacts"
    );
    assert_eq!(
        bodies[1].start, end,
        "the start is moved to the end of the motion"
    );
    assert_eq!(bodies[1].position, end);
}

#[test]
fn records_are_sorted_by_id_pair_with_the_closing_speed_before_the_response() {
    let sphere = ColliderShape::Sphere { radius: 1.0 };
    // Slice order is not id order: ids 9, 5, 2.
    let mut bodies = vec![
        body(9, Vec3::new(10.0, 0.0, 0.0), sphere, 10.0, true),
        body(5, Vec3::new(0.0, 0.0, 0.0), sphere, 10.0, true),
        body(2, Vec3::new(1.9, 0.0, 0.0), sphere, 10.0, true),
    ];
    bodies[0].velocity = Vec3::new(-0.5, 0.0, 0.0);
    bodies[1].velocity = Vec3::new(3.0, 0.0, 0.0);
    bodies[2].velocity = Vec3::new(-1.0, 0.0, 0.0);
    // The far body touches id 2 too.
    bodies[0].position = Vec3::new(3.85, 0.0, 0.0);
    for b in &mut bodies {
        b.start = b.position;
    }
    let mut scratch = ContactScratch::new();
    let mut hooks = NoHooks;
    step_contacts(&mut bodies, &NoStatics, &step_params(), &mut hooks, &mut scratch);
    let records = scratch.records();
    let keys: Vec<_> = records.iter().map(|r| (r.a.index, r.b.index)).collect();
    assert_eq!(keys, vec![(2, 5), (2, 9)]);
    // id 2 -> id 5 points along -x; their approach before the response was (-1 - 3)·(-1) = 4.
    let r = records[0];
    assert!(r.normal.x < -0.99, "{r:?}");
    assert_eq!(r.closing_speed, 4.0);
    assert!(r.normal_impulse > 0.0 && r.penetration > 0.0);
    // id 2 -> id 9 along +x; approach (-1 - -0.5)·1 < 0: touching, not closing.
    let r = records[1];
    assert!(r.normal.x > 0.99, "{r:?}");
    assert_eq!(r.closing_speed, 0.0);
    // The velocities did change, so the reported closing speed is from before the response.
    assert_ne!(bodies[1].velocity.x, 3.0);
}

#[test]
fn records_and_impacts_through_the_solver_seam_match_the_function() {
    let sphere = ColliderShape::Sphere { radius: 1.0 };
    let make = || {
        let mut v = vec![
            body(3, Vec3::new(0.0, 0.0, 0.0), sphere, 10.0, true),
            body(1, Vec3::new(1.5, 0.0, 0.0), sphere, 10.0, true),
        ];
        v[0].velocity = Vec3::new(6.0, 0.0, 0.0);
        v
    };
    let params = StepParams {
        contact: ContactParams {
            collided_speed2: 4.0,
            ..ContactParams::default()
        },
        ..step_params()
    };
    let mut direct = make();
    let mut scratch = ContactScratch::new();
    let stats = step_contacts(&mut direct, &NoStatics, &params, &mut NoHooks, &mut scratch);
    assert_eq!(scratch.impacts().len(), 1);
    assert_eq!(scratch.impacts()[0].speed2, 36.0);

    let mut seam = make();
    let mut solver = ImpulseSolver::new();
    let mut hooks = NoHooks;
    let mut events = Vec::new();
    let world = ImpulseWorld {
        bodies: &mut seam,
        statics: &NoStatics,
        hooks: &mut hooks,
    };
    let seam_stats = solver.solve(world, &params, &mut events).expect("infallible");
    assert_eq!(seam_stats, stats);
    assert_eq!(events, scratch.records());
    assert_eq!(seam, direct);
}

/// A custom response that stops the pair and then relabels both bodies.
struct Relabel;

impl ContactPolicy<Option<Arc<CollisionModel>>> for Relabel {}

impl ContactHooks<Option<Arc<CollisionModel>>> for Relabel {
    fn pair_response(&mut self, _a: &Body, _b: &Body, base: PairResponse) -> PairResponse {
        PairResponse { custom: true, ..base }
    }

    fn custom_response(
        &mut self,
        a: &mut Body,
        b: &mut Body,
        contact: regia_phys_core::collide::PairContact,
        closing: f32,
    ) -> (f32, f32) {
        let _ = contact;
        a.id = id(70);
        b.id = id(71);
        a.velocity = Vec3::ZERO;
        b.velocity = Vec3::ZERO;
        (det_max(closing, 0.0) * 5.0, det_max(closing, 0.0))
    }
}

#[test]
fn records_and_impacts_name_the_bodies_paired_at_the_start_of_the_step() {
    let sphere = ColliderShape::Sphere { radius: 1.0 };
    let mut bodies = vec![
        body(3, Vec3::new(0.0, 0.0, 0.0), sphere, 10.0, true),
        body(1, Vec3::new(1.5, 0.0, 0.0), sphere, 10.0, true),
    ];
    bodies[0].velocity = Vec3::new(6.0, 0.0, 0.0);
    let params = StepParams {
        contact: ContactParams {
            collided_speed2: 4.0,
            ..ContactParams::default()
        },
        ..step_params()
    };
    let mut scratch = ContactScratch::new();
    step_contacts(&mut bodies, &NoStatics, &params, &mut Relabel, &mut scratch);
    let records: Vec<_> = scratch.records().iter().map(|r| (r.a.index, r.b.index)).collect();
    let impacts: Vec<_> = scratch.impacts().iter().map(|i| (i.a.index, i.b.index)).collect();
    // A hook may change a body's fields, but the reports name the bodies the step paired.
    assert_eq!(records, vec![(1, 3)]);
    assert_eq!(impacts, vec![(3, 1)]);
}

/// A hook that reports layers and ages from the body index and vetoes one pair.
struct Layered {
    veto: (u32, u32),
}

impl ContactPolicy<Option<Arc<CollisionModel>>> for Layered {}

impl ContactHooks<Option<Arc<CollisionModel>>> for Layered {
    fn hull(&self, _body: &Body) -> Option<Arc<CollisionModel>> {
        None
    }

    fn layers(&self, body: &Body) -> BodyLayers {
        // Index 4 is in layer 2 and meets layer 2 only.
        if body.id.index == 4 {
            BodyLayers {
                member: 2,
                collides: 2,
            }
        } else {
            BodyLayers {
                member: 1,
                collides: u32::MAX,
            }
        }
    }

    fn age_ticks(&self, body: &Body) -> u64 {
        u64::from(body.id.index) * 10
    }

    fn allow_pair(&mut self, a: &Body, b: &Body) -> bool {
        let key = (a.id.index.min(b.id.index), a.id.index.max(b.id.index));
        key != self.veto
    }
}

#[test]
fn the_pair_filter_and_the_pair_callback_drop_pairs() {
    let sphere = ColliderShape::Sphere { radius: 1.0 };
    let make = || -> Vec<Body> {
        (1..=4)
            .map(|i| body(i, Vec3::new(i as f32 * 0.5, 0.0, 0.0), sphere, 10.0, true))
            .collect()
    };
    let pairs = |filter: PairFilter, veto: (u32, u32)| {
        let mut bodies = make();
        let mut params = step_params();
        params.response.filter = filter;
        let mut scratch = ContactScratch::new();
        step_contacts(
            &mut bodies,
            &NoStatics,
            &params,
            &mut Layered { veto },
            &mut scratch,
        );
        scratch.pairs().to_vec()
    };
    // All four overlap: six broad pairs. Index 4 is in layer 2 and meets only layer 2, so its pairs
    // with the layer-1 bodies fail, leaving the three pairs among indices 1-3.
    let all = pairs(PairFilter::default(), (0, 0));
    assert_eq!(
        all.len(),
        3,
        "index 4 meets layer 2 only, the others are layer 1: {all:?}"
    );
    let vetoed = pairs(PairFilter::default(), (1, 2));
    assert_eq!(vetoed.len(), 2);
    // A layer mask without layer 1 drops every pair.
    let masked = pairs(
        PairFilter {
            layer_mask: 2,
            min_age_ticks: 0,
        },
        (0, 0),
    );
    assert!(masked.is_empty(), "{masked:?}");
    // Bodies younger than 25 ticks (indices 1 and 2) take no pair.
    let aged = pairs(
        PairFilter {
            layer_mask: u32::MAX,
            min_age_ticks: 25,
        },
        (0, 0),
    );
    assert!(
        aged.is_empty(),
        "only 3 is old enough among the layer-1 bodies: {aged:?}"
    );
}

#[test]
fn the_energy_safe_rule_clamps_restitution_and_legacy_keeps_it() {
    let sphere = ColliderShape::Sphere { radius: 1.0 };
    let shoot = |rule: ResponseRule| {
        let mut bodies = vec![
            body(1, Vec3::new(0.0, 0.0, 0.0), sphere, 10.0, true),
            body(2, Vec3::new(1.95, 0.0, 0.0), sphere, 10.0, false),
        ];
        bodies[0].velocity = Vec3::new(5.0, 0.0, 0.0);
        let mut params = step_params();
        params.response.rule = rule;
        let mut hooks = TestHooks {
            sweep: false,
            moving_restitution: 1.5,
            fixed_restitution: 1.5,
        };
        step_contacts(
            &mut bodies,
            &NoStatics,
            &params,
            &mut hooks,
            &mut ContactScratch::new(),
        );
        bodies[0].velocity.x
    };
    // Restitution 1.5 off a fixed body: legacy rebounds faster than it came, energy-safe (clamped
    // to 1) at most as fast.
    let legacy = shoot(ResponseRule::Legacy);
    let safe = shoot(ResponseRule::EnergySafe);
    assert!(legacy < -5.5, "legacy {legacy}");
    assert!((-5.0..0.0).contains(&safe), "energy-safe {safe}");
    assert_eq!(ResponseParams::default().rule, ResponseRule::EnergySafe);
}

#[test]
fn step_parameters_round_trip_and_hash_every_field() {
    let mut params = step_params();
    params.response.filter = PairFilter {
        layer_mask: 0b1011,
        min_age_ticks: 7,
    };
    let bytes = state::snapshot(&params, 11).expect("snapshot");
    let (tick, back): (u64, StepParams) = state::restore(&bytes).expect("restore");
    assert_eq!(tick, 11);
    assert_eq!(back, params);
    assert_eq!(back.state_hash(), params.state_hash());
    let base = params.state_hash();
    let mut changed = params;
    changed.response.filter.min_age_ticks = 8;
    assert_ne!(changed.state_hash(), base);
    let mut changed = params;
    changed.response.rule = ResponseRule::EnergySafe;
    assert_ne!(changed.state_hash(), base);
    let mut changed = params;
    changed.response.slop = 0.02;
    assert_ne!(changed.state_hash(), base);
    let mut changed = params;
    changed.contact.collided_speed2 = 1.0;
    assert_ne!(changed.state_hash(), base);
}
