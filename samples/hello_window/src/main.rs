// SPDX-License-Identifier: MIT-0
//! Desktop entry point of `hello_window`.
//!
//! Flags for automated runs: `--exit-after-frames N`, `--simulate-suspend-every N` (exercise surface
//! teardown and recreation the way Android suspend does), `--device-loss-probe N` (destroy the render
//! device at frame N and check the window recovers on a new one, [`hello_window::device_loss_probe`]).

#[cfg(not(target_arch = "wasm32"))]
use std::process::ExitCode;

#[cfg(not(target_arch = "wasm32"))]
use hello_window::{ExitAfterFrames, HelloWindow};
#[cfg(not(target_arch = "wasm32"))]
use regia::prelude::*;

#[cfg(not(target_arch = "wasm32"))]
fn flag(args: &[String], name: &str) -> Result<Option<u64>, String> {
    match args.iter().position(|a| a == name) {
        None => Ok(None),
        Some(i) => match args.get(i + 1).map(|v| v.parse::<u64>()) {
            Some(Ok(n)) => Ok(Some(n)),
            _ => Err(format!("{name} needs a number")),
        },
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let (exit_after, suspend_every, loss_probe) = match (
        flag(&args, "--exit-after-frames"),
        flag(&args, "--simulate-suspend-every"),
        flag(&args, "--device-loss-probe"),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            eprintln!("hello_window: {e}");
            return ExitCode::from(2);
        }
    };
    let exit = regia::run_with(HelloWindow, move |app| {
        app.insert_resource(WindowSettings {
            window: Window {
                title: "Regia Engine - hello_window".into(),
                ..Default::default()
            },
        });
        app.insert_resource(RunnerSettings {
            simulate_suspend_every: suspend_every,
        });
        // Advertise the agent endpoint in this sample's project folder
        // (`regia agent call --project samples/hello_window ...`).
        app.insert_resource(regia::agent::AgentSettings {
            project_dir: sample_project_dir(),
        });
        if let Some(n) = exit_after {
            app.insert_resource(ExitAfterFrames(n));
        }
        if let Some(n) = loss_probe {
            hello_window::device_loss_probe::enable(app, n);
        }
    });
    match exit {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}

/// This sample's project directory, resolved when the program runs (ADR-10354, ADR-10606).
///
/// `cargo run` exports `CARGO_MANIFEST_DIR` at runtime. A bare binary finds
/// `samples/hello_window/Cargo.toml` by walking up from the executable. A packaged game
/// finds neither and returns `None`, so the agent endpoint falls back to its own resolution.
#[cfg(not(target_arch = "wasm32"))]
fn sample_project_dir() -> Option<std::path::PathBuf> {
    regia::core::manifest_dir::sample_manifest_dir("hello_window")
}

#[cfg(target_arch = "wasm32")]
fn main() {}
