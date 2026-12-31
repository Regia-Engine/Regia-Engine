// SPDX-License-Identifier: MPL-2.0
//! Lua mods hosted by a game that owns its simulation (ADR-16218): a `Vec`-backed world with no
//! ECS (`examples/support/match_world.rs`), eight player mods that tick in parallel and a serial
//! referee that spawns and despawns. Builds and passes with `--no-default-features --features lua51`.

#[path = "../examples/support/match_world.rs"]
mod match_world;

use match_world::{Calls, MatchWorld, Steer, match_host, mod_files, tick, vehicle_name};
use regia_core::math::Vec3;
use regia_script_lua::{LuaLimits, LuaMods, ScriptValue};

const TICKS: usize = 40;

/// The world hash after `TICKS` ticks; `workers` `None` ticks every mod serially.
fn play(calls: Calls, steer: Steer, workers: Option<usize>) -> String {
    let mut world = MatchWorld::new();
    let mut host = match_host(&mut world, calls, steer, workers).expect("the match mods load");
    for _ in 0..TICKS {
        tick(&mut host, &mut world).expect("the snapshot publishes");
    }
    for module in host.iter() {
        assert!(module.is_active(), "{}: {:?}", module.id(), module.status());
    }
    let hits = host
        .globals("referee", None, 100)
        .expect("the referee is loaded")
        .into_iter()
        .find(|g| g.key == "hits")
        .and_then(|g| g.value);
    format!("{} hits {hits:?} entities {}", world.hash(), world.len())
}

#[test]
fn the_match_world_hash_is_the_same_serial_and_parallel() {
    // Dodging players read every vehicle and every shell, but move by the referee's shells and
    // their own vehicles only: no player reads another player's write of the tick.
    let serial = play(Calls::Batch, Steer::Dodge, None);
    for workers in [1, 2, 4, 8] {
        assert_eq!(
            play(Calls::Batch, Steer::Dodge, Some(workers)),
            serial,
            "{workers} workers"
        );
    }
    // The handle calls do the same reads and writes one entity at a time.
    assert_eq!(play(Calls::Handle, Steer::Dodge, Some(4)), serial);
}

#[test]
fn the_match_does_not_depend_on_the_worker_count() {
    // Chasing players read each other's vehicles, so a parallel tick is not a serial one; it is
    // the same tick at every thread count.
    let one = play(Calls::Batch, Steer::Chase, Some(1));
    for workers in [2, 4, 8] {
        assert_eq!(
            play(Calls::Batch, Steer::Chase, Some(workers)),
            one,
            "{workers} workers"
        );
    }
    assert_eq!(play(Calls::Handle, Steer::Chase, Some(8)), one);
}

#[test]
fn the_referee_spawns_and_despawns_shells() {
    let mut world = MatchWorld::new();
    let mut host = match_host(&mut world, Calls::Batch, Steer::Chase, Some(4)).expect("loads");
    let vehicles = world.len();
    tick(&mut host, &mut world).expect("publishes");
    assert_eq!(world.count_named("shell"), match_world::SHELLS);
    let first = world.named("shell");
    for _ in 0..match_world::SHELL_LIFE + 1 {
        tick(&mut host, &mut world).expect("publishes");
    }
    // Every shell of the first volley is gone; as many fly, some in reused slots.
    assert_eq!(world.count_named("shell"), match_world::SHELLS);
    assert_eq!(world.len(), vehicles + match_world::SHELLS);
    let now = world.named("shell");
    assert!(first.iter().all(|old| !now.contains(old)));
}

/// ADR-16075: the mods of a group read the world as it was when the group started. Player 2 reads
/// a vehicle player 1 moves in the same tick and sees the old position; the next tick shows the
/// move. Ticked serially, it sees the move at once.
#[test]
fn a_player_does_not_see_another_players_write_of_the_same_tick() {
    let moved = vehicle_name(1, 1);
    let write = format!(
        "local e\nfunction on_start() e = regia.find('{moved}') end\n\
         function on_tick() e:set_position(regia.vec3(999, 0, 0)) end"
    );
    let read = format!(
        "local e\nsaw = 0\nfunction on_start() e = regia.find('{moved}') end\n\
         function on_tick() saw = e:position().x end"
    );
    let saw = |host: &LuaMods| {
        host.globals("player2", None, 100)
            .expect("loaded")
            .into_iter()
            .find(|g| g.key == "saw")
            .and_then(|g| g.value)
    };
    for parallel in [true, false] {
        let mut world = MatchWorld::new();
        let start = world.position_of(&moved).expect("the vehicle exists");
        let target = Vec3::new(999.0, 0.0, 0.0);
        let mut host = LuaMods::new(
            7,
            LuaLimits {
                max_call_millis: 600_000,
                ..LuaLimits::default()
            },
        );
        host.load(mod_files("player1", true, "", &write), &mut world)
            .expect("loads");
        host.load(mod_files("player2", true, "", &read), &mut world)
            .expect("loads");
        host.set_parallel_ticks(parallel);
        host.set_tick_workers(2);
        host.call_tick(&mut world, match_world::DT);
        assert_eq!(world.position_of(&moved), Some(target));
        let first = if parallel { f64::from(start.x) } else { 999.0 };
        assert_eq!(
            saw(&host),
            Some(ScriptValue::Number(first)),
            "parallel {parallel}"
        );
        assert_eq!(host.tick_times().parallel_mods, if parallel { 2 } else { 0 });
        host.call_tick(&mut world, match_world::DT);
        assert_eq!(
            saw(&host),
            Some(ScriptValue::Number(999.0)),
            "parallel {parallel}"
        );
    }
}
