// SPDX-License-Identifier: MIT-0
//! Runs the lockstep toy headless for `--steps N` steps (default 600) with `--sparkles K` presentation
//! entities a frame (default 0) and prints the newest desync row: two runs with different sparkles
//! print the same words.

use std::process::ExitCode;

use regia::framework::desync_hash::desync_rows;

fn arg(args: &[String], name: &str, default: u32) -> Result<u32, String> {
    match args.iter().position(|a| a == name) {
        None => Ok(default),
        Some(at) => args
            .get(at + 1)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("{name} needs a whole number")),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (steps, sparkles) = match (arg(&args, "--steps", 600), arg(&args, "--sparkles", 0)) {
        (Ok(steps), Ok(sparkles)) => (steps, sparkles),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("lockstep_toy: {e}");
            return ExitCode::from(2);
        }
    };
    let mut app = match lockstep_toy::headless_app(sparkles, sparkles) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("lockstep_toy: {e}");
            return ExitCode::FAILURE;
        }
    };
    app.finish_plugins();
    for _ in 0..steps {
        app.update();
    }
    let Some(rows) = desync_rows(app.world(), None, 1) else {
        eprintln!("lockstep_toy: no desync hash");
        return ExitCode::FAILURE;
    };
    let words: Vec<String> = rows
        .rows
        .last()
        .map(|row| row.words.iter().map(|w| format!("{w:016x}")).collect())
        .unwrap_or_default();
    println!(
        "lockstep_toy step {} {}",
        rows.newest.unwrap_or(0),
        words
            .iter()
            .zip(rows.systems)
            .map(|(w, s)| format!("{s}={w}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    ExitCode::SUCCESS
}
