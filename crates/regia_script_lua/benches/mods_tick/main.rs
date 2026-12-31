// SPDX-License-Identifier: MPL-2.0
//! Cost of one fixed tick of 14 Lua mods with 15 to 30 units each, and what one host call costs;
//! then a match in a game-owned world (no ECS): 8 player mods of 25 vehicles that tick in
//! parallel and a serial referee that spawns and despawns about 100 shells.
//!
//! `cargo bench -p regia_script_lua --bench mods_tick` prints medians. Without `--bench` (as under
//! `cargo test --benches`) every case runs a few ticks, so the scripts stay valid. Without the
//! `ecs` feature only the match runs.

#[path = "../../examples/support/match_world.rs"]
mod match_world;

use std::time::Instant;

use match_world::{Calls, MatchWorld, PLAYERS, SHELLS, Steer, UNITS, match_host};
#[cfg(feature = "ecs")]
use regia_app::prelude::*;
#[cfg(feature = "ecs")]
use regia_core::math::Vec3;
#[cfg(feature = "ecs")]
use regia_scene::Transform;
#[cfg(feature = "ecs")]
use regia_scene::components::Name;
#[cfg(feature = "ecs")]
use regia_script_lua::{LuaLimits, LuaMods, LuaModsPlugin, ModFiles};

#[cfg(feature = "ecs")]
const MODS: usize = 14;
#[cfg(feature = "ecs")]
const DT: f64 = 1.0 / 60.0;

#[cfg(feature = "ecs")]
fn files(id: &str, main: &str) -> ModFiles {
    let manifest = format!(
        r#"(format_version: 2, id: "{id}", name: "{id}", version: "1.0.0", entry: "main.lua", api_version: 1, parallel_tick: true)"#
    );
    ModFiles::from_map([
        ("luamod.ron".to_owned(), manifest),
        ("main.lua".to_owned(), main.to_owned()),
    ])
}

#[cfg(feature = "ecs")]
/// Units of mod `lane`: 15 to 30, spread evenly over the mods.
fn units(lane: usize) -> usize {
    15 + lane * 15 / (MODS - 1)
}

#[cfg(feature = "ecs")]
fn unit_mods(source: &str) -> Vec<ModFiles> {
    (0..MODS)
        .map(|lane| {
            let head = format!(
                "local COUNT, LANE, NEAR, THINK = {}, {lane}, 8, 60\n",
                units(lane)
            );
            files(&format!("mod{lane:02}"), &(head + source))
        })
        .collect()
}

#[cfg(feature = "ecs")]
/// An app with `mods`; `workers` is `None` for one mod after the other.
fn app(mods: Vec<ModFiles>, workers: Option<usize>) -> App {
    let mut app = App::new();
    for k in 1..=8 {
        let at = Vec3::new(k as f32 * 12.0, 0.0, k as f32 * 9.0);
        app.world_mut()
            .spawn((Name::new(format!("mark{k}")), Transform::from_translation(at)));
    }
    let limits = LuaLimits {
        instruction_budget: 50_000_000,
        ..LuaLimits::default()
    };
    app.add_plugins(
        LuaModsPlugin::new(mods)
            .with_seed(7)
            .with_limits(limits)
            .with_parallel_ticks(workers.is_some())
            .with_tick_workers(workers.unwrap_or(0)),
    );
    app.world_mut().run_schedule(Startup);
    app
}

#[cfg(feature = "ecs")]
/// Median milliseconds of one `FixedUpdate` over `ticks` ticks, after a warm-up.
fn tick_ms(app: &mut App, ticks: usize) -> f64 {
    for _ in 0..ticks / 4 {
        app.world_mut().run_schedule(FixedUpdate);
    }
    let mut samples: Vec<f64> = (0..ticks)
        .map(|_| {
            let start = Instant::now();
            app.world_mut().run_schedule(FixedUpdate);
            start.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    for module in app.world().resource::<LuaMods>().iter() {
        assert!(module.is_active(), "{}: {:?}", module.id(), module.status());
    }
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

#[cfg(feature = "ecs")]
/// Nanoseconds one run of `body` costs in a loop, less the empty loop.
fn op_ns(body: &str, ticks: usize) -> f64 {
    const LOOPS: usize = 2000;
    let run = |body: &str| {
        let source = format!(
            "local e, t, v = nil, {{}}, regia.vec3(1, 2, 3)\n\
             regia.component(\"stat\", {{ props = {{ hp = {{ type = \"number\", default = 5 }} }} }})\n\
             function on_start() e = regia.spawn(\"probe\", v) e:add(\"stat\") end\n\
             function on_tick(dt) local e, v = e, v for i = 1, {LOOPS} do {body} end end"
        );
        tick_ms(&mut app(vec![files("probe", &source)], None), ticks)
    };
    (run(body) - run("")) * 1e6 / LOOPS as f64
}

/// Median and 95th percentile milliseconds of one match tick (snapshot publish plus every
/// `on_tick`) over `ticks` ticks, after a warm-up; then the last tick's summed mod time.
fn match_ms(calls: Calls, workers: Option<usize>, ticks: usize) -> (f64, f64, f64) {
    let mut world = MatchWorld::new();
    let mut host = match match_host(&mut world, calls, Steer::Chase, workers) {
        Ok(host) => host,
        Err(e) => panic!("the match mods load: {e}"),
    };
    let mut play = |host: &mut regia_script_lua::LuaMods| {
        if let Err(e) = match_world::tick(host, &mut world) {
            panic!("the snapshot publishes: {e}");
        }
    };
    for _ in 0..ticks / 4 {
        play(&mut host);
    }
    let mut samples: Vec<f64> = (0..ticks)
        .map(|_| {
            let start = Instant::now();
            play(&mut host);
            start.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    for module in host.iter() {
        assert!(module.is_active(), "{}: {:?}", module.id(), module.status());
    }
    samples.sort_by(f64::total_cmp);
    let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)];
    (samples[samples.len() / 2], p95, host.tick_times().mods_ms)
}

fn main() {
    let full = std::env::args().any(|arg| arg == "--bench");
    // `cargo bench --bench mods_tick -- "units serial"` runs the cases whose name holds the text.
    let only = std::env::args().skip(1).find(|arg| !arg.starts_with('-'));
    let runs = |name: &str| only.as_ref().is_none_or(|only| name.contains(only.as_str()));
    #[cfg(feature = "ecs")]
    ecs_cases(full, &runs);

    let ticks = if full { 400 } else { 4 };
    println!(
        "match (game-owned world): {PLAYERS} parallel players x {UNITS} vehicles, serial referee, ~{SHELLS} shells, \
         median / p95 of {ticks} ticks"
    );
    for calls in [Calls::Batch, Calls::Handle] {
        for workers in [None, Some(2), Some(4), Some(8)] {
            let kind = match calls {
                Calls::Batch => "batch",
                Calls::Handle => "handle",
            };
            let mode = workers.map_or("serial".to_owned(), |n| format!("{n} workers"));
            let name = format!("match {kind} {mode}");
            if !runs(&name) {
                continue;
            }
            let (median, p95, mods) = match_ms(calls, workers, ticks);
            println!("{name:<28}{median:8.3} ms median {p95:8.3} ms p95   last tick: mods {mods:.3} ms");
        }
    }
}

/// The 14-mod ECS cases and the cost of single host calls.
#[cfg(feature = "ecs")]
fn ecs_cases(full: bool, runs: &dyn Fn(&str) -> bool) {
    let ticks = if full { 400 } else { 4 };
    let total: usize = (0..MODS).map(units).sum();
    println!("{MODS} mods, {total} units, dt {DT:.4}, median of {ticks} ticks");

    for (name, source) in [
        ("empty on_tick", "function on_tick(dt) end"),
        ("units", include_str!("units.lua")),
        ("units, batch calls", include_str!("units_batch.lua")),
    ] {
        for workers in [None, Some(1), Some(2), Some(4), Some(8), Some(MODS)] {
            let mode = workers.map_or("serial".to_owned(), |n| format!("{n} workers"));
            if !runs(&format!("{name} {mode}")) {
                continue;
            }
            let mut app = app(unit_mods(source), workers);
            let ms = tick_ms(&mut app, ticks);
            let times = app.world().resource::<LuaMods>().tick_times();
            println!(
                "{name:<20}{mode:<11}{ms:8.3} ms {:8.2} us per unit   last tick: mods {:.3} ms, apply {:.3} ms",
                ms * 1e3 / total as f64,
                times.mods_ms,
                times.apply_ms
            );
        }
    }

    let ticks = if full { 60 } else { 2 };
    for (name, body) in [
        ("e:position()", "local p = e:position()"),
        ("e:set_position(v)", "e:set_position(v)"),
        ("e:alive()", "local a = e:alive()"),
        ("e:name()", "local n = e:name()"),
        ("e:props(stat)", "local p = e:props(\"stat\")"),
        ("e:set_prop(stat, hp)", "e:set_prop(\"stat\", \"hp\", i)"),
        ("regia.find(probe)", "local f = regia.find(\"probe\")"),
        ("regia.vec3(x, y, z)", "local q = regia.vec3(i, 2, 3)"),
        ("v + v", "local q = v + v"),
        ("v:length()", "local q = v:length()"),
        ("v.x", "local q = v.x"),
        ("math.random()", "local q = math.random()"),
        ("Lua: t[1] = i * 3", "t[1] = i * 3"),
    ] {
        if runs(name) {
            println!("{name:<22}{:8.1} ns", op_ns(body, ticks));
        }
    }
}
