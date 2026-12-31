// SPDX-License-Identifier: MIT-0
//! A short headless battle whose end-state hash is pinned.
//!
//! The full contract run is heavy. This binary is its own process so the serial worker
//! pool is sized before any other test initialises it. The constant is the x86-64 digest.
//! It depends on the last bits of the mass properties and on the vertex order of the convex
//! hull chassis, so a change of the hull builder moves it (ADR-15736).

use army_bench::{ArmyConfig, Mode, Workers, run_headless};

/// 16 units, 2 Lua vms, no net peers, 80 ticks, serial schedules.
#[test]
fn small_headless_battle_state_hash_is_pinned() {
    let config = ArmyConfig {
        mode: Mode::Headless,
        units: 16,
        lua_vms: 2,
        clients: 0,
        ticks: 80,
        warmup: 0,
        hash: true,
        workers: Workers::Serial,
        seed: 1,
        ..ArmyConfig::default()
    };
    let outcome = run_headless(&config, |_tick, _hash| {}).expect("headless battle runs");
    assert_eq!(outcome.counters.ticks, 80, "one tick per update");
    assert_eq!(
        outcome.hash, 0x35b1_a4ac_008a_cc2b,
        "state hash {:016x} drifted from the x86-64 pin",
        outcome.hash
    );
}
