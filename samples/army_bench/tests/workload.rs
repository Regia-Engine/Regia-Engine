// SPDX-License-Identifier: MIT-0
//! The headless workload: repeatable, and every part of it really runs.

use army_bench::{ArmyConfig, Mode, Outcome, run_headless};

fn run(edit: impl FnOnce(&mut ArmyConfig)) -> (Outcome, Vec<(usize, u64)>) {
    let mut config = ArmyConfig {
        mode: Mode::Headless,
        units: 40,
        lua_vms: 4,
        clients: 2,
        ticks: 300,
        warmup: 100,
        hash: true,
        ..ArmyConfig::default()
    };
    edit(&mut config);
    let mut hashes = Vec::new();
    let outcome = run_headless(&config, |tick, hash| hashes.push((tick, hash))).expect("the bench runs");
    (outcome, hashes)
}

#[test]
fn the_same_settings_give_the_same_hashes() {
    let (first, a) = run(|_| {});
    let (second, b) = run(|_| {});
    assert_eq!(a.len(), 4);
    assert_eq!(a, b);
    assert_eq!(first.counters, second.counters);
    let (_, other_seed) = run(|c| c.seed = 2);
    assert_ne!(a, other_seed);
}

#[test]
fn every_part_of_the_tick_does_work() {
    let (outcome, _) = run(|_| {});
    let c = outcome.counters;
    assert_eq!(c.ticks, 400, "one simulation tick per frame");
    // Each mod orders each of its units every tick, from the first or second tick on.
    assert!(c.orders >= 398 * 40, "{c:?}");
    assert!(
        c.nearest_hits >= 398 * 40,
        "every unit has an enemy in range: {c:?}"
    );
    assert!(c.cone_hits > 0 && c.rays > 0 && c.blocked > 0, "{c:?}");
    assert!(c.shots > 0, "{c:?}");
    assert!(outcome.net_bytes > 0);
    assert!(
        outcome.voices.0 > 0,
        "voices play at the end: {:?}",
        outcome.voices
    );
}

#[test]
fn interest_management_sends_fewer_bytes() {
    // Snapshots are the only thing that differs, so the battle itself stays the same.
    let (all, hashes) = run(|_| {});
    let (near, near_hashes) = run(|c| c.interest = true);
    assert!(
        near.net_bytes < all.net_bytes,
        "{} vs {}",
        near.net_bytes,
        all.net_bytes
    );
    assert_eq!(hashes, near_hashes);
}

#[test]
fn parts_can_be_left_out() {
    let (outcome, _) = run(|c| {
        c.lua_vms = 0;
        c.clients = 0;
    });
    assert_eq!((outcome.counters.orders, outcome.net_bytes), (0, 0));
    assert!(outcome.counters.shots > 0);
}

#[test]
fn the_contract_battle_has_groups_defenders_and_shots_in_flight() {
    let (outcome, _) = run(|c| {
        *c = ArmyConfig {
            mode: Mode::Headless,
            ticks: 400,
            warmup: 200,
            hash: true,
            ..c.clone().contract(48)
        };
    });
    let windows = outcome
        .contract
        .as_ref()
        .expect("contract runs keep windows")
        .windows(48);
    assert_eq!(windows.len(), 2);
    for w in &windows {
        // Eight groups of four static defenders join the 48 craft as physics bodies.
        assert!(w.bodies >= 48 + 32, "{w:?}");
        assert!(w.live_craft.max <= 48.0, "{w:?}");
        assert!(w.live_craft.mean > 0.0, "{w:?}");
        assert!(w.in_flight.max > 0.0, "shots stay in flight: {w:?}");
        assert!(w.queries.mean > 0.0 && w.candidates.mean > 0.0, "{w:?}");
        assert!(w.terrain_probes.mean > 0.0, "{w:?}");
        assert!(w.script_queries.mean > 0.0, "{w:?}");
    }
    assert_eq!(windows[0].end_tick, 400);
    assert_eq!(windows[1].end_tick, 600);
    let (again, _) = run(|c| {
        *c = ArmyConfig {
            mode: Mode::Headless,
            ticks: 400,
            warmup: 200,
            hash: true,
            ..c.clone().contract(48)
        };
    });
    let hashes = |o: &Outcome| {
        o.contract
            .as_ref()
            .map(|c| c.windows(48).iter().map(|w| w.hash).collect::<Vec<_>>())
    };
    assert_eq!(hashes(&outcome), hashes(&again));
}

#[test]
fn multi_vm_contract_keeps_the_single_vm_hash_and_all_mods_active() {
    let base = |vms: usize, parallel: bool| {
        run(|c| {
            *c = ArmyConfig {
                mode: Mode::Headless,
                lua_vms: vms,
                lua_parallel: parallel,
                warmup: 30,
                ticks: 60,
                ..c.clone().contract(48)
            };
        })
        .0
    };
    let one = base(1, false);
    let four_serial = base(4, false);
    let fourteen_parallel = base(14, true);

    assert_eq!(four_serial.hash, one.hash, "4 serial VMs must match 1 VM");
    assert_eq!(
        fourteen_parallel.hash, one.hash,
        "14 parallel VMs must match 1 VM"
    );
    assert_eq!(four_serial.counters.orders, one.counters.orders);
    assert_eq!(fourteen_parallel.counters.orders, one.counters.orders);

    // Check directly that all 14 mods stay active and opt into parallel_tick.
    let config = ArmyConfig {
        mode: Mode::Headless,
        lua_vms: 14,
        lua_parallel: true,
        warmup: 0,
        ticks: 10,
        ..ArmyConfig::default().contract(48)
    };
    let mut app = army_bench::headless_app(&config).expect("app builds");
    app.finish_plugins();
    for _ in 0..10 {
        app.update();
    }
    let mods = app.world().resource::<regia_script_lua::LuaMods>();
    assert_eq!(mods.iter().count(), 14);
    for module in mods.iter() {
        assert!(module.is_active(), "{}: {:?}", module.id(), module.status());
        assert!(
            module.parallel_tick(),
            "{} should opt into parallel_tick",
            module.id()
        );
    }
}
