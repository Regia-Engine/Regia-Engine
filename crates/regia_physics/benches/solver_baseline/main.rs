// SPDX-License-Identifier: MPL-2.0
//! Physics baseline bench (ADR-14148): steps fixed scenes on the compiled backend and
//! prints step-time percentiles, stability metrics and host load.
//!
//! ```text
//! cargo bench -p regia_physics --bench solver_baseline -- [--scene NAME|all] [--quick]
//!     [--steps-scale F] [--no-warmup] [--label TEXT] [--engine phys_v2|rapier] [--json PATH]
//! ```
//!
//! `--quick` runs a tenth of each scene's steps. `--steps-scale` multiplies them. Before its
//! timed run each scene runs once untimed for a tenth of its steps, so the timed run starts on
//! a warm binary, allocator and CPU clock; `--no-warmup` skips that. `--json` writes every
//! report, the label, the engine and host load before and after the run.
//!
//! The run exits with a failure, after printing and writing every report, when a scene has a
//! tracked body that blew up or a joint angle that is not finite (`nonfinite`), or an update
//! that ran more than one fixed step (`multi_step_updates`): its numbers do not describe the
//! scene.
//! `--engine phys_v2` (the default) steps the Regia solver through the facade. `rapier_ms` on
//! that path is the facade step time (core step plus the sync, write-back and event mirror),
//! which is what `PhysicsStats::last_step_ms` measures. `--engine rapier` does not run the
//! facade: it times a raw rapier3d `PhysicsPipeline::step` of a box grid, 1_000 boxes for
//! `boxes_2k` and 10_000 for `boxes_20k` (ADR-15726). Other scenes print a skip line. A run that
//! only skips exits 0. The rapier `simd8` and `parallel` column is a separate rapier3d
//! feature-flag build, not selected here; `--label` names it.

mod metrics;
mod rapier_column;
mod scenes;

use std::process::ExitCode;

use metrics::HostLoad;
use rapier_column::Engine;
use scenes::{Scene, SceneReport, json_number};

struct Options {
    scenes: Vec<Scene>,
    steps_scale: f64,
    label: String,
    json: Option<String>,
    warmup: bool,
    engine: Engine,
}

fn parse(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        scenes: Scene::ALL.to_vec(),
        steps_scale: 1.0,
        label: "default".to_owned(),
        json: None,
        warmup: true,
        engine: Engine::PhysV2,
    };
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            // Cargo passes `--bench` to every bench binary.
            "--bench" => {}
            "--quick" => options.steps_scale = 0.1,
            "--no-warmup" => options.warmup = false,
            "--steps-scale" => {
                let text = value("--steps-scale")?;
                options.steps_scale = text
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or_else(|| format!("--steps-scale {text}: not a positive number"))?;
            }
            "--label" => options.label = value("--label")?,
            "--json" => options.json = Some(value("--json")?),
            "--engine" => {
                let name = value("--engine")?;
                options.engine = Engine::from_name(&name)
                    .ok_or_else(|| format!("--engine {name}: expected phys_v2 or rapier"))?;
            }
            "--scene" => {
                let name = value("--scene")?;
                options.scenes = if name == "all" {
                    Scene::ALL.to_vec()
                } else {
                    let names: Result<Vec<Scene>, String> = name
                        .split(',')
                        .map(|n| Scene::from_name(n).ok_or_else(|| format!("unknown scene {n}")))
                        .collect();
                    names?
                };
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(options)
}
fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("solver_baseline: {message}");
            return ExitCode::FAILURE;
        }
    };
    if options.engine == Engine::Rapier {
        return run_rapier(options);
    }
    let before = HostLoad::sample();
    println!(
        "solver_baseline [{}] cpu={} logical_cpus={} {} backend={} RAYON_NUM_THREADS={} warmup={}",
        options.label,
        before.cpu,
        before.logical_cpus,
        before.load_text(),
        options.engine.label(),
        std::env::var("RAYON_NUM_THREADS").unwrap_or_else(|_| "unset".to_owned()),
        options.warmup,
    );
    println!(
        "{:<22} {:>6} {:>5} {:>6} {:>9} {:>9} {:>9} {:>9}  stability",
        "scene", "bodies", "jnts", "steps", "tick p50", "tick p99", "rap p50", "rap p99"
    );
    let mut reports: Vec<SceneReport> = Vec::with_capacity(options.scenes.len());
    let mut invalid: Vec<&'static str> = Vec::new();
    for scene in &options.scenes {
        let steps = ((scene.default_steps() as f64) * options.steps_scale)
            .round()
            .max(1.0) as u64;
        if options.warmup {
            // Untimed: the report is dropped, only its effect on caches and clocks is kept.
            drop(scene.run(steps.div_ceil(10)));
        }
        let report = scene.run(steps);
        if !report.is_valid() {
            invalid.push(scene.name());
        }
        let stability: Vec<String> = report
            .metrics
            .iter()
            .map(|(key, _)| {
                let value = report.metric(key).unwrap_or(f64::NAN);
                format!("{key}={}", json_number((value * 1000.0).round() / 1000.0))
            })
            .collect();
        println!(
            "{:<22} {:>6} {:>5} {:>6} {:>9.3} {:>9.3} {:>9.3} {:>9.3}  {}",
            scene.name(),
            report.bodies,
            report.joints,
            report.steps,
            report.tick_ms.p50,
            report.tick_ms.p99,
            report.rapier_ms.p50,
            report.rapier_ms.p99,
            stability.join(" ")
        );
        reports.push(report);
    }
    let after = HostLoad::sample();
    println!(
        "host before: {}  after: {}",
        before.load_text(),
        after.load_text()
    );
    if let Some(path) = &options.json {
        let body: Vec<String> = reports.iter().map(SceneReport::to_json).collect();
        let label: String = options
            .label
            .chars()
            .filter(|c| *c != '"' && *c != '\\' && !c.is_control())
            .collect();
        let json = format!(
            "{{\"label\": \"{label}\", \"backend\": \"{}\", \"warmup\": {}, \"host_before\": {}, \"host_after\": {}, \"scenes\": [\n  {}\n]}}\n",
            options.engine.label(),
            options.warmup,
            before.to_json(),
            after.to_json(),
            body.join(",\n  ")
        );
        if let Err(error) = std::fs::write(path, json) {
            eprintln!("solver_baseline: cannot write {path}: {error}");
            return ExitCode::FAILURE;
        }
        println!("wrote {path}");
    }
    if !invalid.is_empty() {
        eprintln!(
            "solver_baseline: invalid runs (a body or joint angle blew up, or an update ran several steps): {}",
            invalid.join(", ")
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Times raw rapier3d box grids. Facade-only and non-box scenes print a skip line and do
/// not fail the run.
fn run_rapier(options: Options) -> ExitCode {
    let before = HostLoad::sample();
    println!(
        "solver_baseline [{}] cpu={} logical_cpus={} {} backend={} RAYON_NUM_THREADS={} warmup={}",
        options.label,
        before.cpu,
        before.logical_cpus,
        before.load_text(),
        options.engine.label(),
        std::env::var("RAYON_NUM_THREADS").unwrap_or_else(|_| "unset".to_owned()),
        options.warmup,
    );
    println!(
        "{:<22} {:>6} {:>5} {:>6} {:>9} {:>9} {:>9} {:>9}  stability",
        "scene", "bodies", "jnts", "steps", "tick p50", "tick p99", "rap p50", "rap p99"
    );
    let mut bodies_json: Vec<String> = Vec::new();
    let mut invalid: Vec<&str> = Vec::new();
    for scene in &options.scenes {
        let steps = ((scene.default_steps() as f64) * options.steps_scale)
            .round()
            .max(1.0) as u32;
        let Some((label, count)) = rapier_column::grid_for(scene.name()) else {
            let reason = rapier_column::skip_reason(scene.name())
                .unwrap_or("the rapier column times box grids (1k, 10k) only");
            println!("skip {}: {reason}", scene.name());
            continue;
        };
        if options.warmup {
            drop(rapier_column::step_box_grid(count, steps.div_ceil(10)));
        }
        let report = rapier_column::step_box_grid(count, steps);
        let bad = !report.finite || report.step_ms.iter().any(|ms| !ms.is_finite());
        if bad {
            invalid.push(label);
        }
        let p50 = rapier_column::percentile(&report.step_ms, 0.50);
        let p99 = rapier_column::percentile(&report.step_ms, 0.99);
        println!(
            "{:<22} {:>6} {:>5} {:>6} {:>9.3} {:>9.3} {:>9.3} {:>9.3}  {}",
            label,
            report.bodies,
            0,
            report.steps,
            p50,
            p99,
            p50,
            p99,
            if bad { "nonfinite" } else { "finite" }
        );
        bodies_json.push(rapier_column::grid_json(label, &report, p50, p99));
    }
    let after = HostLoad::sample();
    println!(
        "host before: {}  after: {}",
        before.load_text(),
        after.load_text()
    );
    if let Some(path) = &options.json {
        let label: String = options
            .label
            .chars()
            .filter(|c| *c != '"' && *c != '\\' && !c.is_control())
            .collect();
        let scenes_body = if bodies_json.is_empty() {
            "[]".to_owned()
        } else {
            format!("[\n  {}\n]", bodies_json.join(",\n  "))
        };
        let json = format!(
            "{{\"label\": \"{label}\", \"backend\": \"{}\", \"warmup\": {}, \"host_before\": {}, \"host_after\": {}, \"scenes\": {scenes_body}}}\n",
            options.engine.label(),
            options.warmup,
            before.to_json(),
            after.to_json(),
        );
        if let Err(error) = std::fs::write(path, json) {
            eprintln!("solver_baseline: cannot write {path}: {error}");
            return ExitCode::FAILURE;
        }
        println!("wrote {path}");
    }
    if !invalid.is_empty() {
        eprintln!(
            "solver_baseline: invalid runs (a body translation was not finite): {}",
            invalid.join(", ")
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
