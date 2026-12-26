// SPDX-License-Identifier: MPL-2.0
//! Cross-architecture evidence for rapier (ADR-8511, proposed; spec 15 § 5).
//!
//! Five headless [`PhysicsWorld`] scenarios, each wrapped as a `DetScenario` of the determinism
//! golden harness (`regia_test_utils::det_golden`, ADR-8046) and hashed after every step with
//! [`PhysicsWorld::state_digest`] plus the raw bits of every body's pose and velocities:
//!
//! | Scenario | What it exercises |
//! |---|---|
//! | `rapier_stack_50` | 50 boxes in five seeded columns settling on the ground: contacts, friction, sleeping |
//! | `rapier_ramp_slide` | six boxes and six capsules with different frictions sliding down a 20 degree ramp |
//! | `rapier_chain_joints` | a 20-link revolute chain from a fixed anchor, every other joint limited, swinging over a block |
//! | `rapier_kcc_course` | the character controller (`move_character`) up stairs, along a platform, off its edge, up a slope, pushing boxes |
//! | `rapier_ray_car` | the ray-cast vehicle (`vehicle::Vehicle`) over a 180 m bump strip with seeded small steering, then braking |
//!
//! Each runs 1200 steps at 60 Hz. The goldens are per build configuration: `goldens/crossarch/`
//! for builds WITH `physics-cross-platform-determinism` (rapier's `enhanced-determinism`) and
//! `goldens/crossarch_default/` for builds without it, so the default `cargo test` checks the
//! same-platform pin and the feature build checks the cross-platform one (the default build's
//! scenarios opt out of ADR-8231's reference-agreement rule, ADR-12245). A runner that ships the
//! goldens next to a cross-built binary sets `REGIA_DET_GOLDEN_DIR` to the directory that holds
//! both subdirectories.
//!
//! The setup uses no transcendental function: rotations are written as quaternion literals, and
//! the seeded jitter is integer arithmetic, so a difference between targets comes from the
//! simulation, not from the scenario's own setup.
//!
//! Run the cross-platform build: `cargo test -p regia_physics --features
//! physics-cross-platform-determinism --test crossarch_golden -- --nocapture`. Bless (only for an
//! intended change, on `x86_64-linux`): add `REGIA_BLESS=1`.
//!
//! Provenance: the scenes are elementary geometry built here; the harness is Regia's (ADR-8046);
//! xorshift64 (Marsaglia 2003, public); FNV-1a (public domain).

use std::path::PathBuf;

use rapier3d::dynamics::{
    IntegrationParameters, RevoluteJointBuilder, RigidBodyBuilder, RigidBodyHandle as RapierBody,
};
use rapier3d::geometry::ColliderBuilder;
use regia_core::math::{Quat, Vec3};
use regia_physics::convert::{to_rapier_pose, to_rapier_vec3};
use regia_physics::vehicle::{Vehicle, VehicleConfig, VehicleInput};
use regia_physics::{CharacterBody, PhysicsSettings, PhysicsWorld, move_character};
use regia_test_utils::det_golden::{
    self, DetReport, DetRun, DetScenario, GoldenMode, REPORT_PREFIX, StateHasher, TickRate,
};

/// Steps of every scenario.
const STEPS: u32 = 1200;
/// Fixed step (60 Hz).
const DT: f32 = 1.0 / 60.0;
/// The engine's default gravity.
const GRAVITY: Vec3 = Vec3::new(0.0, -9.81, 0.0);

/// Whether this build has rapier's `enhanced-determinism`.
const FEATURE_ON: bool = cfg!(feature = "physics-cross-platform-determinism");
/// Golden subdirectory of builds with the feature.
const FEATURE_DIR: &str = "crossarch";
/// Golden subdirectory of builds without it.
const DEFAULT_DIR: &str = "crossarch_default";
/// Whether this build's goldens are same-platform pins (ADR-12245): without the feature rapier is
/// not bit-identical across architectures (ADR-8511 measures aarch64 apart from x86-64 from step
/// 0-22), so each target is checked against its own recorded hash only. With the feature the
/// goldens are the cross-platform pin and every target must also equal the reference.
const PER_TARGET_PIN: bool = !FEATURE_ON;

/// Name (and golden file stem) of the ray-cast car scenario. The backends steer differently: the
/// `phys_v2` build pre-rotates the wheel axle with the deterministic kernel (ADR-15671) and the
/// rapier backend steers through rapier's own trigonometry, so each keeps its own golden.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
const RAY_CAR: &str = "rapier_ray_car";
/// Name (and golden file stem) of the ray-cast car scenario on the rapier backend.
#[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
const RAY_CAR: &str = "rapier_ray_car_rapier_backend";

/// Name (and golden file stem) of the character-controller course. On `phys_v2` the character
/// controller sweeps the dynamic BVH directly through `CoreQueryIndex` (ADR-15738); the legacy
/// `rapier` backend still runs Rapier's `KinematicCharacterController`, so each keeps its own
/// golden.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
const KCC_COURSE: &str = "rapier_kcc_course";
/// Name (and golden file stem) of the character-controller course on the rapier backend.
#[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
const KCC_COURSE: &str = "rapier_kcc_course_rapier_backend";

/// Prefix of the feature comparison line `the_feature_changes_the_digest_or_not` prints.
const FEATURE_PREFIX: &str = "regia-rapier-feature ";
/// Prefix of the field dump a diverged check prints (the fields at the first diverging step).
const FIELDS_PREFIX: &str = "regia-rapier-fields ";
/// Environment variable naming `<scenario>:<tick>` for `dump_fields_at` (a reference dump).
const FIELDS_AT_ENV: &str = "REGIA_RAPIER_FIELDS_AT";

/// Sine and cosine of 10 degrees (half of the ramp's 20 degree tilt), as literals.
const SIN_10: f32 = 0.173_648_18;
const COS_10: f32 = 0.984_807_7;
/// Sine and cosine of 12.5 degrees (half of the course slope's 25 degree tilt).
const SIN_12_5: f32 = 0.216_439_6;
const COS_12_5: f32 = 0.976_296;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// xorshift64: seeded inputs from integer arithmetic only.
struct XorShift(u64);

impl XorShift {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Uniform in `[lo, hi)`, from the top 24 bits (an exact `f32`).
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = (self.next() >> 40) as f32 / (1u64 << 24) as f32;
        lo + (hi - lo) * unit
    }

    /// One of `0..n`.
    fn pick(&mut self, n: u64) -> u64 {
        (self.next() >> 33) % n
    }
}

/// Steps the rapier world once, the way `step_physics` does with the default settings.
fn step_world(physics: &mut PhysicsWorld) {
    let settings = PhysicsSettings::default();
    let integration = IntegrationParameters {
        dt: DT,
        num_solver_iterations: settings.solver_iterations,
        max_ccd_substeps: settings.ccd_substeps,
        ..Default::default()
    };
    let PhysicsWorld {
        pipeline,
        islands,
        broad_phase,
        narrow_phase,
        bodies,
        colliders,
        impulse_joints,
        multibody_joints,
        soft_bodies,
        ccd_solver,
        ..
    } = physics;
    pipeline.step(
        to_rapier_vec3(GRAVITY),
        &integration,
        islands,
        broad_phase,
        narrow_phase,
        bodies,
        colliders,
        impulse_joints,
        multibody_joints,
        soft_bodies,
        ccd_solver,
        &(),
        &(),
    );
}

/// Inserts a body with one collider.
fn add_body(
    physics: &mut PhysicsWorld,
    body: rapier3d::dynamics::RigidBody,
    collider: ColliderBuilder,
) -> RapierBody {
    let handle = physics.bodies.insert(body);
    let PhysicsWorld {
        bodies, colliders, ..
    } = physics;
    colliders.insert_with_parent(collider.build(), handle, bodies);
    handle
}

/// A fixed box with `half` extents centred at `centre`, rotated by `rotation`.
fn fixed_box(
    physics: &mut PhysicsWorld,
    half: Vec3,
    centre: Vec3,
    rotation: Quat,
    friction: f32,
) -> RapierBody {
    add_body(
        physics,
        RigidBodyBuilder::fixed()
            .pose(to_rapier_pose(centre, rotation))
            .build(),
        ColliderBuilder::cuboid(half.x, half.y, half.z).friction(friction),
    )
}

/// A ground slab whose top face is y = 0.
fn ground(physics: &mut PhysicsWorld, half_xz: f32) {
    fixed_box(
        physics,
        Vec3::new(half_xz, 0.5, half_xz),
        Vec3::new(0.0, -0.5, 0.0),
        Quat::IDENTITY,
        0.8,
    );
}

/// Hashes the world: its `state_digest`, then every body's pose, velocities and sleep flag in
/// rapier handle order, with named fields so a divergence report names the body and the field.
fn hash_world(physics: &PhysicsWorld, h: &mut StateHasher) {
    h.u64("state_digest", physics.state_digest());
    for (handle, body) in physics.bodies.iter() {
        let (index, generation) = handle.into_raw_parts();
        h.item("body", index);
        h.u32("generation", generation);
        let pose = body.position();
        let (t, r) = (pose.translation, pose.rotation);
        let (v, w) = (body.linvel(), body.angvel());
        h.f32("pos_x", t.x);
        h.f32("pos_y", t.y);
        h.f32("pos_z", t.z);
        h.f32("rot_x", r.x);
        h.f32("rot_y", r.y);
        h.f32("rot_z", r.z);
        h.f32("rot_w", r.w);
        h.f32("linvel_x", v.x);
        h.f32("linvel_y", v.y);
        h.f32("linvel_z", v.z);
        h.f32("angvel_x", w.x);
        h.f32("angvel_y", w.y);
        h.f32("angvel_z", w.z);
        h.bool("sleeping", body.is_sleeping());
    }
}

// ---------------------------------------------------------------------------
// rapier_stack_50
// ---------------------------------------------------------------------------

/// 50 boxes (five columns of ten, seeded sub-centimetre offsets) settling on the ground.
struct Stack50 {
    physics: PhysicsWorld,
}

impl Stack50 {
    fn new() -> Self {
        Self {
            physics: PhysicsWorld::default(),
        }
    }
}

impl DetScenario for Stack50 {
    fn name(&self) -> &str {
        "rapier_stack_50"
    }
    fn planted(&self) -> bool {
        PER_TARGET_PIN
    }
    fn default_run(&self) -> DetRun {
        DetRun::new(0x5eed_0050, STEPS, TickRate::DEFAULT)
    }
    fn reset(&mut self, run: &DetRun) {
        let mut rng = XorShift::new(run.seed);
        let mut physics = PhysicsWorld::default();
        ground(&mut physics, 50.0);
        let half = 0.25;
        for column in 0..5u8 {
            for row in 0..10u8 {
                let x = f32::from(column) * 0.75 + rng.range(-0.02, 0.02);
                let z = rng.range(-0.02, 0.02);
                let y = half + f32::from(row) * (2.0 * half + 0.002);
                add_body(
                    &mut physics,
                    RigidBodyBuilder::dynamic()
                        .translation(to_rapier_vec3(Vec3::new(x, y, z)))
                        .build(),
                    ColliderBuilder::cuboid(half, half, half)
                        .friction(0.6)
                        .density(1.0),
                );
            }
        }
        self.physics = physics;
    }
    fn step(&mut self, _tick: u32) {
        step_world(&mut self.physics);
    }
    fn hash_state(&self, h: &mut StateHasher) {
        hash_world(&self.physics, h);
    }
}

// ---------------------------------------------------------------------------
// rapier_ramp_slide
// ---------------------------------------------------------------------------

/// Six boxes and six capsules, each with its own friction, dropped on a 20 degree ramp that
/// runs down towards +x onto the ground and a wall.
struct RampSlide {
    physics: PhysicsWorld,
}

impl RampSlide {
    fn new() -> Self {
        Self {
            physics: PhysicsWorld::default(),
        }
    }
}

impl DetScenario for RampSlide {
    fn name(&self) -> &str {
        "rapier_ramp_slide"
    }
    fn planted(&self) -> bool {
        PER_TARGET_PIN
    }
    fn default_run(&self) -> DetRun {
        DetRun::new(0x5eed_0a11, STEPS, TickRate::DEFAULT)
    }
    fn reset(&mut self, run: &DetRun) {
        let mut rng = XorShift::new(run.seed);
        let mut physics = PhysicsWorld::default();
        ground(&mut physics, 60.0);
        // Rotation of -20 degrees about z: +x points down the ramp.
        let tilt = Quat::from_xyzw(0.0, 0.0, -SIN_10, COS_10);
        fixed_box(
            &mut physics,
            Vec3::new(6.0, 0.1, 3.0),
            Vec3::new(0.0, 3.0, 0.0),
            tilt,
            0.5,
        );
        fixed_box(
            &mut physics,
            Vec3::new(0.2, 1.0, 4.0),
            Vec3::new(14.0, 1.0, 0.0),
            Quat::IDENTITY,
            0.5,
        );
        let frictions = [0.05_f32, 0.15, 0.25, 0.35, 0.5, 0.7];
        for (i, friction) in frictions.into_iter().enumerate() {
            let lane = i as f32 * 0.9 - 2.25;
            let x = -4.5 + rng.range(0.0, 0.5);
            add_body(
                &mut physics,
                RigidBodyBuilder::dynamic()
                    .translation(to_rapier_vec3(Vec3::new(x, 5.6, lane)))
                    .build(),
                ColliderBuilder::cuboid(0.2, 0.15, 0.25)
                    .friction(friction)
                    .density(1.0),
            );
            let x = -2.5 + rng.range(0.0, 0.5);
            add_body(
                &mut physics,
                RigidBodyBuilder::dynamic()
                    .translation(to_rapier_vec3(Vec3::new(x, 5.0, lane + 0.3)))
                    .build(),
                ColliderBuilder::capsule_y(0.2, 0.12)
                    .friction(friction)
                    .density(1.0),
            );
        }
        self.physics = physics;
    }
    fn step(&mut self, _tick: u32) {
        step_world(&mut self.physics);
    }
    fn hash_state(&self, h: &mut StateHasher) {
        hash_world(&self.physics, h);
    }
}

// ---------------------------------------------------------------------------
// rapier_chain_joints
// ---------------------------------------------------------------------------

/// A 20-link chain on revolute joints (axis z) from a fixed anchor, starting horizontal, every
/// odd joint limited to +-1 rad, swinging down against a fixed block.
struct ChainJoints {
    physics: PhysicsWorld,
}

impl ChainJoints {
    fn new() -> Self {
        Self {
            physics: PhysicsWorld::default(),
        }
    }
}

impl DetScenario for ChainJoints {
    fn name(&self) -> &str {
        "rapier_chain_joints"
    }
    fn planted(&self) -> bool {
        PER_TARGET_PIN
    }
    fn default_run(&self) -> DetRun {
        DetRun::new(0x5eed_c4a1, STEPS, TickRate::DEFAULT)
    }
    fn reset(&mut self, run: &DetRun) {
        let mut rng = XorShift::new(run.seed);
        let mut physics = PhysicsWorld::default();
        ground(&mut physics, 40.0);
        let anchor_y = 12.0;
        let anchor = add_body(
            &mut physics,
            RigidBodyBuilder::fixed()
                .translation(to_rapier_vec3(Vec3::new(0.0, anchor_y, 0.0)))
                .build(),
            ColliderBuilder::cuboid(0.1, 0.1, 0.1),
        );
        // A block the chain swings into.
        fixed_box(
            &mut physics,
            Vec3::new(0.5, 2.0, 1.0),
            Vec3::new(4.0, 5.0, 0.0),
            Quat::IDENTITY,
            0.4,
        );
        let half_len = 0.25;
        let mut previous = anchor;
        let mut previous_half = 0.0;
        for i in 0..20u8 {
            let x = half_len + f32::from(i) * 2.0 * half_len;
            let z = rng.range(-0.001, 0.001);
            let link = add_body(
                &mut physics,
                RigidBodyBuilder::dynamic()
                    .translation(to_rapier_vec3(Vec3::new(x, anchor_y, z)))
                    .angular_damping(0.05)
                    .build(),
                ColliderBuilder::cuboid(half_len, 0.06, 0.06)
                    .friction(0.4)
                    .density(2.0),
            );
            let mut joint = RevoluteJointBuilder::new(to_rapier_vec3(Vec3::Z))
                .local_anchor1(to_rapier_vec3(Vec3::new(previous_half, 0.0, 0.0)))
                .local_anchor2(to_rapier_vec3(Vec3::new(-half_len, 0.0, 0.0)))
                .contacts_enabled(false);
            if i % 2 == 1 {
                joint = joint.limits([-1.0, 1.0]);
            }
            physics.impulse_joints.insert(previous, link, joint, true);
            previous = link;
            previous_half = half_len;
        }
        self.physics = physics;
    }
    fn step(&mut self, _tick: u32) {
        step_world(&mut self.physics);
    }
    fn hash_state(&self, h: &mut StateHasher) {
        hash_world(&self.physics, h);
    }
}

// ---------------------------------------------------------------------------
// rapier_kcc_course
// ---------------------------------------------------------------------------

const KCC_RADIUS: f32 = 0.3;
const KCC_HALF_HEIGHT: f32 = 0.6;

/// The rapier character controller (`regia_physics::move_character`) walking a course: up six
/// 15 cm stairs, along a platform, off its edge (a fall and a landing), through three dynamic
/// boxes it pushes, and up a 25 degree slope.
struct KccCourse {
    physics: PhysicsWorld,
    settings: CharacterBody,
    pos: Vec3,
    vertical_speed: f32,
    grounded: bool,
    sliding: bool,
    speed: f32,
}

impl KccCourse {
    fn new() -> Self {
        Self {
            physics: PhysicsWorld::default(),
            settings: CharacterBody::default(),
            pos: Vec3::ZERO,
            vertical_speed: 0.0,
            grounded: false,
            sliding: false,
            speed: 0.0,
        }
    }

    /// The walking direction of a tick: +x up the stairs and along the platform, then +z off
    /// its edge and through the boxes, then -x up the slope.
    fn heading(tick: u32) -> Vec3 {
        match tick {
            0..=419 => Vec3::X,
            420..=799 => Vec3::Z,
            _ => Vec3::NEG_X,
        }
    }
}

impl DetScenario for KccCourse {
    fn name(&self) -> &str {
        KCC_COURSE
    }
    fn planted(&self) -> bool {
        PER_TARGET_PIN
    }
    fn default_run(&self) -> DetRun {
        DetRun::new(0x5eed_0ecc, STEPS, TickRate::DEFAULT)
    }
    fn reset(&mut self, run: &DetRun) {
        let mut rng = XorShift::new(run.seed);
        let mut physics = PhysicsWorld::default();
        ground(&mut physics, 60.0);
        // Six stairs along +x, 15 cm rise, 40 cm run.
        for i in 0..6u8 {
            let height = 0.15 * f32::from(i + 1);
            let x = 2.0 + 0.4 * f32::from(i) + 0.2;
            fixed_box(
                &mut physics,
                Vec3::new(0.2, height * 0.5, 1.5),
                Vec3::new(x, height * 0.5, 0.0),
                Quat::IDENTITY,
                0.8,
            );
        }
        // The platform at the top of the stairs (0.9 m high, x 4.4..8.4, z -1.5..1.5).
        fixed_box(
            &mut physics,
            Vec3::new(2.0, 0.45, 1.5),
            Vec3::new(6.4, 0.45, 0.0),
            Quat::IDENTITY,
            0.8,
        );
        // Three boxes beside the platform, in the path after the fall.
        for i in 0..3u8 {
            let z = 3.0 + 1.2 * f32::from(i);
            add_body(
                &mut physics,
                RigidBodyBuilder::dynamic()
                    .translation(to_rapier_vec3(Vec3::new(6.4 + rng.range(-0.1, 0.1), 0.3, z)))
                    .build(),
                ColliderBuilder::cuboid(0.3, 0.3, 0.3).friction(0.5).density(1.0),
            );
        }
        // A 25 degree slope rising towards -x (rotation about z by -25 degrees).
        let tilt = Quat::from_xyzw(0.0, 0.0, -SIN_12_5, COS_12_5);
        fixed_box(
            &mut physics,
            Vec3::new(4.0, 0.2, 2.0),
            Vec3::new(1.0, 0.5, 9.0),
            tilt,
            0.8,
        );
        // The query structures need one step before the first move.
        step_world(&mut physics);
        self.physics = physics;
        self.settings = CharacterBody::default();
        self.pos = Vec3::new(0.0, KCC_HALF_HEIGHT + KCC_RADIUS + 0.05, 0.0);
        self.vertical_speed = 0.0;
        self.grounded = false;
        self.sliding = false;
        self.speed = 2.5 + rng.range(0.0, 0.25);
    }
    fn step(&mut self, tick: u32) {
        if !self.grounded {
            self.vertical_speed += GRAVITY.y * DT;
        }
        let desired = Self::heading(tick) * (self.speed * DT) + Vec3::new(0.0, self.vertical_speed * DT, 0.0);
        let moved = move_character(
            &mut self.physics,
            &self.settings,
            KCC_RADIUS,
            KCC_HALF_HEIGHT,
            (self.pos, Quat::IDENTITY),
            desired,
            0.8,
            0.25,
            0.2,
            None,
            DT,
            DT,
        );
        self.pos += moved.translation;
        self.grounded = moved.grounded;
        self.sliding = moved.sliding;
        if self.grounded {
            self.vertical_speed = 0.0;
        }
        step_world(&mut self.physics);
    }
    fn hash_state(&self, h: &mut StateHasher) {
        h.f32("char_x", self.pos.x);
        h.f32("char_y", self.pos.y);
        h.f32("char_z", self.pos.z);
        h.f32("char_vy", self.vertical_speed);
        h.bool("char_grounded", self.grounded);
        h.bool("char_sliding", self.sliding);
        hash_world(&self.physics, h);
    }
}

// ---------------------------------------------------------------------------
// rapier_ray_car
// ---------------------------------------------------------------------------

/// The engine's default ray-cast car at a fifth of full throttle over a 180 m strip of 6 cm bumps,
/// with seeded small steering that changes every 90 steps, then braking to a stop.
struct RayCar {
    physics: PhysicsWorld,
    car: Option<Vehicle>,
    steer_plan: Vec<f32>,
}

impl RayCar {
    fn new() -> Self {
        Self {
            physics: PhysicsWorld::default(),
            car: None,
            steer_plan: Vec::new(),
        }
    }
}

impl DetScenario for RayCar {
    fn name(&self) -> &str {
        RAY_CAR
    }
    fn planted(&self) -> bool {
        PER_TARGET_PIN
    }
    fn default_run(&self) -> DetRun {
        DetRun::new(0x5eed_0ca2, STEPS, TickRate::DEFAULT)
    }
    fn reset(&mut self, run: &DetRun) {
        let mut rng = XorShift::new(run.seed);
        let mut physics = PhysicsWorld::default();
        ground(&mut physics, 300.0);
        // Bumps across the path (the car drives towards -z), one every 3 m for 180 m.
        for i in 0..60u8 {
            let z = -6.0 - 3.0 * f32::from(i);
            fixed_box(
                &mut physics,
                Vec3::new(40.0, 0.03, 0.15),
                Vec3::new(0.0, 0.03, z),
                Quat::IDENTITY,
                0.9,
            );
        }
        let config = VehicleConfig::default();
        // Chassis centre at about its settled height (the vehicle tests' rest height).
        let car = Vehicle::spawn(&mut physics, config, Vec3::new(0.0, 0.9, 0.0), Quat::IDENTITY).ok();
        let steers = [-0.03_f32, 0.0, 0.03];
        self.steer_plan = (0..run.ticks.div_ceil(90))
            .map(|_| steers[rng.pick(3) as usize])
            .collect();
        self.physics = physics;
        self.car = car;
    }
    fn step(&mut self, tick: u32) {
        let steer = self.steer_plan.get((tick / 90) as usize).copied().unwrap_or(0.0);
        let input = if tick < 900 {
            VehicleInput {
                throttle: 0.2,
                brake: 0.0,
                steer,
            }
        } else {
            VehicleInput {
                throttle: 0.0,
                brake: 1.0,
                steer: 0.0,
            }
        };
        if let Some(car) = self.car.as_mut() {
            // An error leaves the world unchanged; the hash then shows the car standing still.
            let _ = car.update(&mut self.physics, input, DT);
        }
        step_world(&mut self.physics);
    }
    fn hash_state(&self, h: &mut StateHasher) {
        h.bool("car_spawned", self.car.is_some());
        h.u64("car_digest", self.car.as_ref().map_or(0, Vehicle::state_digest));
        hash_world(&self.physics, h);
    }
}

// ---------------------------------------------------------------------------
// The checks
// ---------------------------------------------------------------------------

/// The five scenarios, freshly constructed.
fn scenarios() -> Vec<Box<dyn DetScenario>> {
    vec![
        Box::new(Stack50::new()),
        Box::new(RampSlide::new()),
        Box::new(ChainJoints::new()),
        Box::new(KccCourse::new()),
        Box::new(RayCar::new()),
    ]
}

fn scenario_named(name: &str) -> Option<Box<dyn DetScenario>> {
    scenarios().into_iter().find(|s| s.name() == name)
}

/// The directory holding both golden subdirectories.
fn golden_root() -> PathBuf {
    match std::env::var_os(det_golden::GOLDEN_DIR_ENV) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("goldens"),
    }
}

/// This build's golden directory and the other configuration's.
fn golden_dirs() -> (PathBuf, PathBuf) {
    let root = golden_root();
    if FEATURE_ON {
        (root.join(FEATURE_DIR), root.join(DEFAULT_DIR))
    } else {
        (root.join(DEFAULT_DIR), root.join(FEATURE_DIR))
    }
}

/// Prints the logged fields of `scenario` after `tick` as one JSON line.
fn print_fields(scenario: &mut dyn DetScenario, tick: u32) {
    let run = scenario.default_run();
    let Ok(fields) = det_golden::fields_at(scenario, &run, tick, None) else {
        return;
    };
    let body: Vec<String> = fields
        .iter()
        .map(|f| format!("[\"{}\",\"{:#x}\"]", f.name, f.bits))
        .collect();
    println!(
        "{FIELDS_PREFIX}{{\"scenario\":\"{}\",\"target\":\"{}\",\"feature\":{},\"tick\":{tick},\"fields\":[{}]}}",
        scenario.name(),
        det_golden::current_target(),
        FEATURE_ON,
        body.join(",")
    );
}

/// Checks one scenario against this build's golden, printing the report line, and the fields at
/// the first diverging step when it diverged.
fn check(name: &str) -> DetReport {
    let Some(mut scenario) = scenario_named(name) else {
        panic!("no scenario {name}");
    };
    let (dir, _) = golden_dirs();
    let report = det_golden::check_golden(scenario.as_mut(), &dir, GoldenMode::from_env());
    println!("{REPORT_PREFIX}{}", report.to_json());
    if let Some(tick) = report.first_diverging_tick {
        print_fields(scenario.as_mut(), tick);
    }
    report
}

fn assert_matches(name: &str) {
    let report = check(name);
    assert!(report.passed(), "{report:?}");
}

#[test]
fn rapier_stack_50_matches_its_golden() {
    assert_matches("rapier_stack_50");
}

#[test]
fn rapier_ramp_slide_matches_its_golden() {
    assert_matches("rapier_ramp_slide");
}

#[test]
fn rapier_chain_joints_matches_its_golden() {
    assert_matches("rapier_chain_joints");
}

#[test]
fn rapier_kcc_course_matches_its_golden() {
    assert_matches(KCC_COURSE);
}

#[test]
fn rapier_ray_car_matches_its_golden() {
    assert_matches(RAY_CAR);
}

/// Records, without asserting, whether this build's bits differ from the other configuration's
/// golden on this target: built without the feature it says what `enhanced-determinism` changes.
#[test]
fn the_feature_changes_the_digest_or_not() {
    let (_, other_dir) = golden_dirs();
    let target = det_golden::current_target();
    for mut scenario in scenarios() {
        let run = scenario.default_run();
        let trace = det_golden::record(scenario.as_mut(), &run);
        let path = det_golden::golden_path(&other_dir, scenario.name());
        let other = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| det_golden::Golden::parse(&text).ok());
        let (same, tick) = match other.as_ref() {
            Some(golden) => {
                let theirs = golden
                    .hash_for(&target)
                    .or_else(|| golden.reference().map(|r| r.1));
                let same = theirs == Some(trace.run_hash());
                let tick = if !same && golden.trace_target.as_deref() == Some(target.as_str()) {
                    det_golden::first_divergence(&golden.tick_hashes, &trace.tick_hashes)
                } else {
                    None
                };
                (Some(same), tick)
            }
            None => (None, None),
        };
        let json_opt = |v: Option<String>| v.unwrap_or_else(|| "null".into());
        println!(
            "{FEATURE_PREFIX}{{\"scenario\":\"{}\",\"target\":\"{target}\",\"feature\":{FEATURE_ON},\"hash\":\"{:016x}\",\"same_bits_as_other_configuration\":{},\"first_diverging_tick\":{}}}",
            scenario.name(),
            trace.run_hash(),
            json_opt(same.map(|s| s.to_string())),
            json_opt(tick.map(|t| t.to_string())),
        );
    }
}

/// Prints the fields of `<scenario>:<tick>` from `REGIA_RAPIER_FIELDS_AT` (the reference side of
/// a cross-target field comparison). Ignored: run it by name.
#[test]
#[ignore = "diagnostic: set REGIA_RAPIER_FIELDS_AT=<scenario>:<tick>"]
fn dump_fields_at() {
    let Ok(spec) = std::env::var(FIELDS_AT_ENV) else {
        return;
    };
    let Some((name, tick)) = spec.split_once(':') else {
        return;
    };
    let (Some(mut scenario), Ok(tick)) = (scenario_named(name), tick.parse::<u32>()) else {
        return;
    };
    print_fields(scenario.as_mut(), tick);
}

/// The setup is stable within one process: two records of every scenario agree (a scenario that
/// read uninitialized or process-dependent state would fail here before any cross-target run).
#[test]
fn every_scenario_repeats_within_a_process() {
    for mut scenario in scenarios() {
        let mut run = scenario.default_run();
        run.ticks = 240;
        let a = det_golden::record(scenario.as_mut(), &run);
        let b = det_golden::record(scenario.as_mut(), &run);
        assert_eq!(a.tick_hashes, b.tick_hashes, "{}", scenario.name());
    }
}

/// Each scene does what its row says, so a stable hash cannot hide a degenerate scene: the stack
/// comes to rest, ramp bodies slide off the ramp, the chain swings down, the character climbs the
/// stairs and moves along the course, and the car spawns, drives and stops.
#[test]
fn every_scenario_moves_as_described() {
    fn record_all(scenario: &mut dyn DetScenario) {
        let run = scenario.default_run();
        scenario.reset(&run);
        for tick in 0..run.ticks {
            scenario.step(tick);
        }
    }
    fn dynamic_positions(physics: &PhysicsWorld) -> Vec<Vec3> {
        physics
            .bodies
            .iter()
            .filter(|(_, b)| b.is_dynamic())
            .map(|(_, b)| {
                let t = b.position().translation;
                Vec3::new(t.x, t.y, t.z)
            })
            .collect()
    }

    let mut stack = Stack50::new();
    record_all(&mut stack);
    let positions = dynamic_positions(&stack.physics);
    assert_eq!(positions.len(), 50);
    let resting = stack
        .physics
        .bodies
        .iter()
        .filter(|(_, b)| b.is_dynamic() && b.linvel().length() < 0.05)
        .count();
    assert!(resting >= 45, "the stack settles: {resting} of 50 at rest");

    let mut ramp = RampSlide::new();
    record_all(&mut ramp);
    let positions = dynamic_positions(&ramp.physics);
    assert_eq!(positions.len(), 12);
    let slid = positions.iter().filter(|p| p.x > 0.0).count();
    assert!(slid >= 3, "bodies slide down the ramp: {slid} of 12 past x = 0");

    let mut chain = ChainJoints::new();
    record_all(&mut chain);
    let positions = dynamic_positions(&chain.physics);
    assert_eq!(positions.len(), 20);
    assert!(
        positions[19].y < 10.0,
        "the chain swings down: tip at {:?}",
        positions[19]
    );

    let mut kcc = KccCourse::new();
    let run = kcc.default_run();
    kcc.reset(&run);
    let mut highest = f32::MIN;
    for tick in 0..run.ticks {
        kcc.step(tick);
        highest = highest.max(kcc.pos.y);
    }
    let rest_y = KCC_HALF_HEIGHT + KCC_RADIUS;
    assert!(
        highest > rest_y + 0.8,
        "the character climbs the stairs: highest {highest}"
    );
    assert!(kcc.pos.z > 3.0, "the character crosses the course: {:?}", kcc.pos);

    let mut car = RayCar::new();
    record_all(&mut car);
    let Some(vehicle) = car.car.as_ref() else {
        panic!("the car spawned");
    };
    let Some(chassis) = car.physics.bodies.get(vehicle.chassis().to_handle()) else {
        panic!("the chassis exists");
    };
    let t = chassis.position().translation;
    assert!(
        t.z < -20.0 && t.z > -186.0 && t.x.abs() < 40.0 && t.y > 0.0,
        "the car drives over the bumps: {t:?}"
    );
    assert!(
        chassis.linvel().length() < 0.5,
        "the car has braked: {:?}",
        chassis.linvel()
    );
}
