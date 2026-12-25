// SPDX-License-Identifier: MPL-2.0
//! Runs the parallel engine service contract benches and prints one table (or JSON rows).
//!
//! ```text
//! perf_contract [--units 200,400] [--workers N] [--ticks 60] [--warmup 10]
//!               [--only scheduler,spatial,...] [--seed N] [--json]
//! ```
//!
//! Exits 1 when any service's parallel output differs from its serial reference, 2 on a usage or
//! setup error.

use std::process::ExitCode;

use regia_perf_contract::{Row, RunOptions, Service, Shape, run, table};

/// Parsed command line.
struct Args {
    units: Vec<usize>,
    /// Compute pool threads to ask for.
    workers: usize,
    options: RunOptions,
    only: Vec<Service>,
    json: bool,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let default_workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut out = Args {
        units: vec![200, 400],
        workers: default_workers,
        options: RunOptions::default(),
        only: Service::ALL.to_vec(),
        json: false,
    };
    while let Some(flag) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--units" => {
                out.units = value("--units")?
                    .split(',')
                    .map(|s| s.trim().parse::<usize>().map_err(|e| format!("--units {s}: {e}")))
                    .collect::<Result<_, _>>()?;
            }
            "--workers" => out.workers = number(&value("--workers")?, "--workers")?,
            "--ticks" => out.options.ticks = number(&value("--ticks")?, "--ticks")?,
            "--warmup" => out.options.warmup = number(&value("--warmup")?, "--warmup")?,
            "--seed" => out.options.seed = number(&value("--seed")?, "--seed")?,
            "--only" => {
                out.only = value("--only")?
                    .split(',')
                    .map(|s| {
                        Service::from_id(s.trim()).ok_or_else(|| {
                            let ids: Vec<&str> = Service::ALL.iter().map(|s| s.id()).collect();
                            format!("unknown service {s:?} (one of {})", ids.join(", "))
                        })
                    })
                    .collect::<Result<_, _>>()?;
            }
            "--json" => out.json = true,
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if out.workers == 0 || out.options.ticks == 0 {
        return Err("--workers and --ticks must be at least 1".into());
    }
    out.options.workers = out.workers;
    Ok(out)
}

fn number<T: std::str::FromStr>(s: &str, name: &str) -> Result<T, String>
where
    T::Err: std::fmt::Display,
{
    s.parse().map_err(|e| format!("{name} {s}: {e}"))
}

const USAGE: &str = "usage: perf_contract [--units 200,400] [--workers N] [--ticks 60] [--warmup 10] \
[--only scheduler,spatial,collision,lua,draw-list,transforms,audio,vfx,snapshot] [--seed N] [--json]";

fn main() -> ExitCode {
    let mut args = match parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("perf_contract: {e}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let sizes = regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(args.workers),
        ..Default::default()
    });
    // Chunks are sized for the pool that actually runs them.
    args.options.workers = sizes.compute;
    let mut rows: Vec<Row> = Vec::new();
    for &units in &args.units {
        let shape = Shape::for_units(units);
        for &service in &args.only {
            match run(service, &shape, args.options) {
                Ok(row) => rows.push(row),
                Err(e) => {
                    eprintln!("perf_contract: {} at {units} units: {e}", service.id());
                    return ExitCode::from(2);
                }
            }
        }
    }
    if args.json {
        match serde_json::to_string_pretty(&rows) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("perf_contract: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        print!("{}", table(&rows));
    }
    if rows.iter().all(|r| r.parity) {
        ExitCode::SUCCESS
    } else {
        eprintln!("perf_contract: parallel output differs from the serial reference");
        ExitCode::from(1)
    }
}
