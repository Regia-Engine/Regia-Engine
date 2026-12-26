// SPDX-License-Identifier: MPL-2.0
//! Per-step cost of keeping the rapier description store current under `phys_v2`.
//!
//! An ordinary step invalidates the rapier body, collider and broad-phase views in constant
//! time and does not write poses back. This bench pays that write-back the way a raw reader
//! does: one shared borrow of `bodies` (pose and velocity copy), one of `colliders` (world-pose
//! copy) and one `query_pipeline` (rapier broad-phase rebuild plus one ray). A separate
//! `WorldQueries` ray times the core query index, which is not the rapier store.
//!
//! ```text
//! cargo bench -p regia_physics --bench rapier_sync -- --scene mixed_1k --warmup 8 --steps 30
//! ```
//!
//! Scenes: `mixed_1k`, `mixed_10k`, `mixed_50k`, `convoy_12`, `debris_2k`, `characters_64`.
//! Prints one `SYNC` line whose times are the median of the measured steps.

use std::hint::black_box;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use rapier3d::geometry::Ray;
use rapier3d::pipeline::QueryFilter as RapierFilter;
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::Entity;
use regia_physics::convert::to_rapier_vec3;
use regia_physics::vehicle::{VehicleConfig, VehicleInput, VehiclePlugin, spawn_vehicle};
use regia_physics::{
    CharacterBody, Collider, ColliderShape, DebrisTag, PhysicsPlugin, PhysicsWorld, QueryFilter, RigidBody,
    RigidBodyHandle, ShapeAxis, WorldQueries, move_character,
};
use regia_scene::Transform;

const STEP_HZ: f64 = 60.0;

struct Options {
    scene: String,
    warmup: u64,
    steps: u64,
    json: Option<String>,
}

fn parse(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        scene: "mixed_1k".to_owned(),
        warmup: 8,
        steps: 30,
        json: None,
    };
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--bench" => {}
            "--scene" => options.scene = value("--scene")?,
            "--warmup" => options.warmup = parse_count(&value("--warmup")?, "--warmup")?,
            "--steps" => options.steps = parse_count(&value("--steps")?, "--steps")?,
            "--json" => options.json = Some(value("--json")?),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(options)
}

fn parse_count(text: &str, name: &str) -> Result<u64, String> {
    text.parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| format!("{name} {text}: not a positive integer"))
}

struct Sample {
    tick_ms: f64,
    step_ms: f64,
    pose_ms: f64,
    collider_ms: f64,
    query_ms: f64,
    core_query_ms: f64,
    controller_ms: f64,
    bodies: usize,
}

struct Run {
    app: App,
}

impl Run {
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
        Self { app }
    }

    fn step_count(&self) -> u64 {
        self.app.world().resource::<PhysicsWorld>().step_count()
    }

    /// Updates until the physics schedule has stepped at least once.
    fn settle_spawn(&mut self) {
        for _ in 0..8 {
            self.app.update();
            if self.step_count() > 0 {
                return;
            }
        }
    }

    fn ground(&mut self, half: f32) {
        self.app.world_mut().spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(half, 0.5, half),
                },
                friction: 0.8,
                ..Collider::default()
            },
        ));
    }

    /// One measured fixed step. `before` runs gameplay (character moves, kinematic writes)
    /// and returns that work's milliseconds.
    fn step(&mut self, before: &mut dyn FnMut(&mut App) -> f64) -> Option<Sample> {
        let controller_ms = before(&mut self.app);
        let before_steps = self.step_count();
        for _ in 0..4 {
            let start = Instant::now();
            self.app.update();
            let tick_ms = start.elapsed().as_secs_f64() * 1000.0;
            let after = self.step_count();
            if after <= before_steps {
                continue;
            }
            let ran = after - before_steps;
            let world = self.app.world();
            let physics = world.resource::<PhysicsWorld>();
            let stats = physics.stats();
            let pose_start = Instant::now();
            let pose_n = black_box(physics.bodies.len());
            let pose_ms = pose_start.elapsed().as_secs_f64() * 1000.0;
            let collider_start = Instant::now();
            let collider_n = black_box(physics.colliders.len());
            let collider_ms = collider_start.elapsed().as_secs_f64() * 1000.0;
            let query_start = Instant::now();
            let pipeline = physics.query_pipeline(RapierFilter::default());
            let ray = Ray::new(
                to_rapier_vec3(Vec3::new(0.0, 40.0, 0.0)),
                to_rapier_vec3(-Vec3::Y),
            );
            black_box(pipeline.cast_ray(&ray, 80.0, true));
            let query_ms = query_start.elapsed().as_secs_f64() * 1000.0;
            let core_start = Instant::now();
            let queries = WorldQueries {
                world: physics,
                layers: None,
            };
            black_box(queries.raycast(Vec3::new(0.0, 40.0, 0.0), -Vec3::Y, 80.0, QueryFilter::new()));
            let core_query_ms = core_start.elapsed().as_secs_f64() * 1000.0;
            black_box(pose_n + collider_n);
            return Some(Sample {
                tick_ms: tick_ms / ran as f64,
                step_ms: stats.last_step_ms,
                pose_ms,
                collider_ms,
                query_ms,
                core_query_ms,
                controller_ms,
                bodies: stats.bodies,
            });
        }
        None
    }
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        0.5 * (values[mid - 1] + values[mid])
    } else {
        values[mid]
    }
}

fn awake_dynamic() -> RigidBody {
    RigidBody {
        can_sleep: false,
        ..RigidBody::dynamic()
    }
}

fn shape_for(index: usize) -> ColliderShape {
    match index % 10 {
        0..=6 => ColliderShape::Box {
            half_extents: Vec3::new(0.4, 0.3, 0.45),
        },
        7..=8 => ColliderShape::Sphere { radius: 0.35 },
        _ => ColliderShape::Capsule {
            half_height: 0.35,
            radius: 0.25,
            axis: ShapeAxis::Y,
        },
    }
}

struct Mover {
    entity: Entity,
    origin: Vec3,
}

fn spawn_mixed(run: &mut Run, count: usize) -> Vec<(Entity, Vec3)> {
    let cols = (count as f32).sqrt().ceil() as usize;
    let spacing = 2.2_f32;
    let half = cols as f32 * spacing * 0.5 + 8.0;
    run.ground(half);
    let movers = {
        let mut movers = Vec::new();
        let world = run.app.world_mut();
        for i in 0..count {
            let col = i % cols;
            let row = i / cols;
            let at = Vec3::new(
                (col as f32 - cols as f32 * 0.5) * spacing,
                1.4,
                (row as f32 - cols as f32 * 0.5) * spacing,
            );
            let kind = i % 20;
            if kind == 0 {
                let entity = world
                    .spawn((
                        Transform::from_translation(at),
                        RigidBody::kinematic(),
                        Collider {
                            shape: ColliderShape::Box {
                                half_extents: Vec3::new(0.4, 0.4, 0.4),
                            },
                            ..Collider::default()
                        },
                    ))
                    .id();
                movers.push(Mover { entity, origin: at });
            } else if kind == 1 {
                world.spawn((
                    Transform::from_translation(at),
                    RigidBody::static_body(),
                    Collider {
                        shape: ColliderShape::Box {
                            half_extents: Vec3::new(0.6, 1.2, 0.6),
                        },
                        ..Collider::default()
                    },
                ));
            } else if kind == 2 {
                world.spawn((
                    Transform::from_translation(at),
                    RigidBody::static_body(),
                    Collider {
                        shape: ColliderShape::Sphere { radius: 0.5 },
                        sensor: true,
                        ..Collider::default()
                    },
                ));
            } else {
                world.spawn((
                    Transform::from_translation(at),
                    awake_dynamic(),
                    Collider {
                        shape: shape_for(i),
                        friction: 0.5,
                        restitution: 0.05,
                        ..Collider::default()
                    },
                ));
            }
        }
        movers
    };
    movers.into_iter().map(|m| (m.entity, m.origin)).collect()
}

fn nudge_movers(app: &mut App, movers: &[(Entity, Vec3)], step: u64) {
    let angle = step as f32 * 0.04;
    let world = app.world_mut();
    for (index, (entity, origin)) in movers.iter().enumerate() {
        let phase = angle + index as f32 * 0.17;
        let at = *origin + Vec3::new(phase.sin() * 0.4, 0.0, phase.cos() * 0.4);
        if let Some(mut transform) = world.get_mut::<Transform>(*entity) {
            transform.translation = at;
        }
    }
}

fn spawn_debris(run: &mut Run) {
    run.app
        .world_mut()
        .resource_mut::<regia_physics::PhysicsSettings>()
        .max_debris_bodies = 0;
    run.ground(80.0);
    let world = run.app.world_mut();
    world.spawn((
        Transform::from_translation(Vec3::new(0.0, 1.0, 20.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(30.0, 1.0, 0.3),
            },
            ..Collider::default()
        },
    ));
    let count = 2000;
    let cols = 50;
    for i in 0..count {
        let col = i % cols;
        let row = i / cols;
        let layer = (i % 5) as f32;
        let at = Vec3::new(
            (col as f32 - 25.0) * 0.7,
            0.8 + layer * 0.45,
            (row as f32 - 20.0) * 0.7,
        );
        world.spawn((
            Transform::from_translation(at),
            awake_dynamic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.12, 0.12, 0.12),
                },
                friction: 0.4,
                restitution: 0.2,
                ..Collider::default()
            },
            DebrisTag {
                spawn_time_secs: None,
                lifetime_secs: 1.0e6,
            },
        ));
    }
}

struct CharacterSlot {
    entity: Entity,
    handle: rapier3d::dynamics::RigidBodyHandle,
    at: Vec3,
}

fn spawn_characters(run: &mut Run) -> Vec<CharacterSlot> {
    run.ground(40.0);
    let entities = {
        let world = run.app.world_mut();
        for i in 0..8 {
            world.spawn((
                Transform::from_translation(Vec3::new(-6.0 + i as f32 * 2.0, 0.5, 6.0)),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(0.4, 0.5, 0.4),
                    },
                    ..Collider::default()
                },
            ));
        }
        let mut entities = Vec::with_capacity(64);
        for i in 0..64 {
            let col = i % 8;
            let row = i / 8;
            let at = Vec3::new((col as f32 - 3.5) * 2.2, 1.1, -8.0 + row as f32 * 2.2);
            let entity = world
                .spawn((
                    Transform::from_translation(at),
                    RigidBody::kinematic(),
                    Collider {
                        shape: ColliderShape::Capsule {
                            half_height: 0.5,
                            radius: 0.3,
                            axis: ShapeAxis::Y,
                        },
                        ..Collider::default()
                    },
                    CharacterBody::default(),
                ))
                .id();
            entities.push((entity, at));
        }
        entities
    };
    run.settle_spawn();
    let mut slots = Vec::with_capacity(entities.len());
    let world = run.app.world();
    for (entity, at) in entities {
        if let Some(handle) = world.get::<RigidBodyHandle>(entity) {
            slots.push(CharacterSlot {
                entity,
                handle: handle.to_handle(),
                at,
            });
        }
    }
    slots
}

fn move_characters(app: &mut App, slots: &mut [CharacterSlot]) -> f64 {
    let dt = (1.0 / STEP_HZ) as f32;
    let start = Instant::now();
    let settings = CharacterBody::default();
    for slot in slots.iter_mut() {
        let motion = move_character(
            app.world_mut().resource_mut::<PhysicsWorld>().into_inner(),
            &settings,
            0.3,
            0.5,
            (slot.at, Quat::IDENTITY),
            Vec3::new(0.0, 0.0, 1.6 * dt),
            50.0_f32.to_radians(),
            0.3,
            0.2,
            Some(slot.handle),
            dt,
            dt,
        );
        slot.at += motion.translation;
        if let Some(mut transform) = app.world_mut().get_mut::<Transform>(slot.entity) {
            transform.translation = slot.at;
        }
    }
    start.elapsed().as_secs_f64() * 1000.0
}

fn spawn_convoy(run: &mut Run) -> Vec<Entity> {
    run.ground(250.0);
    run.settle_spawn();
    let mut cars = Vec::with_capacity(12);
    for i in 0..12 {
        let at = Vec3::new((i % 3) as f32 * 6.0 - 6.0, 1.0, (i / 3) as f32 * -12.0);
        if let Ok(entity) = spawn_vehicle(run.app.world_mut(), VehicleConfig::default(), at, Quat::IDENTITY) {
            cars.push(entity);
        }
    }
    cars
}

fn drive_convoy(app: &mut App, cars: &[Entity]) {
    let world = app.world_mut();
    for (index, car) in cars.iter().enumerate() {
        if let Some(mut input) = world.get_mut::<VehicleInput>(*car) {
            *input = VehicleInput {
                throttle: 0.45,
                brake: 0.0,
                steer: if index.is_multiple_of(2) { 0.08 } else { -0.05 },
            };
        }
    }
}

struct Report {
    scene: String,
    bodies: usize,
    steps: u64,
    tick_ms: f64,
    step_ms: f64,
    pose_ms: f64,
    collider_ms: f64,
    query_ms: f64,
    core_query_ms: f64,
    controller_ms: f64,
}

impl Report {
    fn sync_ms(&self) -> f64 {
        self.pose_ms + self.collider_ms + self.query_ms
    }

    fn pct(&self) -> f64 {
        let total = self.step_ms + self.sync_ms();
        if total > 0.0 {
            100.0 * self.sync_ms() / total
        } else {
            f64::NAN
        }
    }

    fn line(&self) -> String {
        format!(
            "SYNC scene={} bodies={} steps={} tick_ms={:.4} step_ms={:.4} pose_ms={:.4} collider_ms={:.4} query_ms={:.4} core_query_ms={:.4} controller_ms={:.4} sync_ms={:.4} pct={:.2}",
            self.scene,
            self.bodies,
            self.steps,
            self.tick_ms,
            self.step_ms,
            self.pose_ms,
            self.collider_ms,
            self.query_ms,
            self.core_query_ms,
            self.controller_ms,
            self.sync_ms(),
            self.pct()
        )
    }
}

fn finish(scene: &str, samples: &[Sample]) -> Report {
    let mut tick = Vec::new();
    let mut step = Vec::new();
    let mut pose = Vec::new();
    let mut collider = Vec::new();
    let mut query = Vec::new();
    let mut core = Vec::new();
    let mut controller = Vec::new();
    let mut bodies = 0;
    for sample in samples {
        tick.push(sample.tick_ms);
        step.push(sample.step_ms);
        pose.push(sample.pose_ms);
        collider.push(sample.collider_ms);
        query.push(sample.query_ms);
        core.push(sample.core_query_ms);
        controller.push(sample.controller_ms);
        bodies = sample.bodies;
    }
    Report {
        scene: scene.to_owned(),
        bodies,
        steps: samples.len() as u64,
        tick_ms: median(&mut tick),
        step_ms: median(&mut step),
        pose_ms: median(&mut pose),
        collider_ms: median(&mut collider),
        query_ms: median(&mut query),
        core_query_ms: median(&mut core),
        controller_ms: median(&mut controller),
    }
}

fn measure(scene: &str, warmup: u64, steps: u64) -> Result<Report, String> {
    match scene {
        "mixed_1k" | "mixed_10k" | "mixed_50k" => {
            let count = match scene {
                "mixed_1k" => 1_000,
                "mixed_10k" => 10_000,
                "mixed_50k" => 50_000,
                _ => 0,
            };
            let mut run = Run::new(false);
            let movers = spawn_mixed(&mut run, count);
            run.settle_spawn();
            let mut samples = Vec::with_capacity(steps as usize);
            for step in 0..warmup + steps {
                let mut nudge = |app: &mut App| {
                    nudge_movers(app, &movers, step);
                    0.0
                };
                let Some(sample) = run.step(&mut nudge) else {
                    return Err(format!("{scene}: update produced no physics step"));
                };
                if step >= warmup {
                    samples.push(sample);
                }
            }
            Ok(finish(scene, &samples))
        }
        "debris_2k" => {
            let mut run = Run::new(false);
            spawn_debris(&mut run);
            run.settle_spawn();
            let mut samples = Vec::with_capacity(steps as usize);
            for step in 0..warmup + steps {
                let mut idle = |_app: &mut App| 0.0;
                let Some(sample) = run.step(&mut idle) else {
                    return Err(format!("{scene}: update produced no physics step"));
                };
                if step >= warmup {
                    samples.push(sample);
                }
            }
            Ok(finish(scene, &samples))
        }
        "convoy_12" => {
            let mut run = Run::new(true);
            let cars = spawn_convoy(&mut run);
            if cars.len() != 12 {
                return Err(format!("convoy spawned {} of 12 vehicles", cars.len()));
            }
            let mut samples = Vec::with_capacity(steps as usize);
            for step in 0..warmup + steps {
                let mut drive = |app: &mut App| {
                    drive_convoy(app, &cars);
                    0.0
                };
                let Some(sample) = run.step(&mut drive) else {
                    return Err("convoy_12: update produced no physics step".to_owned());
                };
                if step >= warmup {
                    samples.push(sample);
                }
            }
            Ok(finish(scene, &samples))
        }
        "characters_64" => {
            let mut run = Run::new(false);
            let mut slots = spawn_characters(&mut run);
            if slots.len() != 64 {
                return Err(format!("characters spawned {} of 64 controllers", slots.len()));
            }
            let mut samples = Vec::with_capacity(steps as usize);
            for step in 0..warmup + steps {
                let mut drive = |app: &mut App| move_characters(app, &mut slots);
                let Some(sample) = run.step(&mut drive) else {
                    return Err("characters_64: update produced no physics step".to_owned());
                };
                if step >= warmup {
                    samples.push(sample);
                }
            }
            Ok(finish(scene, &samples))
        }
        other => Err(format!("unknown scene {other}")),
    }
}

fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("rapier_sync: {message}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "rapier_sync scene={} warmup={} steps={} backend=phys_v2 threads=1 host_cpus={}",
        options.scene,
        options.warmup,
        options.steps,
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
    );
    let report = match measure(&options.scene, options.warmup, options.steps) {
        Ok(report) => report,
        Err(message) => {
            eprintln!("rapier_sync: {message}");
            return ExitCode::FAILURE;
        }
    };
    println!("{}", report.line());
    if let Some(path) = options.json {
        let json = format!(
            "{{\"scene\":\"{}\",\"bodies\":{},\"steps\":{},\"tick_ms\":{},\"step_ms\":{},\"pose_ms\":{},\"collider_ms\":{},\"query_ms\":{},\"core_query_ms\":{},\"controller_ms\":{},\"sync_ms\":{},\"pct\":{}}}\n",
            report.scene,
            report.bodies,
            report.steps,
            report.tick_ms,
            report.step_ms,
            report.pose_ms,
            report.collider_ms,
            report.query_ms,
            report.core_query_ms,
            report.controller_ms,
            report.sync_ms(),
            report.pct()
        );
        if let Err(error) = std::fs::write(&path, json) {
            eprintln!("rapier_sync: cannot write {path}: {error}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
