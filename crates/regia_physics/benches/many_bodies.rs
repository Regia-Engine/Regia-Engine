// SPDX-License-Identifier: MPL-2.0
//! Many-units bench: moving bodies on a heightfield among static props, stepped through the
//! engine's ECS path at a fixed 60 Hz, with the tick split by tracing span.
//!
//! ```text
//! cargo bench -p regia_physics --bench many_bodies -- [--bodies 200,400,800] [--steps N]
//!     [--warmup N] [--runs N] [--spans] [--events] [--idle] [--fast] [--workers N]
//!     [--min-collisions N] [--min-contacts N]
//! ```
//!
//! Half of the bodies are convex hulls. The other half are compounds of three to five parts: one
//! half of those through `ColliderShape::Compound`, the other through child collider entities.
//! They drive in groups of eight around a circle, close enough that neighbors touch, on a
//! 128 × 128 cell heightfield with 150 static boxes and 150 static triangle meshes. Every tick
//! the bench writes each body's `Velocity`, the way a game steers its units.
//!
//! `--spans` installs a span timer and prints the mean time of every span per tick; its own cost
//! is inside the numbers, so compare totals between runs without it. `--events` turns collision
//! events on for the units. `--idle` stops steering, so bodies can settle and sleep. `--fast` steps
//! in `PhysicsMode::Fast` with `--workers` threads (default: automatic); the two `--min-` options set
//! the batch sizes that go to the workers. Each result has a line with the mean time of every stage.
//! The state digest must not change between two builds that simulate the same, nor with the mode or
//! the worker count.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::{ChildOf, Entity};
use regia_physics::{
    ActiveEvents, Collider, ColliderShape, PhysicsExecution, PhysicsMode, PhysicsPlugin, PhysicsSettings,
    PhysicsStepTimes, PhysicsWorld, RigidBody, Velocity,
};
use regia_scene::Transform;

/// The fixed step rate.
const STEP_HZ: f64 = 60.0;
/// Units that drive together.
const GROUP: usize = 8;
/// Distance between static props, and between the groups' circle centers, in meters.
const CELL: f32 = 16.0;
/// Props along one side of the prop grid.
const PROPS_X: usize = 20;
/// Static props in the scene.
const PROPS: usize = 300;
/// Samples along one side of the heightfield.
const FIELD_SAMPLES: usize = 129;
/// Side length of the heightfield in meters.
const FIELD_SIZE: f32 = 352.0;

/// Ground height at a world position, the function the heightfield samples.
fn ground(x: f32, z: f32) -> f32 {
    1.5 * (x * 0.045).sin() * (z * 0.038).cos() + 0.25 * (x * 0.31 + z * 0.27).sin()
}

/// Accumulated time and entry count of one span name.
#[derive(Clone, Copy, Default)]
struct SpanTotal {
    nanos: u64,
    count: u64,
}

/// A subscriber that adds up the wall time between enter and exit by span name.
#[derive(Default)]
struct SpanTimer {
    names: Mutex<Vec<&'static str>>,
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static OPEN: RefCell<Vec<Instant>> = const { RefCell::new(Vec::new()) };
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static TOTALS: RefCell<Vec<SpanTotal>> = const { RefCell::new(Vec::new()) };
}

impl tracing::Subscriber for SpanTimer {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_span()
    }

    fn new_span(&self, attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let name = attributes.metadata().name();
        let mut names = match self.names.lock() {
            Ok(names) => names,
            Err(poisoned) => poisoned.into_inner(),
        };
        let index = names.iter().position(|known| *known == name).unwrap_or_else(|| {
            names.push(name);
            names.len() - 1
        });
        tracing::span::Id::from_u64(index as u64 + 1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, _event: &tracing::Event<'_>) {}

    fn enter(&self, _span: &tracing::span::Id) {
        OPEN.with_borrow_mut(|open| open.push(Instant::now()));
    }

    fn exit(&self, span: &tracing::span::Id) {
        let Some(start) = OPEN.with_borrow_mut(Vec::pop) else {
            return;
        };
        let nanos = start.elapsed().as_nanos() as u64;
        let index = span.into_u64() as usize - 1;
        TOTALS.with_borrow_mut(|totals| {
            if totals.len() <= index {
                totals.resize(index + 1, SpanTotal::default());
            }
            totals[index].nanos += nanos;
            totals[index].count += 1;
        });
    }
}

struct Options {
    bodies: Vec<usize>,
    steps: usize,
    warmup: usize,
    runs: usize,
    spans: bool,
    events: bool,
    idle: bool,
    execution: PhysicsExecution,
}

fn parse(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        bodies: vec![200, 400, 800],
        steps: 600,
        warmup: 120,
        runs: 5,
        spans: false,
        events: false,
        idle: false,
        execution: PhysicsExecution::default(),
    };
    let mut args = args;
    while let Some(arg) = args.next() {
        let mut number = |name: &str| -> Result<usize, String> {
            args.next()
                .and_then(|text| text.parse().ok())
                .filter(|value| *value > 0)
                .ok_or_else(|| format!("{name} needs a positive number"))
        };
        match arg.as_str() {
            // Cargo passes `--bench` to every bench binary.
            "--bench" => {}
            "--steps" => options.steps = number("--steps")?,
            "--warmup" => options.warmup = number("--warmup")?,
            "--runs" => options.runs = number("--runs")?,
            "--spans" => options.spans = true,
            "--events" => options.events = true,
            "--idle" => options.idle = true,
            "--fast" => options.execution.mode = PhysicsMode::Fast,
            "--workers" => options.execution.workers = number("--workers")?,
            "--min-collisions" => {
                options.execution.min_parallel_collisions = number("--min-collisions")?;
            }
            "--min-contacts" => options.execution.min_parallel_contacts = number("--min-contacts")?,
            "--bodies" => {
                let list = args.next().ok_or("--bodies needs a list")?;
                options.bodies = list
                    .split(',')
                    .map(|text| text.parse().map_err(|_| format!("bad body count {text}")))
                    .collect::<Result<_, _>>()?;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(options)
}

/// A twelve-point hull with sloped sides, about 1.8 × 0.9 × 3 m.
fn hull_points() -> Vec<Vec3> {
    let mut points = Vec::with_capacity(12);
    for (y, half_x, half_z) in [(-0.45, 0.7, 1.2), (0.0, 0.9, 1.5), (0.45, 0.6, 0.9)] {
        for (sx, sz) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            points.push(Vec3::new(half_x * sx, y, half_z * sz));
        }
    }
    points
}

/// The parts of compound number `index`: a chassis box and two to four more boxes and hulls.
fn compound_parts(index: usize) -> Vec<(Transform, ColliderShape)> {
    let part = |at: Vec3, half: Vec3| {
        (
            Transform::from_translation(at),
            ColliderShape::Box { half_extents: half },
        )
    };
    let mut parts = vec![
        part(Vec3::ZERO, Vec3::new(0.8, 0.35, 1.4)),
        part(Vec3::new(0.0, 0.55, -0.2), Vec3::new(0.5, 0.2, 0.6)),
        (
            Transform::from_translation(Vec3::new(0.0, 0.1, 1.2)),
            ColliderShape::ConvexHull {
                points: hull_points().into_iter().map(|p| p * 0.45).collect(),
            },
        ),
        part(Vec3::new(0.85, -0.1, 0.0), Vec3::new(0.15, 0.3, 1.3)),
        part(Vec3::new(-0.85, -0.1, 0.0), Vec3::new(0.15, 0.3, 1.3)),
    ];
    parts.truncate(3 + index % 3);
    parts
}

/// A closed, bumpy rock: a latitude and longitude grid on a sphere of about 2 m radius.
fn rock_mesh() -> ColliderShape {
    const RINGS: usize = 10;
    const SEGMENTS: usize = 16;
    let mut vertices = vec![Vec3::new(0.0, 2.0, 0.0)];
    for ring in 1..RINGS {
        let polar = std::f32::consts::PI * ring as f32 / RINGS as f32;
        for segment in 0..SEGMENTS {
            let turn = std::f32::consts::TAU * segment as f32 / SEGMENTS as f32;
            let radius = 2.0 + 0.2 * (turn * 3.0).sin() * (polar * 4.0).cos();
            vertices.push(Vec3::new(
                radius * polar.sin() * turn.cos(),
                radius * polar.cos(),
                radius * polar.sin() * turn.sin(),
            ));
        }
    }
    let last = vertices.len() as u32;
    vertices.push(Vec3::new(0.0, -2.0, 0.0));
    let at = |ring: usize, segment: usize| (1 + (ring - 1) * SEGMENTS + segment % SEGMENTS) as u32;
    let mut indices = Vec::new();
    for segment in 0..SEGMENTS {
        indices.push([0, at(1, segment + 1), at(1, segment)]);
        indices.push([last, at(RINGS - 1, segment), at(RINGS - 1, segment + 1)]);
        for ring in 1..RINGS - 1 {
            let (a, b) = (at(ring, segment), at(ring, segment + 1));
            let (c, d) = (at(ring + 1, segment), at(ring + 1, segment + 1));
            indices.push([a, b, c]);
            indices.push([b, d, c]);
        }
    }
    ColliderShape::TriMesh { vertices, indices }
}

/// The unit's target on its group's circle at `time` seconds.
fn target(index: usize, time: f32) -> Vec3 {
    let group = index / GROUP;
    let member = index % GROUP;
    let center_x = ((group % 10) as f32 - 4.5) * CELL;
    let center_z = ((group / 10) as f32 - 4.5) * CELL;
    let angle = time * 0.6 + group as f32 * 0.7;
    // Two files of four, spaced a little tighter than the units are long and wide.
    let along = ((member / 2) as f32 - 1.5) * 2.8;
    let across = ((member % 2) as f32 - 0.5) * 1.7;
    let (sin, cos) = angle.sin_cos();
    let radius = 5.0 + across;
    Vec3::new(
        center_x + radius * cos - along * sin,
        0.0,
        center_z + radius * sin + along * cos,
    )
}

struct Scene {
    app: App,
    units: Vec<Entity>,
    time: f32,
}

impl Scene {
    fn new(bodies: usize, events: bool, execution: PhysicsExecution) -> Self {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / STEP_HZ,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = STEP_HZ;
        app.insert_resource(fixed);
        app.insert_resource(PhysicsSettings {
            execution,
            ..PhysicsSettings::default()
        });
        app.add_plugins(PhysicsPlugin);
        let world = app.world_mut();
        let mut heights = Vec::with_capacity(FIELD_SAMPLES * FIELD_SAMPLES);
        let cell = FIELD_SIZE / (FIELD_SAMPLES - 1) as f32;
        for column in 0..FIELD_SAMPLES {
            for row in 0..FIELD_SAMPLES {
                let x = column as f32 * cell - FIELD_SIZE * 0.5;
                let z = row as f32 * cell - FIELD_SIZE * 0.5;
                heights.push(ground(x, z));
            }
        }
        world.spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::HeightField {
                    nx: FIELD_SAMPLES,
                    nz: FIELD_SAMPLES,
                    heights,
                    scale: Vec3::new(FIELD_SIZE, 1.0, FIELD_SIZE),
                },
                ..Collider::default()
            },
        ));
        let rock = rock_mesh();
        for prop in 0..PROPS {
            let x = ((prop % PROPS_X) as f32 - 9.5) * CELL + CELL * 0.5;
            let z = ((prop / PROPS_X) as f32 - 7.0) * CELL;
            let shape = if prop % 2 == 0 {
                ColliderShape::Box {
                    half_extents: Vec3::new(1.5, 2.0, 2.0),
                }
            } else {
                rock.clone()
            };
            world.spawn((
                Transform::from_translation(Vec3::new(x, ground(x, z) + 1.0, z)),
                RigidBody::static_body(),
                Collider {
                    shape,
                    ..Collider::default()
                },
            ));
        }
        let active_events = ActiveEvents {
            collision: events,
            contact_force: false,
        };
        let unit_collider = |shape: ColliderShape, offset: Transform| Collider {
            shape,
            offset,
            friction: 0.3,
            active_events,
            ..Collider::default()
        };
        let mut units = Vec::with_capacity(bodies);
        for index in 0..bodies {
            let at = target(index, 0.0);
            let body = RigidBody {
                angular_damping: 2.0,
                ..RigidBody::dynamic()
            };
            let transform = Transform {
                translation: Vec3::new(at.x, ground(at.x, at.z) + 0.9, at.z),
                rotation: Quat::from_rotation_y(-((index / GROUP) as f32) * 0.7),
                ..Transform::IDENTITY
            };
            let mut unit = world.spawn((transform, body, Velocity::default()));
            let unit_id = unit.id();
            if index % 2 == 0 {
                unit.insert(unit_collider(
                    ColliderShape::ConvexHull {
                        points: hull_points(),
                    },
                    Transform::IDENTITY,
                ));
            } else if index % 4 == 1 {
                unit.insert(unit_collider(
                    ColliderShape::Compound {
                        shapes: compound_parts(index),
                    },
                    Transform::IDENTITY,
                ));
            } else {
                let mut parts = compound_parts(index).into_iter();
                if let Some((offset, shape)) = parts.next() {
                    unit.insert(unit_collider(shape, offset));
                }
                for (offset, shape) in parts {
                    world.spawn((
                        offset,
                        unit_collider(shape, Transform::IDENTITY),
                        ChildOf(unit_id),
                    ));
                }
            }
            units.push(unit_id);
        }
        Self {
            app,
            units,
            time: 0.0,
        }
    }

    /// Points every unit at its place on the circle, keeping the vertical and tilt velocities the
    /// solver left.
    fn steer(&mut self) {
        self.time += 1.0 / STEP_HZ as f32;
        let world = self.app.world_mut();
        for (index, unit) in self.units.iter().enumerate() {
            let goal = target(index, self.time);
            let Some(at) = world
                .get::<Transform>(*unit)
                .map(|transform| transform.translation)
            else {
                continue;
            };
            if let Some(mut velocity) = world.get_mut::<Velocity>(*unit) {
                let wanted = ((goal - at) * 2.0).with_y(0.0).clamp_length_max(6.0);
                velocity.linear = wanted.with_y(velocity.linear.y);
                velocity.angular.y = -0.6;
            }
        }
    }

    fn physics(&self) -> &PhysicsWorld {
        self.app.world().resource::<PhysicsWorld>()
    }
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples.get(samples.len() / 2).copied().unwrap_or(f64::NAN)
}

/// One measured run.
struct Run {
    /// Time of every tick, in milliseconds.
    ticks: Vec<f64>,
    /// Time of every backend step, in milliseconds.
    steps: Vec<f64>,
    /// Summed stage times.
    times: PhysicsStepTimes,
    scene: Scene,
}

fn add(sum: &mut PhysicsStepTimes, times: &PhysicsStepTimes) {
    sum.sync_ms += times.sync_ms;
    sum.broadphase_ms += times.broadphase_ms;
    sum.narrowphase_ms += times.narrowphase_ms;
    sum.solver_ms += times.solver_ms;
    sum.finalize_ms += times.finalize_ms;
    sum.events_ms += times.events_ms;
    sum.write_back_ms += times.write_back_ms;
}

fn run(options: &Options, bodies: usize) -> Run {
    let mut scene = Scene::new(bodies, options.events, options.execution);
    let mut times = PhysicsStepTimes::default();
    for _ in 0..options.warmup {
        if !options.idle {
            scene.steer();
        }
        scene.app.update();
    }
    TOTALS.with_borrow_mut(Vec::clear);
    let mut ticks = Vec::with_capacity(options.steps);
    let mut steps = Vec::with_capacity(options.steps);
    for _ in 0..options.steps {
        if !options.idle {
            scene.steer();
        }
        let start = Instant::now();
        scene.app.update();
        ticks.push(start.elapsed().as_secs_f64() * 1000.0);
        let stats = scene.physics().stats();
        steps.push(stats.last_step_ms);
        add(&mut times, &stats.step_times);
    }
    Run {
        ticks,
        steps,
        times,
        scene,
    }
}

fn print_spans(names: &[&'static str], steps: usize) {
    let totals = TOTALS.with_borrow(Vec::clone);
    let mut rows: BTreeMap<u64, Vec<(usize, SpanTotal)>> = BTreeMap::new();
    for (index, total) in totals.iter().enumerate().filter(|(_, total)| total.count > 0) {
        rows.entry(total.nanos).or_default().push((index, *total));
    }
    for (index, total) in rows.into_values().rev().flatten() {
        println!(
            "    {:<32} {:>9.4} ms/tick {:>9.1} calls/tick",
            names.get(index).copied().unwrap_or("?"),
            total.nanos as f64 / 1.0e6 / steps as f64,
            total.count as f64 / steps as f64,
        );
    }
}

fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("many_bodies: {message}");
            return ExitCode::FAILURE;
        }
    };
    let timer = std::sync::Arc::new(SpanTimer::default());
    let _guard = options
        .spans
        .then(|| tracing::subscriber::set_default(timer.clone()));
    println!(
        "many_bodies steps={} warmup={} runs={} events={} idle={} spans={} execution={:?}",
        options.steps,
        options.warmup,
        options.runs,
        options.events,
        options.idle,
        options.spans,
        options.execution.resolved()
    );
    for &bodies in &options.bodies {
        let mut medians = Vec::with_capacity(options.runs);
        let mut tails = Vec::with_capacity(options.runs);
        let mut cores = Vec::with_capacity(options.runs);
        let mut total = PhysicsStepTimes::default();
        let mut last = None;
        for _ in 0..options.runs {
            let Run {
                mut ticks,
                mut steps,
                times,
                scene,
            } = run(&options, bodies);
            add(&mut total, &times);
            medians.push(median(&mut ticks));
            tails.push(ticks[(ticks.len() * 99 / 100).min(ticks.len() - 1)]);
            cores.push(median(&mut steps));
            last = Some(scene);
        }
        let Some(scene) = last else { continue };
        let stats = scene.physics().stats();
        println!(
            "bodies={bodies:<4} tick_p50={:.3} tick_p99={:.3} step_p50={:.3} ms  awake={} colliders={} pairs={} digest={:016x}",
            median(&mut medians),
            median(&mut tails),
            median(&mut cores),
            stats.awake_dynamic,
            stats.colliders,
            stats.contact_pairs,
            scene.physics().state_digest(),
        );
        let mean = |sum: f64| sum / (options.steps * options.runs) as f64;
        println!(
            "    sync={:.3} broadphase={:.3} narrowphase={:.3} solver={:.3} finalize={:.3} events={:.3} write_back={:.3} ms",
            mean(total.sync_ms),
            mean(total.broadphase_ms),
            mean(total.narrowphase_ms),
            mean(total.solver_ms),
            mean(total.finalize_ms),
            mean(total.events_ms),
            mean(total.write_back_ms),
        );
        if options.spans {
            let names = match timer.names.lock() {
                Ok(names) => names.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            };
            print_spans(&names, options.steps);
        }
    }
    ExitCode::SUCCESS
}
