// SPDX-License-Identifier: MPL-2.0
//! Aerodynamic shell bench: the time to scan a body, and the time of one load step.
//!
//! ```text
//! cargo bench -p regia_physics --bench aero_shell -- [--runs N] [--steps N]
//! ```
//!
//! Scans a 5,000-triangle sphere and an aircraft of box parts `--runs` times each and prints the
//! median and the fastest scan in milliseconds with the patch count. Then runs `--steps` load
//! steps per shell, with the motion changing from step to step, and prints microseconds per step
//! and nanoseconds per patch.

use std::hint::black_box;
use std::process::ExitCode;
use std::time::Instant;

use regia_core::math::{Quat, Vec3};
use regia_physics::aero::shell::{AeroShell, ShellSource, shell_loads};
use regia_physics::aero::{AeroEnvironment, Kinematics};

#[path = "../tests/aero_shell_support/mod.rs"]
mod support;

/// The value after `name`, or `default` without it.
fn option(args: &[String], name: &str, default: usize) -> Result<usize, String> {
    let Some(at) = args.iter().position(|a| a == name) else {
        return Ok(default);
    };
    let value = args.get(at + 1).and_then(|v| v.parse().ok());
    value
        .filter(|v| *v > 0)
        .ok_or(format!("{name} needs a whole number above zero"))
}

fn bench(name: &str, source: &ShellSource, runs: usize, steps: usize) -> Result<(), String> {
    let mut times = Vec::with_capacity(runs);
    let mut shell = AeroShell::scan(source).map_err(|e| e.to_string())?;
    for _ in 0..runs {
        let start = Instant::now();
        shell = AeroShell::scan(black_box(source)).map_err(|e| e.to_string())?;
        times.push(start.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(f64::total_cmp);
    let patches = shell.patches().len();
    println!(
        "{name}: {} triangles, {patches} patches, {} sections; scan median {:.3} ms, fastest {:.3} ms",
        source.triangle_count(),
        shell.sections().len(),
        times[runs / 2],
        times[0],
    );
    let environment = AeroEnvironment::default();
    let mut sum = Vec3::ZERO;
    let start = Instant::now();
    for step in 0..steps {
        let change = (step % 64) as f32 * 0.1;
        let motion = Kinematics {
            center_of_mass: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            linear_velocity: Vec3::new(change, -change, -50.0),
            angular_velocity: Vec3::new(0.2, change, 0.1),
        };
        sum += shell_loads(black_box(&shell), &motion, &environment, Vec3::ZERO).force;
    }
    let step = start.elapsed().as_secs_f64() / steps as f64;
    black_box(sum);
    println!(
        "{name}: load step {:.3} us, {:.1} ns per patch",
        step * 1e6,
        step * 1e9 / patches as f64
    );
    Ok(())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runs = option(&args, "--runs", 50)?;
    let steps = option(&args, "--steps", 100_000)?;
    let (positions, indices) = support::sphere(1.0, 50, 51);
    let mut ball = ShellSource::new();
    ball.add_triangles(&positions, &indices)
        .map_err(|e| e.to_string())?;
    bench("sphere", &ball, runs, steps)?;
    bench(
        "aircraft",
        &support::boxes(&support::aircraft_parts()),
        runs,
        steps,
    )
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("aero_shell: {message}");
            ExitCode::from(2)
        }
    }
}
