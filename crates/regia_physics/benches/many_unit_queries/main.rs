// SPDX-License-Identifier: MPL-2.0
//! The scene queries many units ask each tick, one call at a time and as batches (ADR-16072):
//! `cargo bench -p regia_physics --bench many_unit_queries -- [--units 200,400,800] [--ticks 200]`.
//!
//! Every unit of a two-team crowd asks three questions per tick: its nearest enemy within 120 m, the
//! enemies in a 60 degree cone of 80 m, and whether the line of fire to that enemy is free. The first
//! two go to a `DetSpatial` index, the last is a ray against terrain, props and units in the physics
//! world. The field grows with the count (900 m² and three props a unit), and every unit moves each
//! tick, so the first physics query of a tick brings the query index up to date, as in a game.
//!
//! One line per count and mode with the p50 and p99 milliseconds of the three kinds together, the p50
//! of each kind, and a fingerprint of the answers. Each `serial` and `batch` tick also runs the single
//! calls untimed and stops with the first unit whose answers differ. The modes:
//! - `single`: one call per query, as before the batch API;
//! - `serial`: the batches on the calling thread;
//! - `batch`: the batches on the compute pool;
//! - `sync`: one ray after the step, which is mostly the index update the other modes pay too;
//! - `sync_batch`: the same for the smallest batch that shares the index with workers.
//!
//! Modes take turns tick by tick, so a load change on the machine reaches all of them.

mod batch;
mod scene;

use std::process::ExitCode;
use std::time::Instant;

use regia_physics::QueryFilter;

use scene::{Answers, Scene};

/// Ticks before the first sample.
const WARMUP: usize = 20;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Single,
    Serial,
    Batch,
    Sync,
    SyncBatch,
}

const MODES: [(Mode, &str); 5] = [
    (Mode::Single, "single"),
    (Mode::Serial, "serial"),
    (Mode::Batch, "batch"),
    (Mode::Sync, "sync"),
    (Mode::SyncBatch, "sync_batch"),
];

struct Options {
    units: Vec<usize>,
    ticks: usize,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        units: vec![200, 400, 800],
        ticks: 200,
    };
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            // Cargo passes `--bench` to every bench binary.
            "--bench" => {}
            "--units" => {
                options.units = value("--units")?
                    .split(',')
                    .map(|n| n.parse().map_err(|_| format!("--units: {n} is not a count")))
                    .collect::<Result<_, _>>()?;
            }
            "--ticks" => {
                options.ticks = value("--ticks")?
                    .parse()
                    .map_err(|_| "--ticks needs a count".to_owned())?;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(options)
}

/// The value at `per_mille` of the sorted samples, in milliseconds.
fn percentile(samples: &mut [f64], per_mille: usize) -> f64 {
    samples.sort_unstable_by(f64::total_cmp);
    samples
        .get((samples.len() * per_mille / 1000).min(samples.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0.0)
}

fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("many_unit_queries: {message}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "compute threads {}, {} ticks per mode",
        regia_core::tasks::ComputePool::get().thread_num(),
        options.ticks
    );
    println!("units mode        p50 ms   p99 ms  nearest     cone     fire  answers");
    for &units in &options.units {
        let mut scene = Scene::new(units);
        let mut batches = batch::Batches::default();
        let mut samples = vec![Vec::<[f64; 3]>::new(); MODES.len()];
        let mut prints = [0u64; MODES.len()];
        for tick in 0..WARMUP + options.ticks * MODES.len() {
            // Modes share each group of ticks, and the crowd stands at the same place for all of them.
            let turn = tick % MODES.len();
            scene.step(tick / MODES.len());
            let mut answers = Answers::default();
            let times = match MODES[turn].0 {
                Mode::Single => single(&mut scene, &mut answers),
                Mode::Serial => batches.run(&scene, false, &mut answers),
                Mode::Batch => batches.run(&scene, true, &mut answers),
                Mode::Sync => {
                    let started = Instant::now();
                    let (from, to) = scene.lane(0);
                    let hit = scene.queries().raycast(from, to - from, 1.0, QueryFilter::new());
                    std::hint::black_box(hit);
                    [0.0, 0.0, ms(started)]
                }
                Mode::SyncBatch => batches.sync(&scene),
            };
            // The batches must answer what single calls answer on the same tick.
            if matches!(MODES[turn].0, Mode::Serial | Mode::Batch) && batch::AVAILABLE {
                let mut reference = Answers::default();
                single(&mut scene, &mut reference);
                if let Some(difference) = reference.first_difference(&answers) {
                    eprintln!(
                        "many_unit_queries: {units} units, tick {tick}, {}: {difference}",
                        MODES[turn].1
                    );
                    return ExitCode::FAILURE;
                }
            }
            if tick >= WARMUP {
                samples[turn].push(times);
                prints[turn] ^= answers
                    .fingerprint()
                    .rotate_left((tick / MODES.len() % 64) as u32);
            }
        }
        for (turn, (_, name)) in MODES.iter().enumerate() {
            let rows = &samples[turn];
            let mut total: Vec<f64> = rows.iter().map(|row| row.iter().sum()).collect();
            let kind = |k: usize| percentile(&mut rows.iter().map(|row| row[k]).collect::<Vec<_>>(), 500);
            println!(
                "{units:>5} {name:<10} {:>7.3}  {:>7.3}  {:>7.3}  {:>7.3}  {:>7.3}  {:016x}",
                percentile(&mut total, 500),
                percentile(&mut total, 990),
                kind(0),
                kind(1),
                kind(2),
                prints[turn],
            );
        }
    }
    ExitCode::SUCCESS
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1.0e3
}

/// One call per query.
fn single(scene: &mut Scene, answers: &mut Answers) -> [f64; 3] {
    let started = Instant::now();
    for unit in 0..scene.units() {
        answers.nearest.push(scene.nearest_enemy(unit));
    }
    let nearest = ms(started);

    let started = Instant::now();
    for unit in 0..scene.units() {
        scene.enemies_in_cone(unit, &mut answers.cone);
        answers.cone_ends.push(answers.cone.len());
    }
    let cone = ms(started);

    let started = Instant::now();
    let queries = scene.queries();
    for unit in 0..scene.units() {
        let (from, to) = scene.fire_line(unit, answers.nearest[unit]);
        let own = [scene.entity(unit)];
        let path = to - from;
        let hit = queries.raycast(
            from,
            path,
            path.length(),
            QueryFilter::new().exclude_entities(&own),
        );
        answers.fire.push(hit.map(|h| (h.entity, h.distance)));
    }
    [nearest, cone, ms(started)]
}
