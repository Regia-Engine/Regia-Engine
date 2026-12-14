// SPDX-License-Identifier: MPL-2.0
//! Energy acceptance for both contact pipelines (ADR-14778).
//!
//! **Soft Step world** (`World`, the `solver` module): a body spawned deep in static geometry leaves
//! at no more than `contact_speed`; the relax pass carries no push-out velocity; a walker-sized
//! capsule against a hull and a 30-chunk stack never gain kinetic plus potential energy beyond a
//! 0.1 % numeric band; a restitution-0.5 ball bounces lower every time; and the contact stiffness
//! limit (`WorldDef::max_contact_hertz`) keeps every requested stiffness energy-safe.
//!
//! **Hookable response** (`collide::step::step_contacts`): a pair resolved by the default response
//! ends no step with more kinetic energy than it started with, for mass ratios 1:1, 1:10 and 1:1000
//! and restitution 0, 0.5 and 1, and a converging crowd never gains kinetic energy. These run under
//! [`ResponseRule::EnergySafe`] with the default response only (no custom response hook): they do
//! not cover [`ResponseRule::Legacy`], which keeps out-of-range game numbers as given. The one
//! Legacy assertion is the walker-against-hull pump repro, which must pass under EnergySafe and
//! fail under Legacy.
//!
//! The energy rule of the controller seam (a pair with an immovable side) is tested with the seam
//! itself, not here.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::response::{
    ContactHooks, ContactPolicy, NoHooks, PairResponse, ResponseParams, ResponseRule, StepParams,
};
use regia_phys_core::collide::shape::ColliderShape;
use regia_phys_core::collide::step::{ContactScratch, NoStatics, step_contacts};
use regia_phys_core::collide::{CollideBody, ContactParams};
use regia_phys_core::float::{det_max, det_max_f64, det_min};
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::math::sqrt;
use regia_phys_core::types::Basis3;
use regia_phys_core::{BodyDef, BodyId, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

// ---------------------------------------------------------------------------------------------
// Soft Step world
// ---------------------------------------------------------------------------------------------

fn soft_world(def: WorldDef) -> World {
    World::new(WorldDef {
        enable_sleep: false,
        ..def
    })
}

fn ground(world: &mut World) -> BodyId {
    let plane = Shape::half_space(Vec3::Y, 0.0);
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(plane)))
        .unwrap()
}

fn dynamic(world: &mut World, at: Vec3, shape: Shape) -> BodyId {
    world
        .create_body(&BodyDef::new(BodyType::Dynamic, at, ShapeDef::new(shape)))
        .unwrap()
}

fn speed(v: Vec3) -> f32 {
    sqrt(v.dot(v))
}

/// Kinetic energy (linear and angular) plus potential energy `m·g·y` of the centre of mass, in
/// joules, measured from `y = 0`.
fn soft_energy(world: &World, ids: &[BodyId]) -> f64 {
    let g = -f64::from(world.def().gravity.y);
    ids.iter()
        .map(|&id| {
            let v = world.linear_velocity(id);
            let w = world.angular_velocity(id);
            let iw = world.world_inertia(id).mul_v(w);
            let m = f64::from(world.mass(id));
            0.5 * m * f64::from(v.dot(v))
                + 0.5 * f64::from(w.dot(iw))
                + m * g * f64::from(world.center_of_mass(id).y)
        })
        .sum()
}

/// How far over `contact_speed` a body's centre may travel per second while it is pushed out of a
/// multi-point contact (the cap holds per contact point, see the deep-start test).
const PUSH_TRAVEL_BOUND: f32 = 1.1;

/// The largest linear speed of `id` and the largest centre-of-mass travel per second over `steps`
/// steps.
fn exit_speeds(world: &mut World, id: BodyId, steps: u32) -> (f32, f32) {
    let mut fastest = 0.0f32;
    let mut farthest = 0.0f32;
    for _ in 0..steps {
        let before = world.center_of_mass(id);
        world.step(DT);
        fastest = det_max(fastest, speed(world.linear_velocity(id)));
        farthest = det_max(farthest, speed(world.center_of_mass(id) - before) / DT);
    }
    (fastest, farthest)
}

#[test]
fn a_body_spawned_half_a_metre_deep_leaves_at_no_more_than_contact_speed() {
    let shapes = [
        ("sphere", Shape::sphere(Vec3::ZERO, 0.5)),
        ("box", Shape::cuboid(0.5, 0.5, 0.5)),
        (
            "capsule",
            Shape::capsule(Vec3::new(-0.5, 0.0, 0.0), Vec3::new(0.5, 0.0, 0.0), 0.5),
        ),
    ];
    for (name, shape) in shapes {
        let mut world = soft_world(WorldDef::default());
        ground(&mut world);
        // Lowest point 0.5 m under the ground plane.
        let id = dynamic(&mut world, Vec3::ZERO, shape);
        let cap = world.def().contact_speed;
        let (fastest, farthest) = exit_speeds(&mut world, id, 240);
        let y = world.center_of_mass(id).y;
        println!("{name} 0.5 m deep: fastest {fastest} m/s, fastest travel {farthest} m/s, rests at y {y}");
        assert!(
            fastest <= cap,
            "{name} left at {fastest} m/s, over contact_speed {cap} m/s"
        );
        // The cap holds at each contact point. One Gauss-Seidel push pass over a two-point manifold
        // (the capsule) can move the centre a few percent faster than either point; the relax stage
        // takes that velocity back, so `fastest` above stays under the cap.
        assert!(
            farthest <= PUSH_TRAVEL_BOUND * cap,
            "{name} travelled {farthest} m/s, over {PUSH_TRAVEL_BOUND} x contact_speed {cap} m/s"
        );
        assert!(
            y > 0.45,
            "{name} still {y} m up after 4 s: it did not leave the ground"
        );
    }
}

#[test]
fn the_relax_pass_keeps_no_push_out_velocity() {
    // No gravity, a sphere half inside a static box: the push stage moves it out at up to
    // `contact_speed`, and the relax stage (no position bias while overlapping) takes that velocity
    // back, so the stored velocity stays near zero while the position still climbs out.
    let mut world = soft_world(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, -2.0, 0.0),
            ShapeDef::new(Shape::cuboid(4.0, 2.0, 4.0)),
        ))
        .unwrap();
    let id = dynamic(&mut world, Vec3::ZERO, Shape::sphere(Vec3::ZERO, 0.5));
    let cap = world.def().contact_speed;
    let mut fastest_stored = 0.0f32;
    let mut farthest = 0.0f32;
    for _ in 0..120 {
        let before = world.center_of_mass(id);
        world.step(DT);
        fastest_stored = det_max(fastest_stored, speed(world.linear_velocity(id)));
        farthest = det_max(farthest, speed(world.center_of_mass(id) - before) / DT);
    }
    let y = world.center_of_mass(id).y;
    println!(
        "push-out without gravity: stored speed at most {fastest_stored} m/s, travel at most {farthest} m/s, y {y}"
    );
    assert!(y > 0.48, "the sphere is still {} m deep", 0.5 - y);
    // One contact point: the travel is the cap, up to the f32 rounding of `Δposition / dt`.
    assert!(
        farthest <= cap * (1.0 + 1.0e-5),
        "pushed out at {farthest} m/s, over contact_speed {cap}"
    );
    assert!(
        fastest_stored <= 0.01,
        "the step stored {fastest_stored} m/s of push-out velocity"
    );
    assert!(
        speed(world.linear_velocity(id)) <= 1.0e-3,
        "it drifts on after leaving"
    );
}

/// Runs `steps` steps and returns (start energy, largest rise over the start, largest one-step rise).
fn soft_trace(world: &mut World, ids: &[BodyId], steps: u32) -> (f64, f64, f64) {
    let e0 = soft_energy(world, ids);
    let mut prev = e0;
    let mut over_start = f64::MIN;
    let mut over_step = f64::MIN;
    for _ in 0..steps {
        world.step(DT);
        let e = soft_energy(world, ids);
        over_start = det_max_f64(over_start, e - e0);
        over_step = det_max_f64(over_step, e - prev);
        prev = e;
    }
    (e0, over_start, over_step)
}

#[test]
fn a_walker_capsule_against_a_hull_gains_no_energy() {
    // A 1.8 m capsule walks at 4 m/s into a 2 m crate, and a second one stands pressed 5 cm into the
    // side of another crate: neither pair may pump the other.
    let mut world = soft_world(WorldDef::default());
    ground(&mut world);
    let walker_shape = Shape::capsule(Vec3::new(0.0, -0.55, 0.0), Vec3::new(0.0, 0.55, 0.0), 0.35);
    let mut walker = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.9, 0.0),
        ShapeDef::new(walker_shape.clone()),
    );
    walker.linear_velocity = Vec3::new(4.0, 0.0, 0.0);
    let walker = world.create_body(&walker).unwrap();
    let crate_a = dynamic(&mut world, Vec3::new(2.5, 1.0, 0.0), Shape::cuboid(1.0, 1.0, 1.0));
    let pressed = dynamic(&mut world, Vec3::new(0.0, 0.9, 6.0), walker_shape);
    let crate_b = dynamic(&mut world, Vec3::new(1.3, 1.0, 6.0), Shape::cuboid(1.0, 1.0, 1.0));
    let ids = [walker, crate_a, pressed, crate_b];
    let (e0, over_start, over_step) = soft_trace(&mut world, &ids, 600);
    let band = 1.0e-3 * e0;
    let fastest = ids
        .iter()
        .fold(0.0f32, |m, &id| det_max(m, speed(world.linear_velocity(id))));
    println!(
        "walker and hull: start {e0} J, largest rise {over_start} J over start, {over_step} J in a step, band {band} J, speed at end {fastest} m/s"
    );
    assert!(over_start <= band, "energy rose {over_start} J over the start");
    assert!(over_step <= band, "energy rose {over_step} J in one step");
}

/// A column of 30 chunks (1 m x 0.4 m x 1 m) standing on the ground, each resting on the one below.
fn chunk_stack(def: WorldDef) -> (World, Vec<BodyId>) {
    let mut world = soft_world(def);
    ground(&mut world);
    let half_y = 0.2;
    let mut ids = Vec::new();
    for k in 0..30 {
        let y = half_y + 2.0 * half_y * k as f32;
        ids.push(dynamic(
            &mut world,
            Vec3::new(0.0, y, 0.0),
            Shape::cuboid(0.5, half_y, 0.5),
        ));
    }
    (world, ids)
}

#[test]
fn a_thirty_chunk_stack_never_gains_energy_over_3600_steps() {
    let (mut world, ids) = chunk_stack(WorldDef::default());
    let top0 = world.center_of_mass(ids[29]);
    let (e0, over_start, over_step) = soft_trace(&mut world, &ids, 3600);
    let band = 1.0e-3 * e0;
    let top = world.center_of_mass(ids[29]);
    let d = top - top0;
    // Settling: the soft contacts compress under the column's weight, then the column stops sinking.
    // The 12 m column sways about a centimetre at the top, so only the sinking is checked here and the
    // sway is held to the tipping bound below.
    for _ in 0..600 {
        world.step(DT);
    }
    let end = world.center_of_mass(ids[29]);
    let creep = end - top;
    println!(
        "30-chunk stack: start {e0} J, largest rise {over_start} J over start, {over_step} J in a step, band {band} J, top moved {d:?}, then {creep:?} in 600 more steps"
    );
    assert!(over_start <= band, "energy rose {over_start} J over the start");
    assert!(over_step <= band, "energy rose {over_step} J in one step");
    for (when, moved) in [("3,600", d), ("4,200", end - top0)] {
        assert!(
            moved.x * moved.x + moved.z * moved.z < 0.05 * 0.05,
            "the stack tipped: the top moved {moved:?} after {when} steps"
        );
    }
    assert!(d.y <= 0.0, "the stack rose: the top moved {d:?}");
    assert!(
        creep.y.abs() < 1.0e-3,
        "the stack did not settle: the top sank {} m more after 3,600 steps",
        -creep.y
    );

    // The settled sag at 8 substeps, printed for the record and not asserted: at the same
    // `contact_hertz` it matches the 4-substep sag, because the sag follows the contact stiffness.
    let (mut fine, ids) = chunk_stack(WorldDef {
        substeps: 8,
        ..WorldDef::default()
    });
    for _ in 0..3600 {
        fine.step(DT);
    }
    println!(
        "30-chunk stack at 8 substeps: top moved {:?}",
        fine.center_of_mass(ids[29]) - top0
    );
}

#[test]
fn a_half_restitution_ball_bounces_lower_every_time() {
    let mut world = soft_world(WorldDef::default());
    ground(&mut world);
    let radius = 0.5;
    let drop = 2.0;
    let mut shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, radius));
    shape.material.restitution = 0.5;
    let ball = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, radius + drop, 0.0),
            shape,
        ))
        .unwrap();
    let mut apexes = Vec::new();
    let mut prev_y = radius + drop;
    let mut prev_vy = 0.0f32;
    for _ in 0..1200 {
        world.step(DT);
        let y = world.position(ball).y;
        let vy = world.linear_velocity(ball).y;
        // An apex under 1 mm is the resting ball's contact jitter, not a bounce.
        let apex = det_max(prev_y, y) - radius;
        if prev_vy > 0.0 && vy <= 0.0 && apex > 1.0e-3 {
            apexes.push(apex);
        }
        prev_y = y;
        prev_vy = vy;
    }
    println!("restitution 0.5 from {drop} m: apexes {apexes:?}");
    assert!(apexes.len() >= 3, "only {} bounces: {apexes:?}", apexes.len());
    let mut previous = drop;
    for (i, &apex) in apexes.iter().enumerate() {
        assert!(
            apex < previous,
            "bounce {} reached {apex} m, not under the {previous} m before it",
            i + 1
        );
        previous = apex;
    }
}

#[test]
fn every_requested_contact_stiffness_stays_energy_safe() {
    // The step uses at most `max_contact_hertz` (an eighth of the substep rate): a far stiffer request
    // must neither throw a deep body out faster than `contact_speed` nor make a drop bounce back
    // above where it fell from.
    for substeps in [1usize, 2, 4, 8] {
        for hertz in [5.0f32, 30.0, 120.0, 1000.0, 1.0e6] {
            let def = WorldDef {
                substeps,
                contact_hertz: hertz,
                ..WorldDef::default()
            };
            let limit = def.max_contact_hertz(DT);
            assert_eq!(def.effective_contact_hertz(DT), det_min(hertz, limit));

            let mut world = soft_world(def);
            ground(&mut world);
            let deep = dynamic(&mut world, Vec3::ZERO, Shape::cuboid(0.5, 0.5, 0.5));
            let (fastest, farthest) = exit_speeds(&mut world, deep, 240);
            assert!(
                fastest <= def.contact_speed && farthest <= def.contact_speed,
                "{hertz} Hz at {substeps} substeps: left at {fastest} m/s, travelled {farthest} m/s"
            );

            let mut world = soft_world(def);
            ground(&mut world);
            let ball = dynamic(
                &mut world,
                Vec3::new(0.0, 1.5, 0.0),
                Shape::sphere(Vec3::ZERO, 0.5),
            );
            let (e0, over_start, over_step) = soft_trace(&mut world, &[ball], 300);
            println!(
                "{hertz} Hz at {substeps} substeps (uses {} Hz): deep exit {fastest} m/s, travel \
                 {farthest} m/s; drop of {e0} J rose {over_start} J over start, {over_step} J in one step",
                def.effective_contact_hertz(DT)
            );
            assert!(
                over_start <= 1.0e-3 * e0,
                "{hertz} Hz at {substeps} substeps: a drop gained {over_start} J over {e0} J"
            );
        }
    }
}

#[test]
fn the_contact_stiffness_limit_is_an_eighth_of_the_substep_rate() {
    let def = WorldDef::default();
    // 60 Hz steps of 4 substeps: 240 Hz substeps, a 30 Hz limit. `1 / DT` is 60 only to f32
    // rounding, so the limit is 29.999998 Hz and the 30 Hz default runs at it.
    let rate = |substeps: usize| substeps as f32 * (1.0 / DT);
    assert_eq!(def.max_contact_hertz(DT), 0.125 * rate(4));
    assert!((def.max_contact_hertz(DT) - 30.0).abs() < 1.0e-5);
    assert_eq!(
        def.effective_contact_hertz(DT),
        det_min(def.contact_hertz, def.max_contact_hertz(DT))
    );
    assert!((def.effective_contact_hertz(DT) - def.contact_hertz).abs() < 1.0e-5);
    let stiff = WorldDef {
        contact_hertz: 500.0,
        substeps: 2,
        ..def
    };
    assert_eq!(stiff.effective_contact_hertz(DT), 0.125 * rate(2));
    // A request outside the range is clamped into it, never used as given.
    for bad in [-5.0f32, f32::NAN] {
        let w = WorldDef {
            contact_hertz: bad,
            ..def
        };
        assert_eq!(w.effective_contact_hertz(DT), 0.0, "{bad} Hz");
    }
    let zero = WorldDef { substeps: 0, ..def };
    assert_eq!(
        zero.max_contact_hertz(DT),
        0.125 * rate(1),
        "zero substeps runs one"
    );
    assert_eq!(def.max_contact_hertz(0.0), 0.0, "a zero step has no substep rate");
}

/// The bits of every body's position, rotation and velocities after 120 steps of a scene with a box
/// spawned 0.5 m into the ground (push-out), a sphere dropped on the ground (static contact) and a box
/// resting on another box (dynamic contact).
fn contact_scene_bits(def: WorldDef) -> Vec<u32> {
    let mut world = soft_world(def);
    ground(&mut world);
    let ids = [
        dynamic(&mut world, Vec3::ZERO, Shape::cuboid(0.5, 0.5, 0.5)),
        dynamic(
            &mut world,
            Vec3::new(3.0, 1.5, 0.0),
            Shape::sphere(Vec3::ZERO, 0.5),
        ),
        dynamic(
            &mut world,
            Vec3::new(-3.0, 0.5, 0.0),
            Shape::cuboid(0.5, 0.5, 0.5),
        ),
        dynamic(
            &mut world,
            Vec3::new(-3.0, 1.45, 0.0),
            Shape::cuboid(0.5, 0.5, 0.5),
        ),
    ];
    for _ in 0..120 {
        world.step(DT);
    }
    let mut bits = Vec::new();
    for id in ids {
        let q = world.rotation(id);
        for v in [
            world.position(id),
            q.v,
            world.linear_velocity(id),
            world.angular_velocity(id),
        ] {
            bits.extend([v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]);
        }
        bits.push(q.s.to_bits());
    }
    bits
}

#[test]
fn negative_or_nan_contact_settings_step_as_zero() {
    // Each of the three soft contact settings, set negative or NaN, must step bit for bit like the
    // same world with that setting at 0, and stay finite.
    type Set = fn(&mut WorldDef, f32);
    let settings: [(&str, Set); 3] = [
        ("contact_hertz", |d, x| d.contact_hertz = x),
        ("contact_damping_ratio", |d, x| d.contact_damping_ratio = x),
        ("contact_speed", |d, x| d.contact_speed = x),
    ];
    for (name, set) in settings {
        let mut zero = WorldDef::default();
        set(&mut zero, 0.0);
        let want = contact_scene_bits(zero);
        assert!(
            want.iter().all(|&b| f32::from_bits(b).is_finite()),
            "{name} = 0 left a non-finite state"
        );
        for bad in [-1.0f32, -3.0, f32::NEG_INFINITY, f32::NAN] {
            let mut def = WorldDef::default();
            set(&mut def, bad);
            assert_eq!(
                contact_scene_bits(def),
                want,
                "{name} = {bad} did not step as {name} = 0"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Hookable response
// ---------------------------------------------------------------------------------------------

type Model = Option<Arc<CollisionModel>>;
type Body = CollideBody<Model>;

fn body(index: u32, at: Vec3, shape: ColliderShape, mass: f32, moving: bool, user: Model) -> Body {
    let id = EntityId { index, generation: 0 };
    CollideBody::new(id, at, Basis3::IDENTITY, shape, mass, moving, user)
}

fn kinetic(bodies: &[Body]) -> f64 {
    bodies
        .iter()
        .filter(|b| b.moving)
        .map(|b| 0.5 * f64::from(b.mass) * f64::from(b.velocity.dot(b.velocity)))
        .sum()
}

/// One game tick: every moving body moves by its velocity, then the contact step runs.
fn tick<H: ContactHooks<Model>>(
    bodies: &mut [Body],
    params: &StepParams,
    hooks: &mut H,
    scratch: &mut ContactScratch,
) {
    for b in bodies.iter_mut() {
        b.start = b.position;
        if b.moving {
            b.position += b.velocity.scale(DT);
        }
    }
    step_contacts(bodies, &NoStatics, params, hooks, scratch);
}

fn default_params(restitution: f32) -> StepParams {
    StepParams {
        contact: ContactParams::default(),
        response: ResponseParams {
            restitution,
            ..ResponseParams::default()
        },
    }
}

/// Runs `ticks` ticks and returns (start kinetic energy, largest one-tick rise, largest rise over
/// the start, ticks with a contact).
fn hook_trace<H: ContactHooks<Model>>(
    bodies: &mut [Body],
    params: &StepParams,
    hooks: &mut H,
    ticks: u32,
) -> (f64, f64, f64, u32) {
    let mut scratch = ContactScratch::new();
    let e0 = kinetic(bodies);
    let mut prev = e0;
    let mut over_tick = f64::MIN;
    let mut over_start = f64::MIN;
    let mut touching = 0;
    for _ in 0..ticks {
        tick(bodies, params, hooks, &mut scratch);
        if !scratch.records().is_empty() {
            touching += 1;
        }
        let e = kinetic(bodies);
        over_tick = det_max_f64(over_tick, e - prev);
        over_start = det_max_f64(over_start, e - e0);
        prev = e;
    }
    (e0, over_tick, over_start, touching)
}

#[test]
fn a_default_pair_never_ends_with_more_kinetic_energy() {
    let sphere = ColliderShape::Sphere { radius: 0.5 };
    // Side: a glancing hit in the plane, with tangential speed for friction. Top: one body dropping
    // onto the other, a landing along up.
    let layouts = [
        ("side", Vec3::new(-1.5, 0.0, 0.2), Vec3::new(4.0, 0.0, 1.5)),
        ("top", Vec3::new(0.1, 1.5, 0.0), Vec3::new(0.5, -4.0, 0.3)),
    ];
    for mass in [1.0f32, 10.0, 1000.0] {
        for e in [0.0f32, 0.5, 1.0] {
            for (name, at, v) in layouts {
                for light_first in [true, false] {
                    let mut light = body(1, at, sphere, 1.0, true, None);
                    light.velocity = v;
                    let mut heavy = body(2, Vec3::ZERO, sphere, mass, true, None);
                    heavy.velocity = Vec3::new(-1.0, 0.0, -0.5);
                    let mut bodies = if light_first {
                        vec![light, heavy]
                    } else {
                        vec![heavy, light]
                    };
                    let params = default_params(e);
                    assert_eq!(params.response.rule, ResponseRule::EnergySafe);
                    let (e0, over_tick, over_start, touching) =
                        hook_trace(&mut bodies, &params, &mut NoHooks, 120);
                    let case = format!("1:{mass}, restitution {e}, {name}, light first {light_first}");
                    assert!(touching > 0, "{case}: the pair never touched");
                    // Relative to the start: f32 velocities carry about 1e-7 relative error.
                    let tol = 1.0e-6 * e0;
                    assert!(
                        over_tick <= tol,
                        "{case}: kinetic energy rose {over_tick} J in one tick (start {e0} J)"
                    );
                    assert!(
                        over_start <= tol,
                        "{case}: kinetic energy rose {over_start} J over the start {e0} J"
                    );
                }
            }
        }
    }
}

#[test]
fn a_converging_crowd_never_gains_kinetic_energy() {
    let sphere = ColliderShape::Sphere { radius: 0.5 };
    for e in [0.0f32, 0.5, 1.0] {
        let mut bodies = Vec::new();
        for k in 0..16u32 {
            let ring = k as f32 * (core::f32::consts::TAU / 16.0);
            let (s, c) = (regia_phys_core::math::sin(ring), regia_phys_core::math::cos(ring));
            let mass = [1.0f32, 10.0, 1000.0][k as usize % 3];
            let mut b = body(k, Vec3::new(4.0 * c, 0.0, 4.0 * s), sphere, mass, true, None);
            // Inwards, with a swirl so the hits are glancing.
            b.velocity = Vec3::new(-3.0 * c - 0.8 * s, 0.0, -3.0 * s + 0.8 * c);
            bodies.push(b);
        }
        let (e0, over_tick, over_start, touching) =
            hook_trace(&mut bodies, &default_params(e), &mut NoHooks, 240);
        println!(
            "crowd, restitution {e}: start {e0} J, rises {over_tick} J per tick, {over_start} J over start, {touching} ticks in contact"
        );
        assert!(touching > 0);
        let tol = 1.0e-6 * e0;
        assert!(
            over_tick <= tol,
            "restitution {e}: kinetic energy rose {over_tick} J in one tick"
        );
        assert!(
            over_start <= tol,
            "restitution {e}: kinetic energy rose {over_start} J over the start"
        );
    }
}

/// A game's response numbers: hulls from the body payload and one restitution for every pair.
struct GameHooks {
    restitution: f32,
}

impl ContactPolicy<Model> for GameHooks {}

impl ContactHooks<Model> for GameHooks {
    fn hull(&self, body: &Body) -> Model {
        body.user.clone()
    }

    fn pair_response(&mut self, _a: &Body, _b: &Body, base: PairResponse) -> PairResponse {
        PairResponse {
            restitution: self.restitution,
            ..base
        }
    }
}

/// A one-part hull model, the box of half size `half` centred on the body.
fn block(half: [f32; 3]) -> Arc<CollisionModel> {
    let mut pts = Vec::with_capacity(8);
    for x in [-half[0], half[0]] {
        for y in [-half[1], half[1]] {
            for z in [-half[2], half[2]] {
                pts.push([x, y, z]);
            }
        }
    }
    let part = ConvexPart::from_points("block", &pts, &HullParams::default()).expect("convex block");
    Arc::new(CollisionModel::from_parts(vec![part]).expect("model"))
}

fn hull_body(index: u32, at: Vec3, model: &Arc<CollisionModel>, mass: f32, moving: bool) -> Body {
    let shape = ColliderShape::Hull {
        centre: [0.0; 3],
        radius: 2.0,
        wall: 2.0,
    };
    body(index, at, shape, mass, moving, Some(Arc::clone(model)))
}

/// A walker between a fixed wall and a moving 1500 kg hull, the hull between the walker and a second
/// fixed wall, every pair in contact, with a game restitution of 1.5 on every pair. Returns (start
/// kinetic energy, largest kinetic energy, largest speed) over 600 ticks.
fn walker_against_hull(rule: ResponseRule) -> (f64, f64, f32) {
    let wall = block([0.5, 1.0, 1.0]);
    let hull = block([1.0, 1.0, 1.0]);
    let walker = ColliderShape::Sphere { radius: 0.5 };
    let mut bodies = vec![
        hull_body(1, Vec3::new(-3.0, 0.0, 0.0), &wall, 1.0, false),
        body(2, Vec3::new(-2.0, 0.0, 0.0), walker, 80.0, true, None),
        hull_body(3, Vec3::new(-0.5, 0.0, 0.0), &hull, 1500.0, true),
        hull_body(4, Vec3::new(1.0, 0.0, 0.0), &wall, 1.0, false),
    ];
    bodies[1].velocity = Vec3::new(2.0, 0.0, 0.0);
    let mut params = default_params(0.0);
    params.response.rule = rule;
    let mut hooks = GameHooks { restitution: 1.5 };
    let mut scratch = ContactScratch::new();
    let e0 = kinetic(&bodies);
    let mut most = e0;
    let mut fastest = 0.0f32;
    for _ in 0..600 {
        tick(&mut bodies, &params, &mut hooks, &mut scratch);
        most = det_max_f64(most, kinetic(&bodies));
        for b in &bodies {
            fastest = det_max(fastest, speed(b.velocity));
        }
    }
    (e0, most, fastest)
}

#[test]
fn a_walker_in_contact_with_a_hull_is_not_pumped_under_the_energy_safe_rule() {
    let (e0, most, fastest) = walker_against_hull(ResponseRule::EnergySafe);
    println!("energy-safe: start {e0} J, most {most} J, fastest {fastest} m/s");
    assert!(
        most <= e0 * (1.0 + 1.0e-6),
        "the contact pumped {most} J from {e0} J"
    );
    assert!(
        fastest <= 2.0 * (1.0 + 1.0e-6),
        "a body reached {fastest} m/s from 2 m/s"
    );

    // The same game numbers under the legacy rule pump both bodies: this is the repro.
    let (e0, most, fastest) = walker_against_hull(ResponseRule::Legacy);
    println!("legacy: start {e0} J, most {most} J, fastest {fastest} m/s");
    assert!(most > 10.0 * e0, "legacy pumped only to {most} J from {e0} J");
    assert!(fastest > 20.0, "legacy reached only {fastest} m/s");
}
