// SPDX-License-Identifier: MPL-2.0
//! Lua mods in a game that owns its simulation: no ECS, no app, no plugin.
//!
//! The game keeps its entities in a plain `Vec` (`support/match_world.rs`) and implements
//! `ModWorld` (what a serial mod calls) and `ModWorldView` (what the mods of a parallel group read
//! at the same time). Eight player mods tick in parallel and move their own 25 vehicles with batch
//! calls; a serial referee fires, moves and despawns about 100 shells. Each fixed tick the game
//! publishes the shells in a snapshot, then calls `LuaMods::call_tick`.
//!
//! ```text
//! cargo run -p regia_script_lua --no-default-features --features lua51 --example game_owned_world
//! ```
//!
//! The match runs twice, at 1 and at 4 workers: the world hashes agree, because the outcome of a
//! tick does not depend on the number of threads (ADR-16075).

#[path = "support/match_world.rs"]
mod match_world;

use std::process::ExitCode;
use std::time::Instant;

use match_world::{Calls, MatchWorld, PLAYERS, Steer, UNITS, match_host, tick};
use regia_script_lua::ScriptValue;

const TICKS: usize = 300;

/// Plays `TICKS` ticks at `workers` threads; returns the world hash, the referee's hit count and the
/// median tick in milliseconds.
fn play(workers: usize) -> Result<(String, f64, f64), String> {
    let mut world = MatchWorld::new();
    let mut host = match_host(&mut world, Calls::Batch, Steer::Chase, Some(workers))?;
    let mut samples = Vec::with_capacity(TICKS);
    for _ in 0..TICKS {
        let start = Instant::now();
        tick(&mut host, &mut world)?;
        samples.push(start.elapsed().as_secs_f64() * 1e3);
    }
    for module in host.iter() {
        if !module.is_active() {
            return Err(format!("{} stopped: {:?}", module.id(), module.status()));
        }
    }
    let hits = host
        .globals("referee", None, 100)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|g| g.key == "hits")
        .and_then(|g| g.value);
    let hits = match hits {
        Some(ScriptValue::Number(n)) => n,
        _ => 0.0,
    };
    samples.sort_by(f64::total_cmp);
    let times = host.tick_times();
    println!(
        "{workers} workers: {} entities, last tick: wall {:.3} ms, mods {:.3} ms, apply {:.3} ms, {} mods in parallel",
        world.len(),
        times.wall_ms,
        times.mods_ms,
        times.apply_ms,
        times.parallel_mods
    );
    Ok((world.hash(), hits, samples[samples.len() / 2]))
}

fn main() -> ExitCode {
    println!("{PLAYERS} players x {UNITS} vehicles, shells from a serial referee, {TICKS} ticks");
    let run = |workers| match play(workers) {
        Ok(result) => Some(result),
        Err(e) => {
            eprintln!("the match failed: {e}");
            None
        }
    };
    let (Some(one), Some(four)) = (run(1), run(4)) else {
        return ExitCode::FAILURE;
    };
    println!(
        "1 worker:  hash {}, {} hits, median tick {:.3} ms",
        one.0, one.1, one.2
    );
    println!(
        "4 workers: hash {}, {} hits, median tick {:.3} ms",
        four.0, four.1, four.2
    );
    if one.0 != four.0 || one.1 != four.1 {
        eprintln!("the outcome depends on the thread count");
        return ExitCode::FAILURE;
    }
    println!("same outcome at 1 and 4 workers");
    ExitCode::SUCCESS
}
