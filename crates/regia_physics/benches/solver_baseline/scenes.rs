// SPDX-License-Identifier: MPL-2.0
//! The scenes of the physics v2 baseline bench (ADR-14148), built from Regia geometry in code
//! and stepped headless through the engine's ECS path (`PhysicsPlugin` at a fixed 60 Hz, one
//! fixed step per `App::update`).
//!
//! Every scene returns a [`SceneReport`]: the wall time of each update (ECS sync plus the rapier
//! step), the rapier pipeline time `PhysicsStats::last_step_ms`, and the scene's stability
//! metrics. Inputs are fixed: positions come from grids, the vehicle inputs and kinematic paths
//! are functions of the step number, so two runs of one build step the same simulation.

use std::time::{Duration, Instant};

use rapier3d::dynamics::RigidBodyHandle as RapierBody;
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::convert::{from_rapier_pose, from_rapier_vec3};
use regia_physics::vehicle::{VehicleConfig, VehicleController, VehicleInput, VehiclePlugin, spawn_vehicle};
use regia_physics::{
    Collider, ColliderShape, Joint, JointKind, JointNoContacts, PhysicsPlugin, PhysicsWorld, QueryFilter,
    RigidBody, RigidBodyHandle, ShapeAxis, Velocity, WorldQueries,
};
use regia_scene::Transform;

use crate::metrics::{
    CollapseWatch, JitterWindow, Percentiles, SwingTwistLimits, count_nonfinite, joint_frame_rotation,
    limit_excess, swing_twist_basis,
};

/// The fixed step of every scene: the engine default, 60 Hz.
pub const STEP_HZ: f64 = 60.0;

/// A bench scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scene {
    /// 2,000 unit boxes (20 × 20 × 5) dropped in staggered columns on a ground plate; they
    /// never sleep, so every step solves every contact.
    Boxes2k,
    /// 20,000 unit boxes (50 × 50 × 8) dropped in staggered columns on a ground plate; they
    /// never sleep, so every step solves every contact.
    Boxes20k,
    /// A 20-row pyramid of 210 unit boxes, stepped for 10 simulated minutes.
    Pyramid20,
    /// [`Scene::Pyramid20`] with sleeping off, so the solver holds every contact every step.
    Pyramid20NoSleep,
    /// 100 eleven-body capsule ragdolls dropped in four layers into a pile.
    RagdollPile100,
    /// 20 ragdolls thrown at 50 m/s into a 0.2 m static wall.
    RagdollImpact20,
    /// 40 raycast-suspension cars on one lot, each driving a fixed throttle and steering pattern.
    VehicleLot40,
    /// 900 mixed entities: dynamic boxes, spheres and capsules, kinematic movers on circular
    /// paths, sensors and static buildings, with 64 raycasts a step.
    Mixed900,
    /// 200 spheres of 2 cm at 500 m/s against 0.1 m walls at 0°, 30°, 60° and 75°, CCD on (the
    /// projectile setting).
    Projectiles500Ccd,
    /// [`Scene::Projectiles500Ccd`] with CCD off, the comparison for the CCD flag. rapier 0.36
    /// sweeps fast bodies against fixed colliders without CCD too, so no shot tunnels here
    /// either.
    Projectiles500NoCcd,
}

impl Scene {
    /// Every scene, in report order.
    pub const ALL: [Scene; 10] = [
        Scene::Boxes2k,
        Scene::Boxes20k,
        Scene::Pyramid20,
        Scene::Pyramid20NoSleep,
        Scene::RagdollPile100,
        Scene::RagdollImpact20,
        Scene::VehicleLot40,
        Scene::Mixed900,
        Scene::Projectiles500Ccd,
        Scene::Projectiles500NoCcd,
    ];

    /// The scene's command-line and report name.
    pub fn name(self) -> &'static str {
        match self {
            Scene::Boxes2k => "boxes_2k",
            Scene::Boxes20k => "boxes_20k",
            Scene::Pyramid20 => "pyramid_20",
            Scene::Pyramid20NoSleep => "pyramid_20_nosleep",
            Scene::RagdollPile100 => "ragdoll_pile_100",
            Scene::RagdollImpact20 => "ragdoll_impact_20",
            Scene::VehicleLot40 => "vehicle_lot_40",
            Scene::Mixed900 => "mixed_900",
            Scene::Projectiles500Ccd => "projectiles_500_ccd",
            Scene::Projectiles500NoCcd => "projectiles_500_noccd",
        }
    }

    /// The scene called `name`, if any.
    pub fn from_name(name: &str) -> Option<Scene> {
        Scene::ALL.into_iter().find(|scene| scene.name() == name)
    }

    /// Fixed steps of a full run: 10 simulated seconds for the piles, 10 minutes for the
    /// pyramids (the long-run stability case), 2 s for the projectiles. Every shot lands within
    /// the first 5 steps, so the projectile scenes measure tunneling; their step times are mostly
    /// of shots that have already hit the walls and are not a step-time comparison.
    pub fn default_steps(self) -> u64 {
        match self {
            Scene::Boxes2k | Scene::Boxes20k | Scene::RagdollPile100 => 600,
            Scene::Pyramid20 | Scene::Pyramid20NoSleep => 36_000,
            Scene::RagdollImpact20 => 300,
            Scene::VehicleLot40 | Scene::Mixed900 => 1_200,
            Scene::Projectiles500Ccd | Scene::Projectiles500NoCcd => 120,
        }
    }

    /// Builds the scene and steps it `steps` times.
    pub fn run(self, steps: u64) -> SceneReport {
        let steps = steps.max(1);
        match self {
            Scene::Boxes2k => run_boxes(self, [20, 5, 20], steps),
            Scene::Boxes20k => run_boxes(self, [50, 8, 50], steps),
            Scene::Pyramid20 => run_pyramid(self, true, steps),
            Scene::Pyramid20NoSleep => run_pyramid(self, false, steps),
            Scene::RagdollPile100 => run_ragdoll_pile(self, steps),
            Scene::RagdollImpact20 => run_ragdoll_impact(self, steps),
            Scene::VehicleLot40 => run_vehicle_lot(self, steps),
            Scene::Mixed900 => run_mixed(self, steps),
            Scene::Projectiles500Ccd => run_projectiles(self, true, steps),
            Scene::Projectiles500NoCcd => run_projectiles(self, false, steps),
        }
    }
}

/// What one scene run measured.
#[derive(Debug, Clone)]
pub struct SceneReport {
    /// The scene.
    pub scene: Scene,
    /// Rigid bodies in the physics world after the run (ground and statics included).
    pub bodies: usize,
    /// Impulse joints in the physics world.
    pub joints: usize,
    /// Fixed steps measured.
    pub steps: u64,
    /// Wall time of each `App::update` (one fixed step: ECS sync, rapier step, write-back), ms.
    pub tick_ms: Percentiles,
    /// Rapier pipeline time of each step (`PhysicsStats::last_step_ms`), ms.
    pub rapier_ms: Percentiles,
    /// Scene stability metrics, in report order.
    pub metrics: Vec<(&'static str, f64)>,
}

impl SceneReport {
    /// Whether all reported non-finite-reading and multi-step-update counters are zero.
    /// Missing counters belong to scenes that do not measure that quantity.
    pub fn is_valid(&self) -> bool {
        ["nonfinite", "nonfinite_angles", "multi_step_updates"]
            .iter()
            .all(|key| self.metric(key).is_none_or(|value| value == 0.0))
    }

    /// The metric called `key`, if the scene records it.
    pub fn metric(&self, key: &str) -> Option<f64> {
        self.metrics
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| *value)
    }

    /// The report as one JSON object.
    pub fn to_json(&self) -> String {
        let metrics: Vec<String> = self
            .metrics
            .iter()
            .map(|(key, value)| format!("\"{key}\": {}", json_number(*value)))
            .collect();
        format!(
            "{{\"scene\": \"{}\", \"bodies\": {}, \"joints\": {}, \"steps\": {}, \"tick_ms\": {}, \"rapier_ms\": {}, \"metrics\": {{{}}}}}",
            self.scene.name(),
            self.bodies,
            self.joints,
            self.steps,
            self.tick_ms.to_json(),
            self.rapier_ms.to_json(),
            metrics.join(", ")
        )
    }
}

/// A finite number as JSON; NaN and infinities (no JSON form) as `null`.
pub fn json_number(value: f64) -> String {
    if value.is_finite() {
        format!("{value}")
    } else {
        "null".to_owned()
    }
}

/// The headless app and the per-step timings of one run.
struct Run {
    app: App,
    tick_ms: Vec<f64>,
    rapier_ms: Vec<f64>,
    /// Measured updates that ran more than one fixed step. Their time sample is the update's
    /// time split evenly over its steps, and `PhysicsStats::last_step_ms` is only the last of
    /// them, so a run with any is reported and failed rather than averaged silently.
    multi_step_updates: u64,
    /// Half extent of the ground plate's footprint (infinite without a plate).
    plate_half: f32,
}

impl Run {
    /// A physics app at [`STEP_HZ`], with the vehicle systems when `vehicles` is set.
    fn new(vehicles: bool) -> Self {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / STEP_HZ,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = STEP_HZ;
        app.insert_resource(fixed);
        if vehicles {
            app.add_plugins((PhysicsPlugin, VehiclePlugin));
        } else {
            app.add_plugins(PhysicsPlugin);
        }
        Self {
            app,
            tick_ms: Vec::new(),
            rapier_ms: Vec::new(),
            multi_step_updates: 0,
            plate_half: f32::INFINITY,
        }
    }

    fn physics(&self) -> &PhysicsWorld {
        self.app.world().resource::<PhysicsWorld>()
    }

    fn steps_taken(&self) -> u64 {
        self.physics().stats().steps
    }

    /// Updates until the bodies spawned so far are in the physics world, unmeasured. The time
    /// strategy may run zero fixed steps on the app's first update, so this loops on the step
    /// counter rather than on a fixed update count.
    fn settle_spawn(&mut self) {
        for _ in 0..4 {
            self.app.update();
            if self.steps_taken() > 0 {
                break;
            }
        }
    }

    /// Advances one measured fixed step. An update that ran no fixed step is repeated and not
    /// recorded, so every sample is exactly one step.
    fn step(&mut self) {
        let before = self.steps_taken();
        for _ in 0..4 {
            let start = Instant::now();
            self.app.update();
            let elapsed = start.elapsed();
            let after = self.steps_taken();
            if after > before {
                // A catch-up update running several steps is split over them and counted.
                let ran = after - before;
                if ran > 1 {
                    self.multi_step_updates += 1;
                }
                self.tick_ms.push(elapsed.as_secs_f64() * 1000.0 / ran as f64);
                self.rapier_ms.push(self.physics().stats().last_step_ms);
                return;
            }
        }
    }

    /// The rapier handle of each entity that has a body.
    fn handles(&self, entities: &[Entity]) -> Vec<RapierBody> {
        entities
            .iter()
            .filter_map(|entity| self.app.world().get::<RigidBodyHandle>(*entity))
            .map(RigidBodyHandle::to_handle)
            .collect()
    }

    /// World positions of `handles`, written into `out`.
    fn positions(&self, handles: &[RapierBody], out: &mut Vec<Vec3>) {
        let physics = self.physics();
        out.clear();
        out.extend(handles.iter().filter_map(|handle| {
            physics
                .bodies
                .get(*handle)
                .map(|body| from_rapier_pose(body.position()).0)
        }));
    }

    /// World pose of one body, `None` when it is gone.
    fn pose(&self, handle: RapierBody) -> Option<(Vec3, Quat)> {
        self.physics()
            .bodies
            .get(handle)
            .map(|body| from_rapier_pose(body.position()))
    }

    /// [`count_fell_through`] on this run's plate.
    fn fell_through(&self, positions: &[Vec3]) -> f64 {
        count_fell_through(positions, self.plate_half) as f64
    }

    /// [`count_off_plate`] on this run's plate.
    fn off_plate(&self, positions: &[Vec3]) -> f64 {
        count_off_plate(positions, self.plate_half) as f64
    }

    /// Spawns a static ground plate whose top face is at y = 0.
    fn ground(&mut self, half_extent: f32) -> Entity {
        self.plate_half = half_extent;
        self.app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(half_extent, 0.5, half_extent),
                    },
                    friction: 0.8,
                    ..Collider::default()
                },
            ))
            .id()
    }

    fn spawn_box(&mut self, at: Vec3, half: Vec3, body: RigidBody) -> Entity {
        self.app
            .world_mut()
            .spawn((
                Transform::from_translation(at),
                body,
                Collider {
                    shape: ColliderShape::Box { half_extents: half },
                    friction: 0.6,
                    ..Collider::default()
                },
            ))
            .id()
    }

    /// Finishes the run: summarizes the samples and attaches `metrics`, then the run's
    /// `multi_step_updates` count (0 in a valid run).
    fn report(&self, scene: Scene, mut metrics: Vec<(&'static str, f64)>) -> SceneReport {
        metrics.push(("multi_step_updates", self.multi_step_updates as f64));
        let stats = self.physics().stats();
        SceneReport {
            scene,
            bodies: stats.bodies,
            joints: stats.joints,
            steps: self.tick_ms.len() as u64,
            tick_ms: Percentiles::from_samples(&self.tick_ms),
            rapier_ms: Percentiles::from_samples(&self.rapier_ms),
            metrics,
        }
    }
}

/// Bodies whose center ended below this height over the plate have fallen through the ground.
pub const FELL_THROUGH_Y: f32 = -2.0;

/// Bodies below [`FELL_THROUGH_Y`] inside a ground plate of half extent `plate_half` (centered
/// on the origin, top face at y = 0): they passed through the plate. Non-finite positions are
/// not counted here; see [`count_nonfinite`].
pub fn count_fell_through(positions: &[Vec3], plate_half: f32) -> usize {
    positions
        .iter()
        .filter(|p| p.y < FELL_THROUGH_Y && p.x.abs() < plate_half && p.z.abs() < plate_half)
        .count()
}

/// Bodies outside the footprint of a ground plate of half extent `plate_half`: pushed or
/// rolled off its edge. Non-finite positions are not counted here; see [`count_nonfinite`].
pub fn count_off_plate(positions: &[Vec3], plate_half: f32) -> usize {
    positions
        .iter()
        .filter(|p| p.x.abs() >= plate_half || p.z.abs() >= plate_half)
        .count()
}

/// Steps over which resting jitter is measured at the end of a pile scene (2 s).
const PILE_JITTER_STEPS: u64 = 120;
/// Steps a dropped box pile gets to land before its jitter window may open (3 s; the highest
/// layer of `boxes_20k` falls 11.5 m, about 1.5 s). A run shorter than this plus
/// `PILE_JITTER_STEPS` opens a shorter window, and a run that ends before it measures no
/// jitter at all, rather than reporting the drop as jitter.
pub const PILE_SETTLE_STEPS: u64 = 180;

/// The step a pile scene of `steps` steps opens its jitter window on: the last
/// `PILE_JITTER_STEPS` steps, but never before [`PILE_SETTLE_STEPS`].
pub fn pile_window_from(steps: u64) -> u64 {
    steps.saturating_sub(PILE_JITTER_STEPS).max(PILE_SETTLE_STEPS)
}

/// The jitter metrics of a window: p50, p99 and max per-body worst displacement (mm), NaN (JSON
/// `null`) when the window never opened, and the steps it covered.
fn jitter_metrics(jitter: &JitterWindow) -> [(&'static str, f64); 4] {
    let summary = jitter.summary_mm();
    let pick = |f: fn(&Percentiles) -> f64| summary.as_ref().map_or(f64::NAN, f);
    [
        ("jitter_p50_mm", pick(|p| p.p50)),
        ("jitter_p99_mm", pick(|p| p.p99)),
        ("jitter_max_mm", pick(|p| p.max)),
        ("jitter_steps", jitter.steps() as f64),
    ]
}

fn run_boxes(scene: Scene, [nx, ny, nz]: [usize; 3], steps: u64) -> SceneReport {
    let mut run = Run::new(false);
    let pitch = 1.5;
    let half_x = nx as f32 * pitch * 0.5;
    let half_z = nz as f32 * pitch * 0.5;
    run.ground(half_x.max(half_z) + 20.0);
    let mut entities = Vec::with_capacity(nx * ny * nz);
    // Odd layers sit a quarter box over, so each box lands on the one below with a 0.75 × 0.75 m
    // face overlap and an overhang on two sides, not squarely face to face. Sleeping is off: a
    // sleeping pile costs nothing and has no jitter to measure.
    let body = RigidBody {
        can_sleep: false,
        ..RigidBody::dynamic()
    };
    for y in 0..ny {
        let shift = if y % 2 == 0 { 0.0 } else { 0.25 };
        for z in 0..nz {
            for x in 0..nx {
                let at = Vec3::new(
                    x as f32 * pitch - half_x + shift,
                    1.0 + y as f32 * pitch,
                    z as f32 * pitch - half_z + shift,
                );
                entities.push(run.spawn_box(at, Vec3::splat(0.5), body.clone()));
            }
        }
    }
    run.settle_spawn();
    let handles = run.handles(&entities);
    let mut positions = Vec::new();
    let mut jitter = JitterWindow::default();
    let window_from = pile_window_from(steps);
    for step in 0..steps {
        run.step();
        if step >= window_from {
            run.positions(&handles, &mut positions);
            if jitter.is_open() {
                jitter.record(&positions);
            } else {
                jitter = JitterWindow::open(&positions);
            }
        }
    }
    run.positions(&handles, &mut positions);
    let stats = run.physics().stats();
    let mut metrics = vec![
        ("tracked", handles.len() as f64),
        ("awake_end", stats.awake_dynamic as f64),
        ("contact_pairs_end", stats.contact_pairs as f64),
    ];
    metrics.extend(jitter_metrics(&jitter));
    metrics.extend([
        ("fell_through", run.fell_through(&positions)),
        ("off_plate", run.off_plate(&positions)),
        (
            "nonfinite",
            count_nonfinite(&positions).max(jitter.nonfinite()) as f64,
        ),
    ]);
    run.report(scene, metrics)
}

/// Rows of the pyramid; row `k` holds `PYRAMID_ROWS - k` boxes.
pub const PYRAMID_ROWS: usize = 20;
/// Distance any pyramid box must move from its start for the stack to count as collapsed.
pub const COLLAPSE_THRESHOLD_M: f32 = 0.25;
/// Steps over which the pyramid's resting jitter is measured at the end of the run (10 s).
const PYRAMID_JITTER_STEPS: u64 = 600;

fn run_pyramid(scene: Scene, can_sleep: bool, steps: u64) -> SceneReport {
    let mut run = Run::new(false);
    run.ground(40.0);
    // Unit boxes, 1 cm apart side to side, each row resting on the one below and offset half
    // a box.
    let pitch = 1.01;
    let mut entities = Vec::new();
    for row in 0..PYRAMID_ROWS {
        let count = PYRAMID_ROWS - row;
        for i in 0..count {
            let x = (row as f32 * 0.5 + i as f32) * pitch - (PYRAMID_ROWS as f32 - 1.0) * 0.5 * pitch;
            let at = Vec3::new(x, 0.5 + row as f32, 0.0);
            let body = RigidBody {
                can_sleep,
                ..RigidBody::dynamic()
            };
            entities.push(run.spawn_box(at, Vec3::splat(0.5), body));
        }
    }
    run.settle_spawn();
    let handles = run.handles(&entities);
    let mut positions = Vec::new();
    run.positions(&handles, &mut positions);
    let mut collapse = CollapseWatch::new(&positions, COLLAPSE_THRESHOLD_M);
    let mut jitter = JitterWindow::default();
    let window_from = steps.saturating_sub(PYRAMID_JITTER_STEPS);
    let start = positions.clone();
    for step in 0..steps {
        run.step();
        run.positions(&handles, &mut positions);
        collapse.record(step, &positions);
        if step >= window_from {
            if jitter.is_open() {
                jitter.record(&positions);
            } else {
                jitter = JitterWindow::open(&positions);
            }
        }
    }
    let drift_mm = start
        .iter()
        .zip(&positions)
        .map(|(a, b)| f64::from(a.distance(*b)) * 1000.0)
        .fold(0.0, f64::max);
    let stats = run.physics().stats();
    let mut metrics = vec![
        ("tracked", handles.len() as f64),
        // -1: the stack stood for the whole run.
        (
            "collapse_step",
            collapse.collapsed_at().map_or(-1.0, |s| s as f64),
        ),
        ("drift_max_mm", drift_mm),
    ];
    metrics.extend(jitter_metrics(&jitter));
    metrics.extend([
        ("awake_end", stats.awake_dynamic as f64),
        (
            "nonfinite",
            count_nonfinite(&positions).max(jitter.nonfinite()) as f64,
        ),
    ]);
    run.report(scene, metrics)
}

/// One capsule segment of the bench ragdoll, in the ragdoll's own frame (standing, facing −Z,
/// feet at y = 0).
struct Segment {
    center: Vec3,
    radius: f32,
    half_height: f32,
    /// Segment mass, kg, from published segment mass fractions of a 75 kg body.
    mass: f32,
}

/// The eleven segments: hips, chest, head, left upper/lower arm, right upper/lower arm, left
/// thigh/shank, right thigh/shank.
const SEGMENTS: [Segment; 11] = [
    seg(0.0, 1.0, 0.13, 0.05, 10.65),
    seg(0.0, 1.38, 0.15, 0.12, 26.6),
    seg(0.0, 1.78, 0.11, 0.02, 6.1),
    seg(-0.25, 1.38, 0.05, 0.10, 2.1),
    seg(-0.25, 1.08, 0.045, 0.10, 1.65),
    seg(0.25, 1.38, 0.05, 0.10, 2.1),
    seg(0.25, 1.08, 0.045, 0.10, 1.65),
    seg(-0.1, 0.65, 0.07, 0.13, 7.5),
    seg(-0.1, 0.25, 0.055, 0.14, 4.6),
    seg(0.1, 0.65, 0.07, 0.13, 7.5),
    seg(0.1, 0.25, 0.055, 0.14, 4.6),
];

const fn seg(x: f32, y: f32, radius: f32, half_height: f32, mass: f32) -> Segment {
    Segment {
        center: Vec3::new(x, y, 0.0),
        radius,
        half_height,
        mass,
    }
}

/// One swing-twist joint of the bench ragdoll: the child segment carries it.
struct Link {
    child: usize,
    parent: usize,
    /// Joint position in the ragdoll's frame.
    at: Vec3,
    /// Twist axis: along the child bone, away from the joint.
    bone: Vec3,
    /// Bends toward −Z (forward) when false, +Z (knees) when true.
    flex_back: bool,
    limits: SwingTwistLimits,
}

const fn limits(bend: (f32, f32), side: (f32, f32), twist: (f32, f32)) -> SwingTwistLimits {
    SwingTwistLimits { twist, bend, side }
}

const SPINE: SwingTwistLimits = limits((-0.35, 0.7), (-0.35, 0.35), (-0.5, 0.5));
const HEAD: SwingTwistLimits = limits((-0.6, 0.8), (-0.6, 0.6), (-1.0, 1.0));
const UPPER_ARM: SwingTwistLimits = limits((-0.8, 1.6), (-1.5, 1.5), (-1.0, 1.0));
const LOWER_ARM: SwingTwistLimits = limits((0.0, 2.4), (-0.35, 0.35), (-1.2, 1.2));
const UPPER_LEG: SwingTwistLimits = limits((-0.4, 1.8), (-0.7, 0.7), (-0.6, 0.6));
const LOWER_LEG: SwingTwistLimits = limits((0.0, 2.3), (-0.15, 0.15), (-0.3, 0.3));

const fn link(
    child: usize,
    parent: usize,
    at: (f32, f32),
    up: bool,
    flex_back: bool,
    limits: SwingTwistLimits,
) -> Link {
    Link {
        child,
        parent,
        at: Vec3::new(at.0, at.1, 0.0),
        bone: if up { Vec3::Y } else { Vec3::NEG_Y },
        flex_back,
        limits,
    }
}

/// The ten joints of the bench ragdoll.
const LINKS: [Link; 10] = [
    link(1, 0, (0.0, 1.15), true, false, SPINE),
    link(2, 1, (0.0, 1.63), true, false, HEAD),
    link(3, 1, (-0.25, 1.55), false, false, UPPER_ARM),
    link(4, 3, (-0.25, 1.23), false, false, LOWER_ARM),
    link(5, 1, (0.25, 1.55), false, false, UPPER_ARM),
    link(6, 5, (0.25, 1.23), false, false, LOWER_ARM),
    link(7, 0, (-0.1, 0.9), false, false, UPPER_LEG),
    link(8, 7, (-0.1, 0.45), false, true, LOWER_LEG),
    link(9, 0, (0.1, 0.9), false, false, UPPER_LEG),
    link(10, 9, (0.1, 0.45), false, true, LOWER_LEG),
];

/// A spawned ragdoll's joints, for the limit-error measure.
/// One measured ragdoll joint: the two bodies, the joint frame and limits, and the anchor on
/// each body in that body's frame.
#[derive(Clone, Copy)]
struct RagdollJoint<B> {
    child: B,
    parent: B,
    basis: Quat,
    limits: SwingTwistLimits,
    anchor: Vec3,
    connected_anchor: Vec3,
}

struct RagdollJoints {
    joints: Vec<RagdollJoint<Entity>>,
    segments: Vec<Entity>,
}

/// Spawns one ragdoll with its feet origin at `origin`, the whole body turned by `rotation`
/// (every segment shares it, so each joint's rest rotation is the identity) and every segment
/// moving at `velocity`.
fn spawn_ragdoll(run: &mut Run, origin: Vec3, rotation: Quat, velocity: Vec3, out: &mut RagdollJoints) {
    let world = run.app.world_mut();
    let base = out.segments.len();
    for segment in &SEGMENTS {
        let volume = std::f32::consts::PI
            * segment.radius
            * segment.radius
            * (2.0 * segment.half_height + 4.0 / 3.0 * segment.radius);
        let entity = world
            .spawn((
                Transform {
                    translation: origin + rotation * segment.center,
                    rotation,
                    scale: Vec3::ONE,
                },
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Capsule {
                        half_height: segment.half_height,
                        radius: segment.radius,
                        axis: ShapeAxis::Y,
                    },
                    density: segment.mass / volume,
                    friction: 0.7,
                    ..Collider::default()
                },
                Velocity {
                    linear: velocity,
                    angular: Vec3::ZERO,
                },
            ))
            .id();
        out.segments.push(entity);
    }
    for link in &LINKS {
        let child = out.segments[base + link.child];
        let parent = out.segments[base + link.parent];
        let flex = if link.flex_back { Vec3::Z } else { Vec3::NEG_Z };
        let bend_axis = link.bone.cross(flex);
        let basis = swing_twist_basis(link.bone, bend_axis);
        let anchor = link.at - SEGMENTS[link.child].center;
        let connected_anchor = link.at - SEGMENTS[link.parent].center;
        world.entity_mut(child).insert((
            Joint {
                kind: JointKind::SwingTwist {
                    twist_axis: link.bone,
                    bend_axis,
                    bend: link.limits.bend,
                    side: link.limits.side,
                    twist: link.limits.twist,
                    rest: Some(Quat::IDENTITY),
                },
                connected: parent,
                anchor,
                connected_anchor,
                break_force: 0.0,
            },
            JointNoContacts,
        ));
        out.joints.push(RagdollJoint {
            child,
            parent,
            basis,
            limits: link.limits,
            anchor,
            connected_anchor,
        });
    }
}

/// Steps at the end of a ragdoll run whose joint error is also summarized on its own (1 s):
/// the whole-run pool mixes the transient of the fall or impact with the state the joints
/// settle into, and this window is the settled state.
pub const JOINT_END_STEPS: u64 = 60;
/// Anchor gap past which a joint counts as come apart at the end of a run (5 cm, more than the
/// radius of most bench segments).
pub const JOINT_APART_MM: f64 = 50.0;

/// Joint error samples of a ragdoll run: limit excess (degrees) and anchor gap (mm) of every
/// joint on every measured step, the same pooled over the last [`JOINT_END_STEPS`] steps, and
/// the gaps of the last step.
#[derive(Default)]
pub struct JointError {
    excess_deg: Vec<f64>,
    gap_mm: Vec<f64>,
    end_excess_deg: Vec<f64>,
    end_gap_mm: Vec<f64>,
    last_gap_mm: Vec<f64>,
    /// Readings whose limit excess was not finite.
    nonfinite_angles: usize,
}

impl JointError {
    /// Records one joint reading after step `step` of `steps`: its limit excess in degrees and
    /// its anchor gap in millimeters. A non-finite excess (a joint rotation or limit range that
    /// is not finite) is counted by [`JointError::nonfinite_angles`] and left out of the excess
    /// summaries, which skip non-finite samples: unread, it would show as a joint inside its
    /// limits. The gap is recorded either way.
    pub fn push(&mut self, excess_deg: f64, gap_mm: f64, step: u64, steps: u64) {
        let in_end_window = step + JOINT_END_STEPS >= steps;
        let last = step + 1 == steps;
        if excess_deg.is_finite() {
            self.excess_deg.push(excess_deg);
            if in_end_window {
                self.end_excess_deg.push(excess_deg);
            }
        } else {
            self.nonfinite_angles += 1;
        }
        self.gap_mm.push(gap_mm);
        if in_end_window {
            self.end_gap_mm.push(gap_mm);
        }
        if last {
            self.last_gap_mm.push(gap_mm);
        }
    }

    /// Readings whose limit excess was not finite. A joint can have a non-finite rotation while
    /// its position is still finite, which the position count does not see.
    pub fn nonfinite_angles(&self) -> usize {
        self.nonfinite_angles
    }

    /// Records every joint's limit excess and the distance between its two anchors in world
    /// space after step `step` of `steps`. A joint whose body is gone is skipped.
    fn record(&mut self, run: &Run, joints: &[RagdollJoint<RapierBody>], step: u64, steps: u64) {
        for joint in joints {
            let (Some((child_at, child_rot)), Some((parent_at, parent_rot))) =
                (run.pose(joint.child), run.pose(joint.parent))
            else {
                continue;
            };
            let d = joint_frame_rotation(child_rot, parent_rot, Quat::IDENTITY, joint.basis);
            let excess = f64::from(limit_excess(d, &joint.limits)).to_degrees();
            let gap = f64::from(
                (child_at + child_rot * joint.anchor)
                    .distance(parent_at + parent_rot * joint.connected_anchor),
            ) * 1000.0;
            self.push(excess, gap, step, steps);
        }
    }

    /// The joint metrics: whole run, end window, joints apart on the last step, and the
    /// non-finite excess readings.
    pub fn metrics(&self) -> Vec<(&'static str, f64)> {
        let error = Percentiles::from_samples(&self.excess_deg);
        let gap = Percentiles::from_samples(&self.gap_mm);
        let end_error = Percentiles::from_samples(&self.end_excess_deg);
        let end_gap = Percentiles::from_samples(&self.end_gap_mm);
        // A NaN gap (a blown-up segment) counts as apart.
        let apart = self
            .last_gap_mm
            .iter()
            .filter(|gap| gap.is_nan() || **gap > JOINT_APART_MM)
            .count();
        vec![
            ("limit_err_p50_deg", error.p50),
            ("limit_err_p99_deg", error.p99),
            ("limit_err_max_deg", error.max),
            ("anchor_gap_p50_mm", gap.p50),
            ("anchor_gap_p99_mm", gap.p99),
            ("anchor_gap_max_mm", gap.max),
            ("end_limit_err_p99_deg", end_error.p99),
            ("end_limit_err_max_deg", end_error.max),
            ("end_anchor_gap_p99_mm", end_gap.p99),
            ("end_anchor_gap_max_mm", end_gap.max),
            ("joints_apart_end", apart as f64),
            ("nonfinite_angles", self.nonfinite_angles as f64),
        ]
    }
}

fn joint_handles(run: &Run, ragdolls: &RagdollJoints) -> Vec<RagdollJoint<RapierBody>> {
    ragdolls
        .joints
        .iter()
        .filter_map(|joint| {
            let world = run.app.world();
            Some(RagdollJoint {
                child: world.get::<RigidBodyHandle>(joint.child)?.to_handle(),
                parent: world.get::<RigidBodyHandle>(joint.parent)?.to_handle(),
                basis: joint.basis,
                limits: joint.limits,
                anchor: joint.anchor,
                connected_anchor: joint.connected_anchor,
            })
        })
        .collect()
}

fn run_ragdoll_pile(scene: Scene, steps: u64) -> SceneReport {
    let mut run = Run::new(false);
    run.ground(30.0);
    let mut ragdolls = RagdollJoints {
        joints: Vec::new(),
        segments: Vec::new(),
    };
    // 5 × 5 columns 0.8 m apart (a ragdoll is 0.6 m wide, so none overlap at any yaw), four
    // layers 2.2 m apart (it is 1.9 m tall). Odd layers sit half a column over and every ragdoll
    // is turned by its index, so each layer lands across the one below.
    let mut index = 0u32;
    for layer in 0..4 {
        let shift = if layer % 2 == 0 { 0.0 } else { 0.4 };
        for row in 0..5 {
            for col in 0..5 {
                let origin = Vec3::new(
                    (col as f32 - 2.0) * 0.8 + shift,
                    0.3 + layer as f32 * 2.2,
                    (row as f32 - 2.0) * 0.8 + shift,
                );
                let rotation = Quat::from_rotation_y(index as f32 * 0.7);
                spawn_ragdoll(&mut run, origin, rotation, Vec3::ZERO, &mut ragdolls);
                index += 1;
            }
        }
    }
    run.settle_spawn();
    let joints = joint_handles(&run, &ragdolls);
    let segments = run.handles(&ragdolls.segments);
    let mut error = JointError::default();
    for step in 0..steps {
        run.step();
        error.record(&run, &joints, step, steps);
    }
    let mut positions = Vec::new();
    run.positions(&segments, &mut positions);
    let stats = run.physics().stats();
    let mut metrics = vec![
        ("segments", segments.len() as f64),
        ("joints_measured", joints.len() as f64),
    ];
    metrics.extend(error.metrics());
    metrics.extend([
        ("awake_end", stats.awake_dynamic as f64),
        ("fell_through", run.fell_through(&positions)),
        ("off_plate", run.off_plate(&positions)),
        // Positions and joint angles together: the bench fails the run on this count.
        (
            "nonfinite",
            count_nonfinite(&positions).max(error.nonfinite_angles()) as f64,
        ),
    ]);
    run.report(scene, metrics)
}

/// Half thickness of the impact wall; its front face is at z = +0.1, its back face at z = -0.1.
pub const IMPACT_WALL_HALF: f32 = 0.1;
/// Speed the impact ragdolls are thrown at the wall, m/s.
pub const IMPACT_SPEED: f32 = 50.0;
/// A segment whose center came this close to the wall's front face (more than the largest
/// segment radius, 0.15 m) reached the wall.
pub const IMPACT_REACH_M: f32 = 0.2;

fn run_ragdoll_impact(scene: Scene, steps: u64) -> SceneReport {
    let mut run = Run::new(false);
    run.ground(40.0);
    // The wall's front face is at z = +0.1, its back face at z = -0.1.
    run.spawn_box(
        Vec3::new(0.0, 5.0, 0.0),
        Vec3::new(10.0, 5.0, IMPACT_WALL_HALF),
        RigidBody::static_body(),
    );
    let mut ragdolls = RagdollJoints {
        joints: Vec::new(),
        segments: Vec::new(),
    };
    for row in 0..4 {
        for col in 0..5 {
            let origin = Vec3::new((col as f32 - 2.0) * 1.5, 0.5 + row as f32 * 2.2, 5.0);
            spawn_ragdoll(
                &mut run,
                origin,
                Quat::IDENTITY,
                Vec3::new(0.0, 0.0, -IMPACT_SPEED),
                &mut ragdolls,
            );
        }
    }
    run.settle_spawn();
    let joints = joint_handles(&run, &ragdolls);
    let segments = run.handles(&ragdolls.segments);
    // Speed toward the wall before the first measured step: what the solver was given, so a
    // count of 0 through the wall is about 50 m/s segments, not segments that never moved.
    let physics = run.physics();
    let (approach_min, approach_max) = segments
        .iter()
        .filter_map(|handle| physics.bodies.get(*handle))
        .map(|body| f64::from(-from_rapier_vec3(body.linvel()).z))
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    let mut error = JointError::default();
    let mut positions = Vec::new();
    // Nearest each segment's center came to the wall's plane over the run.
    let mut nearest_z = vec![f32::INFINITY; segments.len()];
    for step in 0..steps {
        run.step();
        error.record(&run, &joints, step, steps);
        run.positions(&segments, &mut positions);
        for (nearest, p) in nearest_z.iter_mut().zip(&positions) {
            *nearest = nearest.min(p.z);
        }
    }
    let through = positions.iter().filter(|p| p.z < -IMPACT_WALL_HALF).count();
    let reached = nearest_z
        .iter()
        .filter(|z| **z <= IMPACT_WALL_HALF + IMPACT_REACH_M)
        .count();
    let mut metrics = vec![
        ("segments", segments.len() as f64),
        ("joints_measured", joints.len() as f64),
        ("approach_min_mps", approach_min),
        ("approach_max_mps", approach_max),
        ("segments_reached_wall", reached as f64),
        ("segments_through_wall", through as f64),
    ];
    metrics.extend(error.metrics());
    // Positions and joint angles together: the bench fails the run on this count.
    metrics.push((
        "nonfinite",
        count_nonfinite(&positions).max(error.nonfinite_angles()) as f64,
    ));
    run.report(scene, metrics)
}

/// Cars on the lot: 8 across, 5 deep.
pub const LOT_CARS: usize = 40;

/// The fixed driving input of car `index` at `step`: throttle between 0.5 and 0.9 by index, and
/// a slow steering sweep with a per-car phase.
pub fn lot_input(index: usize, step: u64) -> VehicleInput {
    let t = step as f32 / STEP_HZ as f32;
    VehicleInput {
        throttle: 0.5 + 0.1 * (index % 5) as f32,
        brake: 0.0,
        steer: 0.5 * (0.5 * t + index as f32).sin(),
    }
}

fn run_vehicle_lot(scene: Scene, steps: u64) -> SceneReport {
    let mut run = Run::new(true);
    run.ground(200.0);
    run.settle_spawn();
    let mut cars = Vec::with_capacity(LOT_CARS);
    let mut spawn_errors = 0usize;
    for index in 0..LOT_CARS {
        let (col, row) = (index % 8, index / 8);
        let at = Vec3::new((col as f32 - 3.5) * 8.0, 0.9, (row as f32 - 2.0) * 14.0);
        match spawn_vehicle(run.app.world_mut(), VehicleConfig::default(), at, Quat::IDENTITY) {
            Ok(entity) => cars.push(entity),
            Err(_) => spawn_errors += 1,
        }
    }
    let mut error_steps = 0u64;
    for step in 0..steps {
        for (index, car) in cars.iter().enumerate() {
            if let Some(mut input) = run.app.world_mut().get_mut::<VehicleInput>(*car) {
                *input = lot_input(index, step);
            }
        }
        run.step();
        error_steps += cars
            .iter()
            .filter(|car| {
                run.app
                    .world()
                    .get::<VehicleController>(**car)
                    .is_some_and(|controller| controller.last_error.is_some())
            })
            .count() as u64;
    }
    let physics = run.physics();
    let (mut flipped, mut speed_sum, mut states) = (0usize, 0.0f64, 0usize);
    let mut car_positions = Vec::with_capacity(cars.len());
    for car in &cars {
        let Some(controller) = run.app.world().get::<VehicleController>(*car) else {
            continue;
        };
        let Ok(state) = controller.vehicle.state(physics) else {
            continue;
        };
        states += 1;
        if (state.rotation * Vec3::Y).y < 0.5 {
            flipped += 1;
        }
        car_positions.push(state.translation);
        speed_sum += f64::from(state.speed);
    }
    run.report(
        scene,
        vec![
            ("cars", cars.len() as f64),
            ("spawn_errors", spawn_errors as f64),
            ("error_car_steps", error_steps as f64),
            ("flipped", flipped as f64),
            ("fell_through", run.fell_through(&car_positions)),
            ("off_plate", run.off_plate(&car_positions)),
            ("nonfinite", count_nonfinite(&car_positions) as f64),
            (
                "mean_speed_mps",
                if states > 0 {
                    speed_sum / states as f64
                } else {
                    0.0
                },
            ),
        ],
    )
}

/// The mixed scene's entity counts: dynamic boxes, spheres, capsules, kinematic movers,
/// sensors and static buildings (900 together; the ground is extra).
pub const MIXED_COUNTS: [usize; 6] = [250, 150, 100, 150, 150, 100];
/// Raycasts per step in the mixed scene.
pub const MIXED_RAYS: usize = 64;

/// Where kinematic mover `index` is at `step`: a circle of 3 to 8 m radius around its grid
/// center, at 1 rad/s with a per-mover phase.
pub fn mover_position(index: usize, step: u64) -> Vec3 {
    let center = Vec3::new(
        ((index % 15) as f32 - 7.0) * 6.0,
        1.0,
        ((index / 15) as f32 - 4.5) * 6.0,
    );
    let radius = 3.0 + (index % 6) as f32;
    let angle = step as f32 / STEP_HZ as f32 + index as f32 * 0.37;
    center + Vec3::new(radius * angle.cos(), 0.0, radius * angle.sin())
}

fn run_mixed(scene: Scene, steps: u64) -> SceneReport {
    let mut run = Run::new(false);
    run.ground(70.0);
    let [boxes, spheres, capsules, movers, sensors, buildings] = MIXED_COUNTS;
    let mut dynamic = Vec::new();
    let world = run.app.world_mut();
    for i in 0..boxes + spheres + capsules {
        let at = Vec3::new(
            ((i % 25) as f32 - 12.0) * 3.0,
            10.0 + (i / 250) as f32 * 3.0,
            (((i / 25) % 10) as f32 - 4.5) * 6.0 + 1.5,
        );
        let shape = if i < boxes {
            ColliderShape::Box {
                half_extents: Vec3::new(0.4, 0.3, 0.5),
            }
        } else if i < boxes + spheres {
            ColliderShape::Sphere { radius: 0.4 }
        } else {
            ColliderShape::Capsule {
                half_height: 0.4,
                radius: 0.3,
                axis: ShapeAxis::Y,
            }
        };
        dynamic.push(
            world
                .spawn((
                    Transform::from_translation(at),
                    RigidBody::dynamic(),
                    Collider {
                        shape,
                        friction: 0.6,
                        ..Collider::default()
                    },
                ))
                .id(),
        );
    }
    let mut mover_entities = Vec::with_capacity(movers);
    for i in 0..movers {
        mover_entities.push(
            world
                .spawn((
                    Transform::from_translation(mover_position(i, 0)),
                    RigidBody::kinematic(),
                    Collider {
                        shape: ColliderShape::Capsule {
                            half_height: 0.5,
                            radius: 0.4,
                            axis: ShapeAxis::Y,
                        },
                        ..Collider::default()
                    },
                ))
                .id(),
        );
    }
    for i in 0..sensors {
        world.spawn((
            Transform::from_translation(Vec3::new(
                ((i % 15) as f32 - 7.0) * 6.0 + 3.0,
                1.0,
                ((i / 15) as f32 - 4.5) * 6.0 + 3.0,
            )),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::splat(1.0),
                },
                sensor: true,
                ..Collider::default()
            },
        ));
    }
    for i in 0..buildings {
        world.spawn((
            Transform::from_translation(Vec3::new(
                ((i % 10) as f32 - 4.5) * 12.0,
                3.0,
                ((i / 10) as f32 - 4.5) * 12.0 + 6.0,
            )),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(1.5, 3.0, 1.5),
                },
                ..Collider::default()
            },
        ));
    }
    run.settle_spawn();
    let handles = run.handles(&dynamic);
    let mut query_ms = Vec::with_capacity(steps as usize);
    let mut hits = 0u64;
    for step in 0..steps {
        let world = run.app.world_mut();
        for (index, entity) in mover_entities.iter().enumerate() {
            if let Some(mut transform) = world.get_mut::<Transform>(*entity) {
                transform.translation = mover_position(index, step + 1);
            }
        }
        run.step();
        let physics = run.physics();
        let queries = WorldQueries {
            world: physics,
            layers: None,
        };
        let start = Instant::now();
        for ray in 0..MIXED_RAYS {
            let x = ((ray % 8) as f32 - 3.5) * 10.0 + (step % 10) as f32;
            let z = ((ray / 8) as f32 - 3.5) * 10.0;
            if queries
                .raycast(Vec3::new(x, 30.0, z), Vec3::NEG_Y, 60.0, QueryFilter::new())
                .is_some()
            {
                hits += 1;
            }
        }
        query_ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let mut positions = Vec::new();
    run.positions(&handles, &mut positions);
    let stats = run.physics().stats();
    let query = Percentiles::from_samples(&query_ms);
    run.report(
        scene,
        vec![
            ("dynamic", handles.len() as f64),
            ("kinematic", stats.kinematic as f64),
            ("sensors", stats.sensors as f64),
            ("awake_end", stats.awake_dynamic as f64),
            ("rays_per_step", MIXED_RAYS as f64),
            ("ray_hits", hits as f64),
            ("rays_p50_ms", query.p50),
            ("rays_p99_ms", query.p99),
            ("fell_through", run.fell_through(&positions)),
            ("off_plate", run.off_plate(&positions)),
            ("nonfinite", count_nonfinite(&positions) as f64),
        ],
    )
}

/// Projectiles fired per run.
pub const PROJECTILES: usize = 200;
/// Projectile speed, m/s.
pub const PROJECTILE_SPEED: f32 = 500.0;
/// Projectile radius, m.
pub const PROJECTILE_RADIUS: f32 = 0.02;
/// Half thickness of each target wall, m (0.1 m walls).
pub const WALL_HALF_THICKNESS: f32 = 0.05;
/// Angles of incidence from the wall normal, degrees; projectile `i` uses `i % 4`.
pub const PROJECTILE_ANGLES_DEG: [f32; 4] = [0.0, 30.0, 60.0, 75.0];

/// Shots wholly behind their wall (center past the back face by more than the shot radius),
/// counted per angle of incidence: entry `k` counts shots `i` with `i % 4 == k`. `positions[i]`
/// is shot `i`'s end position; every wall's center plane is z = 0.
pub fn count_tunneled(positions: &[Vec3]) -> [usize; 4] {
    let mut tunneled = [0usize; 4];
    for (i, p) in positions.iter().enumerate() {
        if p.z < -WALL_HALF_THICKNESS - PROJECTILE_RADIUS {
            tunneled[i % 4] += 1;
        }
    }
    tunneled
}

/// Shots whose final z lies between the wall's back face (less the shot radius) and 1 m in
/// front of its front face. This ignores x and y: it counts a z band, not contact with a wall.
/// A shot that never flew is 10 m out and is not counted.
pub fn count_at_wall(positions: &[Vec3]) -> usize {
    positions
        .iter()
        .filter(|p| p.z >= -WALL_HALF_THICKNESS - PROJECTILE_RADIUS && p.z <= WALL_HALF_THICKNESS + 1.0)
        .count()
}

fn run_projectiles(scene: Scene, ccd: bool, steps: u64) -> SceneReport {
    let mut run = Run::new(false);
    let mut shots = Vec::with_capacity(PROJECTILES);
    let mut starts = Vec::with_capacity(PROJECTILES);
    let world = run.app.world_mut();
    for i in 0..PROJECTILES {
        // Each shot has its own lane, 3 m apart in height, and its own wall at z = 0; it starts
        // 10 m out along the wall normal, offset sideways so it meets the wall's middle.
        let lane_y = i as f32 * 3.0;
        let angle = PROJECTILE_ANGLES_DEG[i % 4].to_radians();
        let direction = Vec3::new(angle.sin(), 0.0, -angle.cos());
        let start_z = 10.0;
        let travel = start_z / angle.cos();
        let start = Vec3::new(-direction.x * travel, lane_y, start_z);
        starts.push(start);
        world.spawn((
            Transform::from_translation(Vec3::new(0.0, lane_y, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(60.0, 1.0, WALL_HALF_THICKNESS),
                },
                ..Collider::default()
            },
        ));
        shots.push(
            world
                .spawn((
                    Transform::from_translation(start),
                    RigidBody {
                        ccd,
                        ..RigidBody::dynamic()
                    },
                    Collider {
                        shape: ColliderShape::Sphere {
                            radius: PROJECTILE_RADIUS,
                        },
                        // Steel.
                        density: 7_850.0,
                        ..Collider::default()
                    },
                    Velocity {
                        linear: direction * PROJECTILE_SPEED,
                        angular: Vec3::ZERO,
                    },
                ))
                .id(),
        );
    }
    run.settle_spawn();
    let handles = run.handles(&shots);
    for _ in 0..steps {
        run.step();
    }
    let mut positions = Vec::new();
    run.positions(&handles, &mut positions);
    let tunneled = count_tunneled(&positions);
    // A shot that left its start by more than a metre was launched (its `Velocity` reached
    // rapier), so a zero tunnel count means stopped shots, not shots that never flew.
    let moved = starts
        .iter()
        .zip(&positions)
        .filter(|(start, now)| start.distance(**now) > 1.0)
        .count();
    run.report(
        scene,
        vec![
            ("shots", handles.len() as f64),
            ("moved", moved as f64),
            ("at_wall", count_at_wall(&positions) as f64),
            ("tunneled", tunneled.iter().sum::<usize>() as f64),
            ("tunneled_0deg", tunneled[0] as f64),
            ("tunneled_30deg", tunneled[1] as f64),
            ("tunneled_60deg", tunneled[2] as f64),
            ("tunneled_75deg", tunneled[3] as f64),
            ("nonfinite", count_nonfinite(&positions) as f64),
        ],
    )
}
