// SPDX-License-Identifier: MPL-2.0
//! Time the whole Strict crowd step on the 900-body mixed crowd (ADR-14209) and print per-tick
//! percentiles: `cargo run --release -p regia_phys_core --example broadphase_scale -- [ticks]
//! [entities] [--warmup N] [--verify] [--line-ms MS] [--slow N]`.
//!
//! Prints the whole step (`step`: steer, recycle, integrate, broadphase and contact resolve) and, on a
//! copy of the same bodies with its own grid, the broadphase pass alone (`pairs`). `--verify` steps a
//! second crowd with the all-pairs oracle beside it and fails on the first tick whose state hash
//! differs. `--line-ms` (default 5.0) is the p99 line: the process exits 1 when the step's p99 is
//! above it. `--slow N` lists the N slowest ticks with their tick index and broadphase counters, which
//! tells an algorithmic spike (it repeats with the crowd's recycle period and its counters jump) from
//! the host preempting the process (it lands on random ticks with ordinary counters). Defaults: 3600 ticks (one minute at 60 Hz) after 120 warm-up ticks, 900 bodies.

// A host-side timing probe, never sim code: it reads its arguments and the clock (ADR-8367).
#![expect(
    clippy::disallowed_methods,
    reason = "timing probe: command-line arguments and Instant::now, outside any sim tick (ADR-8367)"
)]

use std::process::ExitCode;
use std::time::Instant;

use regia_phys_core::broadphase::{Broadphase, DetBroadphase};
use regia_phys_core::crowd::{CrowdConfig, MixedCrowd};
use regia_phys_core::{Mode, StateHash};

fn percentile(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[rank] as f64 / 1.0e6
}

fn summary(name: &str, mut ns: Vec<u64>) -> f64 {
    ns.sort_unstable();
    let p99 = percentile(&ns, 0.99);
    println!(
        "{name}: p50 {:.3} ms  p99 {:.3} ms  max {:.3} ms  ({} ticks)",
        percentile(&ns, 0.5),
        p99,
        percentile(&ns, 1.0),
        ns.len()
    );
    p99
}

fn main() -> ExitCode {
    let mut ticks = 3600_u32;
    let mut entities = 900_u16;
    let mut warmup = 120_u32;
    let mut verify = false;
    let mut line_ms = 5.0_f64;
    let mut slow = 0_usize;
    let mut positional = 0;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let parsed = match arg.as_str() {
            "--verify" => {
                verify = true;
                Some(())
            }
            "--warmup" => args.next().and_then(|v| v.parse().ok()).map(|v| warmup = v),
            "--line-ms" => args.next().and_then(|v| v.parse().ok()).map(|v| line_ms = v),
            "--slow" => args.next().and_then(|v| v.parse().ok()).map(|v| slow = v),
            other if positional == 0 => other.parse().ok().map(|v| ticks = v),
            other if positional == 1 => other.parse().ok().map(|v| entities = v),
            _ => None,
        };
        if parsed.is_none() {
            eprintln!("broadphase_scale: bad argument {arg:?}");
            return ExitCode::from(2);
        }
        if !arg.starts_with("--") {
            positional += 1;
        }
    }
    let config = CrowdConfig {
        entities,
        players: CrowdConfig::default().players.min(entities),
        ..CrowdConfig::default()
    };
    let Ok(mut crowd) = MixedCrowd::new(config) else {
        eprintln!("broadphase_scale: config out of range: {config:?}");
        return ExitCode::from(2);
    };
    let mut oracle = verify.then(|| crowd.clone());
    let _fp = Mode::Strict.enter_step();
    let mut probe = DetBroadphase::new(config.broadphase());
    let mut copy = Vec::with_capacity(usize::from(entities));
    let mut pairs = Vec::new();
    let mut step_ns = Vec::with_capacity(ticks as usize);
    let mut pass_ns = Vec::with_capacity(ticks as usize);
    let mut per_tick = Vec::with_capacity(if slow > 0 { ticks as usize } else { 0 });
    let mut candidates = 0_u64;
    let mut contacts = 0_u64;
    for t in 0..warmup + ticks {
        let start = Instant::now();
        crowd.step();
        let step = start.elapsed().as_nanos() as u64;
        copy.clear();
        copy.extend_from_slice(crowd.bodies());
        let start = Instant::now();
        probe.pairs(&mut copy, &mut pairs);
        let pass = start.elapsed().as_nanos() as u64;
        if let Some(o) = oracle.as_mut() {
            o.step_reference();
            if o.state_hash() != crowd.state_hash() {
                eprintln!("broadphase_scale: grid and oracle diverged at tick {t}");
                return ExitCode::FAILURE;
            }
        }
        if t >= warmup {
            step_ns.push(step);
            if slow > 0 {
                per_tick.push((step, pass, crowd.tick(), crowd.grid_stats()));
            }
            pass_ns.push(pass);
            candidates += crowd.grid_stats().candidates;
            contacts += crowd.grid_stats().contacts;
        }
    }
    let stats = crowd.grid_stats();
    println!(
        "crowd: {} bodies ({} large, {} outliers), {} cells, {:.0} candidates and {:.0} contacts per tick",
        stats.bodies,
        stats.large,
        stats.outliers,
        stats.cells,
        candidates as f64 / f64::from(ticks.max(1)),
        contacts as f64 / f64::from(ticks.max(1)),
    );
    let p99 = summary("step", step_ns);
    summary("pairs", pass_ns);
    per_tick.sort_unstable_by_key(|row| std::cmp::Reverse(row.0));
    for (step, pass, tick, s) in per_tick.iter().take(slow) {
        println!(
            "slow: tick {tick} (mod {}) step {:.3} ms pairs {:.3} ms candidates {} contacts {} regathers {} cell moves {}",
            tick % config.recycle_interval,
            *step as f64 / 1.0e6,
            *pass as f64 / 1.0e6,
            s.candidates,
            s.contacts,
            s.regathers,
            s.cell_moves
        );
    }
    println!("hash {:016x} at tick {}", crowd.state_hash(), crowd.tick());
    if verify {
        println!("verify: oracle matched every tick");
    }
    if p99 > line_ms {
        println!("FAIL: step p99 {p99:.3} ms above the {line_ms} ms line");
        return ExitCode::FAILURE;
    }
    println!("OK: step p99 {p99:.3} ms within the {line_ms} ms line");
    ExitCode::SUCCESS
}
