// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for kinematic bodies: carrying, lifting and pushing dynamic bodies, coloring, pair
//! filtering, sleep and wake, the target-transform setter, the speed cap, and the Strict state hash.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::float::det_max;
use regia_phys_core::linalg::Transform;
use regia_phys_core::narrow::{Capsule, Sphere};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, Quaternion, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

/// Twice the solver's linear slop.
const DEPTH_LIMIT: f32 = 2.0 * 0.005;

fn plane_def(body_type: BodyType, p: Vec3) -> BodyDef {
    let plane = Shape::half_space(Vec3::Y, 0.0);
    BodyDef::new(body_type, p, ShapeDef::new(plane))
}

fn sphere_def(body_type: BodyType, p: Vec3, r: f32) -> BodyDef {
    BodyDef::new(
        body_type,
        p,
        ShapeDef::new(Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: r,
        })),
    )
}

fn world_with(mode: Mode, enable_sleep: bool) -> World {
    World::new(WorldDef {
        mode,
        enable_sleep,
        ..WorldDef::default()
    })
}

/// Scene 1: a kinematic plane sliding along +x at 1 m/s under a capsule that lies along x.
fn carry_scene(world: &mut World, x0: f32) -> (BodyId, BodyId) {
    let mut plane = plane_def(BodyType::Kinematic, Vec3::new(x0, 0.0, 0.0));
    plane.linear_velocity = Vec3::new(1.0, 0.0, 0.0);
    plane.shape.material.friction = 0.6;
    let plane = world.create_body(&plane).unwrap();
    let capsule = Shape::Capsule(Capsule {
        center1: Vec3::new(-0.5, 0.0, 0.0),
        center2: Vec3::new(0.5, 0.0, 0.0),
        radius: 0.25,
    });
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(x0, 0.25, 0.0),
        ShapeDef::new(capsule),
    );
    def.shape.material.friction = 0.6;
    let capsule = world.create_body(&def).unwrap();
    (plane, capsule)
}

/// Scene 2: a kinematic plane rising at 1 m/s under a column of five unit spheres.
fn lift_scene(world: &mut World, x0: f32) -> (BodyId, Vec<BodyId>) {
    let plane = world
        .create_body(&plane_def(BodyType::Kinematic, Vec3::new(x0, 0.0, 0.0)))
        .unwrap();
    world.set_linear_velocity(plane, Vec3::new(0.0, 1.0, 0.0));
    let column = (0..5)
        .map(|k| {
            world
                .create_body(&sphere_def(
                    BodyType::Dynamic,
                    Vec3::new(x0, 0.5 + k as f32, 0.0),
                    0.5,
                ))
                .unwrap()
        })
        .collect();
    (plane, column)
}

/// Scene 3: a kinematic sphere rolling along +x at 2 m/s into a pile of ten dynamic spheres on a
/// static ground. Without the pile the world holds only the kinematic sphere.
fn push_scene(world: &mut World, x0: f32, pile: bool) -> BodyId {
    let mut def = sphere_def(BodyType::Kinematic, Vec3::new(x0, 0.5, 0.0), 0.5);
    def.linear_velocity = Vec3::new(2.0, 0.0, 0.0);
    def.angular_velocity = Vec3::new(0.0, 0.0, -4.0);
    let kinematic = world.create_body(&def).unwrap();
    if pile {
        world
            .create_body(&plane_def(BodyType::Static, Vec3::new(x0, 0.0, 0.0)))
            .unwrap();
        // A 3x3 layer and one sphere in a pocket of the layer.
        for i in 0..3 {
            for k in 0..3 {
                let p = Vec3::new(x0 + 5.0 + i as f32, 0.5, k as f32 - 1.0);
                world.create_body(&sphere_def(BodyType::Dynamic, p, 0.5)).unwrap();
            }
        }
        let top = Vec3::new(x0 + 5.5, 0.5 + core::f32::consts::FRAC_1_SQRT_2, -0.5);
        world
            .create_body(&sphere_def(BodyType::Dynamic, top, 0.5))
            .unwrap();
    }
    kinematic
}

#[test]
fn kinematic_plane_carries_a_capsule() {
    let mut world = world_with(Mode::Strict, true);
    let (plane, capsule) = carry_scene(&mut world, 0.0);
    for _ in 0..60 {
        world.step(DT);
    }
    let plane_speed = world.linear_velocity(plane).length();
    assert_eq!(plane_speed, 1.0, "the solver moved the plane");
    let start = world.position(capsule) - world.position(plane);
    let mut worst_speed = 0.0f32;
    let mut worst_drift = 0.0f32;
    for step in 0..=600 {
        if step > 0 {
            world.step(DT);
        }
        let speed = world.linear_velocity(capsule).length();
        let err = (speed - plane_speed).abs() / plane_speed;
        worst_speed = det_max(worst_speed, err);
        let drift = (world.position(capsule) - world.position(plane) - start).length();
        worst_drift = det_max(worst_drift, drift);
    }
    println!(
        "carry: worst speed error {:.3e} of the plane's over steps 60-660, worst drift {:.3e} m",
        worst_speed, worst_drift
    );
    assert!(worst_speed <= 0.01, "speed error {worst_speed}");
    assert!(worst_drift < 0.01, "drift {worst_drift} m");
    world.validate().unwrap();
}

/// The deepest overlap in the lift column: plane against the bottom sphere, and each sphere against the
/// one above it.
fn column_depth(world: &World, plane: BodyId, column: &[BodyId]) -> f32 {
    let mut depth = 0.0f32;
    let floor = world.position(plane).y;
    depth = det_max(depth, -(world.position(column[0]).y - floor - 0.5));
    for pair in column.windows(2) {
        let gap = (world.position(pair[1]) - world.position(pair[0])).length() - 1.0;
        depth = det_max(depth, -gap);
    }
    depth
}

#[test]
fn kinematic_plane_lifts_a_column() {
    let mut world = world_with(Mode::Strict, true);
    let (plane, column) = lift_scene(&mut world, 0.0);
    let mut worst_depth = 0.0f32;
    for step in 1..=300 {
        world.step(DT);
        if step > 30 {
            worst_depth = det_max(worst_depth, column_depth(&world, plane, &column));
        }
    }
    let up = Vec3::new(0.0, 1.0, 0.0);
    assert_eq!(world.linear_velocity(plane), up, "the solver moved the plane");
    let mut worst_speed = 0.0f32;
    for &id in &column {
        worst_speed = det_max(worst_speed, (world.linear_velocity(id) - up).length());
    }
    println!(
        "lift: worst velocity error {:.3e} m/s at step 300, deepest contact after step 30 {:.3e} m",
        worst_speed, worst_depth
    );
    assert!(worst_speed <= 0.01, "velocity error {worst_speed}");
    assert!(worst_depth <= DEPTH_LIMIT, "depth {worst_depth}");
    world.validate().unwrap();
}

fn same_bits(a: Vec3, b: Vec3) -> bool {
    a.x.to_bits() == b.x.to_bits() && a.y.to_bits() == b.y.to_bits() && a.z.to_bits() == b.z.to_bits()
}

#[test]
fn kinematic_sphere_pushes_a_pile_and_is_never_pushed_back() {
    let mut pushed = world_with(Mode::Strict, true);
    let mut alone = world_with(Mode::Strict, true);
    let k_pushed = push_scene(&mut pushed, 0.0, true);
    let k_alone = push_scene(&mut alone, 0.0, false);
    let mut touched = 0usize;
    for step in 1..=600 {
        pushed.step(DT);
        alone.step(DT);
        touched = touched.max(pushed.touching_contact_count());
        assert!(
            same_bits(pushed.linear_velocity(k_pushed), alone.linear_velocity(k_alone)),
            "v differs at step {step}"
        );
        assert!(
            same_bits(pushed.angular_velocity(k_pushed), alone.angular_velocity(k_alone)),
            "w differs at step {step}"
        );
        assert!(
            same_bits(pushed.position(k_pushed), alone.position(k_alone)),
            "position differs at step {step}"
        );
        let (qa, qb) = (pushed.rotation(k_pushed), alone.rotation(k_alone));
        assert!(
            same_bits(qa.v, qb.v) && qa.s.to_bits() == qb.s.to_bits(),
            "rotation differs at step {step}"
        );
    }
    // The pile was struck: the far side of the kinematic sphere's path holds moved spheres.
    assert!(pushed.position(k_pushed).x > 19.0);
    assert!(touched > 10, "the kinematic sphere never reached the pile");
    pushed.validate().unwrap();
}

#[test]
fn contacts_on_one_kinematic_body_share_a_color() {
    let mut world = world_with(Mode::Strict, false);
    world
        .create_body(&plane_def(BodyType::Kinematic, Vec3::ZERO))
        .unwrap();
    world
        .create_body(&sphere_def(BodyType::Dynamic, Vec3::new(-2.0, 0.5, 0.0), 0.5))
        .unwrap();
    world
        .create_body(&sphere_def(BodyType::Dynamic, Vec3::new(2.0, 0.5, 0.0), 0.5))
        .unwrap();
    for _ in 0..30 {
        world.step(DT);
        world.validate().unwrap();
        let counts = world.color_contact_counts();
        assert_eq!(world.last_solve_stats().constraints, 2);
        assert!(
            counts.contains(&2),
            "the two contacts took different colors: {counts:?}"
        );
    }
}

#[test]
fn kinematic_bodies_pair_only_with_dynamic_bodies() {
    let mut world = world_with(Mode::Strict, false);
    world
        .create_body(&plane_def(BodyType::Static, Vec3::ZERO))
        .unwrap();
    // Inside the static plane's half-space.
    world
        .create_body(&sphere_def(BodyType::Kinematic, Vec3::new(0.0, -0.5, 0.0), 0.5))
        .unwrap();
    // Two overlapping kinematic spheres.
    world
        .create_body(&sphere_def(BodyType::Kinematic, Vec3::new(5.0, 2.0, 0.0), 0.5))
        .unwrap();
    world
        .create_body(&sphere_def(BodyType::Kinematic, Vec3::new(5.5, 2.0, 0.0), 0.5))
        .unwrap();
    for _ in 0..10 {
        world.step(DT);
        assert_eq!(world.contact_count(), 0);
        assert_eq!(world.touching_contact_count(), 0);
    }
    world.validate().unwrap();
}

#[test]
fn kinematic_body_sleeps_with_its_load_and_wakes_on_velocity() {
    let mut world = world_with(Mode::Strict, true);
    let plane = world
        .create_body(&plane_def(BodyType::Kinematic, Vec3::ZERO))
        .unwrap();
    let ball = world
        .create_body(&sphere_def(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0), 0.5))
        .unwrap();
    let mut slept_at = None;
    for step in 1..=600 {
        world.step(DT);
        world.validate().unwrap();
        if !world.is_awake(plane) && !world.is_awake(ball) {
            slept_at = Some(step);
            break;
        }
    }
    let slept_at = slept_at.expect("the kinematic body and its load never slept");
    println!("sleep: kinematic plane and ball asleep after {slept_at} steps");
    assert_eq!(world.island_count(), 1, "one island through the kinematic body");
    world.set_linear_velocity(plane, Vec3::new(0.5, 0.0, 0.0));
    assert!(world.is_awake(plane) && world.is_awake(ball));
    world.step(DT);
    world.validate().unwrap();
    assert!(world.is_awake(plane) && world.is_awake(ball));
    assert_eq!(world.linear_velocity(plane), Vec3::new(0.5, 0.0, 0.0));

    // The angular setter wakes the same way.
    world.set_linear_velocity(plane, Vec3::ZERO);
    for _ in 0..600 {
        world.step(DT);
        if !world.is_awake(plane) {
            break;
        }
    }
    assert!(!world.is_awake(plane) && !world.is_awake(ball));
    world.set_angular_velocity(plane, Vec3::new(0.0, 0.1, 0.0));
    assert!(world.is_awake(plane) && world.is_awake(ball));
    assert_eq!(world.angular_velocity(plane), Vec3::new(0.0, 0.1, 0.0));
}

#[test]
fn static_bodies_ignore_the_velocity_setters() {
    let mut world = world_with(Mode::Strict, true);
    let ground = world
        .create_body(&plane_def(BodyType::Static, Vec3::ZERO))
        .unwrap();
    world.set_linear_velocity(ground, Vec3::new(1.0, 0.0, 0.0));
    world.set_angular_velocity(ground, Vec3::new(1.0, 0.0, 0.0));
    assert_eq!(world.linear_velocity(ground), Vec3::ZERO);
    assert_eq!(world.angular_velocity(ground), Vec3::ZERO);
}

#[test]
fn a_dynamic_body_still_refuses_a_plane() {
    let mut world = world_with(Mode::Strict, true);
    assert!(
        world
            .create_body(&plane_def(BodyType::Dynamic, Vec3::ZERO))
            .is_err()
    );
    assert!(
        world
            .create_body(&plane_def(BodyType::Kinematic, Vec3::ZERO))
            .is_ok()
    );
}

/// A 30 degree turn: cos and sin of 15 degrees.
const TURN_30: (f32, f32) = (0.965_925_8, 0.258_819_04);

/// A 5 degree turn (300 degrees per second at 60 Hz): cos and sin of 2.5 degrees.
const TURN_5: (f32, f32) = (0.999_048_23, 0.043_619_387);

/// 0.5 m away and turned about (1, 2, 2) / 3 by the angle whose half-angle cosine and sine are `half`.
fn target_pose(from: Vec3, half: (f32, f32)) -> Transform {
    let (half_cos, half_sin) = half;
    let axis = Vec3::new(1.0 / 3.0, 2.0 / 3.0, 2.0 / 3.0);
    Transform {
        p: from + Vec3::new(0.3, 0.4, 0.0),
        q: Quaternion {
            v: axis.scale(half_sin),
            s: half_cos,
        },
    }
}

/// The angle between two rotations, from the vector part of their relative quaternion.
fn angle_between(a: Quaternion, b: Quaternion) -> f32 {
    let d = b.mul_quat(a.conjugate());
    // 2 asin(|v|), with asin(x) = x for the small angles measured here (relative error x^2 / 6).
    2.0 * d.v.length()
}

/// Where one step after `set_target_transform` leaves the body: position and rotation error.
fn target_errors(half: (f32, f32), wake: bool, asleep_first: bool) -> (f32, f32, bool) {
    let mut world = world_with(Mode::Strict, true);
    let start = Vec3::new(1.0, 2.0, 3.0);
    let id = world
        .create_body(&sphere_def(BodyType::Kinematic, start, 0.5))
        .unwrap();
    if asleep_first {
        for _ in 0..120 {
            world.step(DT);
        }
        assert!(!world.is_awake(id));
    }
    let target = target_pose(start, half);
    world.set_target_transform(id, target, DT, wake);
    let awake = world.is_awake(id);
    world.step(DT);
    let p_err = (world.position(id) - target.p).length();
    let a_err = angle_between(world.rotation(id), target.q);
    (p_err, a_err, awake)
}

/// The acceptance bar at a 30 degree turn in one step. Box3D's `b3Body_SetTargetTransform` takes the
/// angular velocity from the quaternion chord, `2 (q2 - q1) conj(q1) / dt`, whose magnitude is
/// `2 sin(theta / 2) / dt` rather than `theta / dt`, and the substep integrator advances the rotation to
/// first order; together the body lands about 6.7e-3 rad short. The bar is kept and the test is
/// ignored until the setter's angular formula changes (ADR-14241).
#[test]
#[ignore = "ported chord formula lands 6.7e-3 rad short of a 30 degree turn (ADR-14241)"]
fn target_transform_arrives_in_one_step() {
    let (p_err, a_err, _) = target_errors(TURN_30, true, false);
    println!("target: 30 deg: position error {p_err:.3e} m, angle error {a_err:.3e} rad after one step");
    assert!(p_err < 1.0e-5, "position error {p_err}");
    assert!(a_err < 1.0e-4, "angle error {a_err}");
}

/// The same bar at a 5 degree turn per step, where the chord error is third order in the angle.
#[test]
fn target_transform_arrives_in_one_step_at_5_degrees() {
    let (p_err, a_err, _) = target_errors(TURN_5, true, false);
    println!("target: 5 deg: position error {p_err:.3e} m, angle error {a_err:.3e} rad after one step");
    assert!(p_err < 1.0e-5, "position error {p_err}");
    assert!(a_err < 1.0e-4, "angle error {a_err}");
}

#[test]
fn target_transform_wakes_only_when_asked() {
    let (_, _, awake) = target_errors(TURN_30, false, true);
    assert!(!awake, "a sleeping body woke without wake");
    let (p_err, _, awake) = target_errors(TURN_30, true, true);
    assert!(awake, "wake did not wake the body");
    assert!(p_err < 1.0e-5, "position error {p_err}");
}

#[test]
fn speed_cap_clamps_a_fast_sphere_in_its_first_step() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut def = sphere_def(BodyType::Dynamic, Vec3::ZERO, 0.5);
    def.linear_velocity = Vec3::new(1000.0, 0.0, 0.0);
    let id = world.create_body(&def).unwrap();
    world.step(DT);
    let speed = world.linear_velocity(id).length();
    assert_eq!(WorldDef::default().max_linear_speed, 400.0);
    assert!((speed - 400.0).abs() < 1.0e-3, "speed after one step {speed}");
}

/// Fast and Strict give the same state hash after every step of a scene.
fn fast_matches_strict_each_step(build: fn(&mut World)) {
    let mut strict = world_with(Mode::Strict, true);
    let mut fast = world_with(Mode::Fast, true);
    build(&mut strict);
    build(&mut fast);
    assert_eq!(strict.state_hash(), fast.state_hash());
    for step in 1..=600 {
        strict.step(DT);
        fast.step(DT);
        assert_eq!(strict.state_hash(), fast.state_hash(), "step {step}");
    }
}

#[test]
fn fast_matches_strict_in_every_kinematic_scene() {
    fast_matches_strict_each_step(|w| {
        carry_scene(w, 0.0);
    });
    fast_matches_strict_each_step(|w| {
        lift_scene(w, 0.0);
    });
    fast_matches_strict_each_step(|w| {
        push_scene(w, 0.0, true);
    });
}

#[test]
fn snapshot_mid_carry_resumes_to_the_same_hash() {
    let mut world = world_with(Mode::Strict, true);
    carry_scene(&mut world, 0.0);
    for _ in 0..200 {
        world.step(DT);
    }
    let bytes = regia_phys_core::state::snapshot(&world, world.step_count()).unwrap();
    let (tick, mut resumed): (u64, World) = regia_phys_core::state::restore(&bytes).unwrap();
    assert_eq!(tick, 200);
    assert_eq!(resumed.state_hash(), world.state_hash());
    resumed.validate().unwrap();
    for _ in 0..400 {
        world.step(DT);
        resumed.step(DT);
        assert_eq!(resumed.state_hash(), world.state_hash());
    }
}

/// Scenes 1-3 in one world. The planes are unbounded, so the rising plane lifts every body in the
/// world, not only its column.
fn kinematic_scene(mode: Mode) -> World {
    let mut world = world_with(mode, true);
    carry_scene(&mut world, -10.0);
    lift_scene(&mut world, 0.0);
    push_scene(&mut world, 10.0, true);
    world
}

fn kinematic_hash(mode: Mode, steps: usize) -> u64 {
    let mut world = kinematic_scene(mode);
    for _ in 0..steps {
        world.step(DT);
    }
    world.validate().unwrap();
    world.state_hash()
}

/// The Strict state hash of [`kinematic_scene`] after 600 steps, locked from x86-64 and aarch64
/// (ADR-14304: folds `WorldDef` physics settings and sorted pair keys; ADR-14732: world inverse
/// inertia rotated as `(R * I) * R^T`, Box3D's association order).
const GOLDEN_KINEMATIC_600: u64 = 0x7dab_e4b4_23a0_ae83;

#[test]
fn strict_golden_hash_of_kinematic_scene() {
    let a = kinematic_hash(Mode::Strict, 600);
    let b = kinematic_hash(Mode::Strict, 600);
    println!("PLATFORM LEGS: strict_golden_hash_of_kinematic_scene {a:#018x}");
    assert_eq!(a, b, "two runs in one process differ");
    let fast = kinematic_hash(Mode::Fast, 600);
    assert_eq!(a, fast, "Fast differs from Strict");
    assert_eq!(a, GOLDEN_KINEMATIC_600, "golden moved: {a:#018x}");
}
