// SPDX-License-Identifier: MPL-2.0
//! Step time of [`regia_phys_core::World`] on the same grids as the phys_v2 store bench.
//!
//! Gravity is `(0, -9.81, 0)` and the world uses 4 substeps, matching the facade step
//! (`PhysicsSettings` default gravity, `solver_iterations` copied into `set_substeps`).
//! Dynamic bodies keep the facade body defaults: sleep off, continuous on, not a bullet.
//! The world keeps `enable_continuous` on, which is [`WorldDef::default`].
//!
//! ```text
//! cargo bench -p regia_phys_core --bench core_step --features parallel -- \
//!     --scene mixed_1k --mode fast --workers 16 --warmup 4 --steps 12
//! ```

use std::hint::black_box;
use std::process::ExitCode;
use std::time::Instant;

use regia_phys_core::linalg::Transform;
use regia_phys_core::{BodyDef, BodyId, BodyType, ExecConfig, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;
const GRAVITY_Y: f32 = -9.81;

struct Options {
    scene: String,
    mode: String,
    workers: usize,
    warmup: u64,
    steps: u64,
    json: Option<String>,
}

fn parse(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        scene: "mixed_1k".to_owned(),
        mode: "fast".to_owned(),
        workers: 1,
        warmup: 4,
        steps: 12,
        json: None,
    };
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--bench" => {}
            "--scene" => options.scene = value("--scene")?,
            "--mode" => options.mode = value("--mode")?,
            "--workers" => options.workers = parse_count(&value("--workers")?, "--workers")? as usize,
            "--warmup" => options.warmup = parse_count(&value("--warmup")?, "--warmup")?,
            "--steps" => options.steps = parse_count(&value("--steps")?, "--steps")?,
            "--json" => options.json = Some(value("--json")?),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if options.mode != "strict" && options.mode != "fast" {
        return Err(format!("--mode {} is not strict or fast", options.mode));
    }
    if options.mode == "strict" {
        options.workers = 1;
    }
    if options.workers == 0 || options.workers > 64 {
        return Err(format!("--workers {} is outside 1..=64", options.workers));
    }
    Ok(options)
}

fn parse_count(text: &str, name: &str) -> Result<u64, String> {
    text.parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| format!("{name} {text}: not a positive integer"))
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

struct Grid {
    world: World,
    kinematics: Vec<(BodyId, Vec3)>,
}

fn add(world: &mut World, def: BodyDef) -> Result<BodyId, String> {
    world
        .create_body(&def)
        .map_err(|err| format!("create_body failed: {err}"))
}

fn solid(shape: Shape, friction: f32, restitution: f32) -> ShapeDef {
    let mut def = ShapeDef::new(shape);
    def.material.friction = friction;
    def.material.restitution = restitution;
    def
}

fn body(kind: BodyType, at: Vec3, shape: ShapeDef) -> BodyDef {
    let mut def = BodyDef::new(kind, at, shape);
    def.enable_sleep = false;
    def.is_bullet = false;
    def
}

#[expect(
    clippy::disallowed_methods,
    reason = "the square root only picks the grid width of a benchmark scene"
)]
fn spawn_mixed(count: usize, mode: Mode, workers: usize) -> Result<Grid, String> {
    let mut grid = Grid {
        world: make_world(mode, workers),
        kinematics: Vec::new(),
    };
    let cols = (count as f32).sqrt().ceil() as usize;
    let spacing = 2.2_f32;
    let half = cols as f32 * spacing * 0.5 + 8.0;
    add(
        &mut grid.world,
        body(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            solid(Shape::cuboid(half, 0.5, half), 0.8, 0.0),
        ),
    )?;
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
            let id = add(
                &mut grid.world,
                body(
                    BodyType::Kinematic,
                    at,
                    solid(Shape::cuboid(0.4, 0.4, 0.4), 0.5, 0.0),
                ),
            )?;
            grid.kinematics.push((id, at));
        } else if kind == 1 {
            add(
                &mut grid.world,
                body(
                    BodyType::Static,
                    at,
                    solid(Shape::cuboid(0.6, 1.2, 0.6), 0.5, 0.0),
                ),
            )?;
        } else if kind == 2 {
            add(
                &mut grid.world,
                body(
                    BodyType::Static,
                    at,
                    ShapeDef::sensor(Shape::sphere(Vec3::ZERO, 0.5)),
                ),
            )?;
        } else {
            let shape = match i % 10 {
                0..=6 => solid(Shape::cuboid(0.4, 0.3, 0.45), 0.5, 0.05),
                7..=8 => solid(Shape::sphere(Vec3::ZERO, 0.35), 0.5, 0.05),
                _ => solid(
                    Shape::capsule(Vec3::new(0.0, -0.35, 0.0), Vec3::new(0.0, 0.35, 0.0), 0.25),
                    0.5,
                    0.05,
                ),
            };
            add(&mut grid.world, body(BodyType::Dynamic, at, shape))?;
        }
    }
    Ok(grid)
}

fn spawn_debris(mode: Mode, workers: usize) -> Result<Grid, String> {
    let mut grid = Grid {
        world: make_world(mode, workers),
        kinematics: Vec::new(),
    };
    add(
        &mut grid.world,
        body(
            BodyType::Static,
            Vec3::new(0.0, -0.5, 0.0),
            solid(Shape::cuboid(80.0, 0.5, 80.0), 0.8, 0.0),
        ),
    )?;
    add(
        &mut grid.world,
        body(
            BodyType::Static,
            Vec3::new(0.0, 1.0, 20.0),
            solid(Shape::cuboid(30.0, 1.0, 0.3), 0.5, 0.0),
        ),
    )?;
    let cols = 50;
    for i in 0..2000 {
        let col = i % cols;
        let row = i / cols;
        let layer = (i % 5) as f32;
        let at = Vec3::new(
            (col as f32 - 25.0) * 0.7,
            0.8 + layer * 0.45,
            (row as f32 - 20.0) * 0.7,
        );
        add(
            &mut grid.world,
            body(
                BodyType::Dynamic,
                at,
                solid(Shape::cuboid(0.12, 0.12, 0.12), 0.4, 0.2),
            ),
        )?;
    }
    Ok(grid)
}

fn make_world(mode: Mode, workers: usize) -> World {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, GRAVITY_Y, 0.0),
        substeps: 4,
        mode,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        worker_count: workers,
        ..ExecConfig::default()
    });
    world
}

#[expect(
    clippy::disallowed_methods,
    reason = "a benchmark drive path; no result is compared across platforms"
)]
fn nudge(grid: &mut Grid, step: u64) {
    let angle = step as f32 * 0.04;
    for (index, (id, origin)) in grid.kinematics.iter().enumerate() {
        let phase = angle + index as f32 * 0.17;
        let at = *origin + Vec3::new(phase.sin() * 0.4, 0.0, phase.cos() * 0.4);
        grid.world
            .set_body_transform(*id, Transform::from_translation(at), true);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    let mode = if options.mode == "strict" {
        Mode::Strict
    } else {
        Mode::Fast
    };
    let grid = match options.scene.as_str() {
        "mixed_1k" => spawn_mixed(1000, mode, options.workers),
        "mixed_10k" => spawn_mixed(10_000, mode, options.workers),
        "mixed_50k" => spawn_mixed(50_000, mode, options.workers),
        "debris_2k" => spawn_debris(mode, options.workers),
        other => Err(format!("unknown scene {other}")),
    };
    let mut grid = match grid {
        Ok(grid) => grid,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };
    let bodies = grid.world.live_body_count();
    println!(
        "core_step scene={} mode={} workers={} bodies={} substeps=4 gravity_y={GRAVITY_Y} continuous=1",
        options.scene, options.mode, options.workers, bodies
    );
    for step in 0..options.warmup {
        nudge(&mut grid, step);
        grid.world.step(DT);
        black_box(grid.world.live_body_count());
    }
    let mut samples = Vec::with_capacity(options.steps as usize);
    for n in 0..options.steps {
        nudge(&mut grid, options.warmup + n);
        let start = Instant::now();
        grid.world.step(DT);
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        black_box(grid.world.live_body_count());
        samples.push(ms);
    }
    let mut sorted = samples.clone();
    let step_ms = median(&mut sorted);
    println!(
        "STEP scene={} mode={} workers={} bodies={} steps={} step_ms={step_ms:.4}",
        options.scene,
        options.mode,
        options.workers,
        bodies,
        samples.len()
    );
    if let Some(path) = options.json {
        let body = format!(
            "{{\"scene\":\"{}\",\"mode\":\"{}\",\"workers\":{},\"bodies\":{},\"steps\":{},\"step_ms\":{step_ms}}}\n",
            options.scene,
            options.mode,
            options.workers,
            bodies,
            samples.len()
        );
        let tmp = format!("{path}.tmp");
        if let Err(err) = std::fs::write(&tmp, body).and_then(|()| std::fs::rename(&tmp, &path)) {
            eprintln!("json write failed: {err}");
            return ExitCode::from(1);
        }
    }
    ExitCode::SUCCESS
}
