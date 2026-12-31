// SPDX-License-Identifier: MIT-0
//! Command line of the many-unit benchmark; see [`army_bench::config::USAGE`].

use std::process::ExitCode;

use army_bench::census::split_census;
use army_bench::config::USAGE;
use army_bench::{ArmyConfig, Mode, Outcome, measure, order, render, run_headless};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let (census, args) = split_census(args);
    let result = ArmyConfig::parse(args.clone())
        .map_err(|e| format!("{e}\n\n{USAGE}"))
        .and_then(|config| {
            if census {
                let text = army_bench::census::run(&config)?;
                print!("{text}");
                Ok(())
            } else if config.check_order {
                check_order(&args, &config)
            } else {
                run(&config)
            }
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("army_bench: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(config: &ArmyConfig) -> Result<(), String> {
    if !measure::install_subscriber() {
        eprintln!("army_bench: another tracing subscriber is active; no span timings");
    }
    match config.mode {
        Mode::Headless => {
            let outcome = run_headless(config, |tick, hash| {
                println!("army-bench hash tick={tick} {hash:016x}")
            })?;
            report(config, &outcome)
        }
        Mode::Offscreen => report(config, &render::run_offscreen(config)?),
        Mode::Windowed => render::run_windowed(config, report),
    }
}

/// Runs the same battle at serial, 1, 2, 4 and 8 workers and compares the services' digests.
fn check_order(args: &[String], config: &ArmyConfig) -> Result<(), String> {
    let (report, pass) = order::check(args, config)?;
    println!("{report}");
    if pass {
        Ok(())
    } else {
        Err("the order checks failed".to_owned())
    }
}

fn report(config: &ArmyConfig, outcome: &Outcome) -> Result<(), String> {
    println!("{}", outcome.recorder.text());
    let json = outcome.json(config);
    println!("{json}");
    if let Some(windows) = &outcome.contract {
        println!("{}", windows.text(config.units));
    }
    outcome.write_digests(config)?;
    outcome.write_frame_rows(config)?;
    outcome.write_ai_rows(config)?;
    println!("{}", outcome.line(config));
    if let Some(path) = &config.json {
        std::fs::write(path, format!("{json:#}\n")).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}
