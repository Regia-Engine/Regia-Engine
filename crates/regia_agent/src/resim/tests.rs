// SPDX-License-Identifier: MPL-2.0
//! `sim.resim` through the dispatcher: replays of saved logs from external checkpoints and system rings,
//! refused recordings, and a game step registered in `ResimHooks`.
#![cfg(test)]

use regia_app::prelude::World;
use regia_detsim::arena::{ArenaOrder, ArenaScenario};
use regia_detsim::golden::scenarios::INPUT_LOG_ARENA_LOG;
use regia_detsim::hash::SystemRing;
use regia_detsim::replay::{self, InputLog};
use regia_detsim::state;
use regia_test_utils::{TempDir, write_atomic};
use serde_json::{Value, json};

fn call(world: &mut World, params: Value) -> Result<Value, crate::protocol::RpcError> {
    match crate::call_local(world, "sim.resim", params, None) {
        crate::LocalReply::Done(result) => result,
        crate::LocalReply::Pending(_) => panic!("bounded re-simulation must finish in this call"),
    }
}

#[test]
fn resim_dispatches_saved_logs_and_external_checkpoints() {
    let dir = TempDir::new("agent-resim");
    let mut world = World::new();
    world.insert_resource(crate::AgentSettings {
        project_dir: Some(dir.to_path_buf()),
    });
    let fixture = InputLog::<ArenaOrder>::decode(INPUT_LOG_ARENA_LOG).expect("fixture");
    let bytes = fixture.start_snapshot().expect("snapshot");
    let (start, mut sim) = state::restore::<ArenaScenario>(bytes).expect("arena");
    let mut log = InputLog::for_sim::<ArenaScenario, 3>(start);
    log.set_start_snapshot(bytes.to_vec()).expect("snapshot");
    let mut ring = SystemRing::new();
    for entry in &fixture.entries()[..12] {
        let tick = entry.inputs.tick();
        if tick == start + 4 {
            write_atomic(
                &dir.join("mid.snap"),
                &state::snapshot(&sim, tick).expect("snapshot"),
            )
            .expect("save");
        }
        let row = replay::step_recorded(&mut sim, entry.inputs.clone(), &mut log, true).expect("step");
        ring.push(tick, row.systems);
    }
    write_atomic(&dir.join("session.detlog"), &log.encode().expect("encode")).expect("save");
    let request = json!({"path":"session.detlog", "window_ticks":10});
    let clean = call(&mut world, request.clone()).expect("clean replay");
    crate::contract::assert_result_named("sim.resim", &clean);
    assert_eq!(clean["start_tick"], start);
    assert_eq!(clean["ticks_run"], 10);
    assert_eq!(clean["passed"], true);
    assert!(clean["first_diverging_tick"].is_null());
    assert_eq!(clean["systems"], json!([]));

    log.entry_mut(start + 7)
        .expect("entry")
        .hash
        .systems
        .as_mut()
        .expect("words")[1] ^= 1;
    write_atomic(&dir.join("changed.detlog"), &log.encode().expect("encode")).expect("save");
    let mut changed = json!({"path":"changed.detlog", "window_ticks":10, "snapshot":"mid.snap"});
    let split = call(&mut world, changed.clone()).expect("split");
    crate::contract::assert_result_named("sim.resim", &split);
    assert_eq!(split["start_tick"], start + 4);
    assert_eq!(split["ticks_run"], 4);
    assert_eq!(split["passed"], false);
    assert_eq!(split["first_diverging_tick"], start + 7);
    assert_eq!(split["system"], "combat");
    assert_eq!(split["systems"], json!(["combat"]));
    assert_eq!(split["last_agreed"], start + 6);

    write_atomic(&dir.join("saved.ring"), &state::to_bytes(&ring).expect("ring")).expect("save");
    changed["ring"] = json!("saved.ring");
    let clean_tail = call(&mut world, changed).expect("ring comparison");
    assert_eq!(clean_tail["passed"], true);
    assert_eq!(clean_tail["ticks_run"], 8);
    assert_eq!(call(&mut world, request).expect("no shared state"), clean);
}

#[test]
fn resim_rejects_incomplete_or_unconfined_recordings() {
    let dir = TempDir::new("agent-resim-errors");
    let mut world = World::new();
    world.insert_resource(crate::AgentSettings {
        project_dir: Some(dir.to_path_buf()),
    });
    write_atomic(&dir.join("sparse.detlog"), INPUT_LOG_ARENA_LOG).expect("save");
    write_atomic(&dir.join("bad.detlog"), b"bad").expect("save");
    for (params, reason) in [
        (json!({"path":"sparse.detlog","window_ticks":1}), "missing_hashes"),
        (json!({"path":"bad.detlog","window_ticks":1}), "truncated"),
        (
            json!({"path":"../outside","window_ticks":1}),
            "path_outside_project",
        ),
        (
            json!({"path":"sparse.detlog","snapshot":"../outside","window_ticks":1}),
            "path_outside_project",
        ),
        (
            json!({"path":"sparse.detlog","ring":"../outside","window_ticks":1}),
            "path_outside_project",
        ),
    ] {
        let err = call(&mut world, params).expect_err("refused");
        assert_eq!(err.data.expect("detail")["reason"], reason);
    }
    for ticks in [json!(0), json!(-1), json!(1.5), json!(null), json!(u64::MAX)] {
        assert!(call(&mut world, json!({"path":"sparse.detlog","window_ticks":ticks})).is_err());
    }
}

#[test]
fn resim_uses_the_registered_game_step_for_the_recorded_tag() {
    use regia_detsim::hash::{Mix, SystemFold, Systems};
    use regia_detsim::replay::{DetInputSim, ReplayHook, TickInputs};
    use regia_detsim::state::{DetReader, DetState, DetStateError, DetWriter};

    struct Counter(u64);

    impl DetState for Counter {
        const STATE_TAG: [u8; 8] = *b"countsim";
        const STATE_VERSION: u32 = 1;

        fn save(&self, w: &mut DetWriter) {
            w.u64(self.0);
        }

        fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
            r.u64().map(Self)
        }
    }

    impl SystemFold<1> for Counter {
        const SYSTEMS: Systems<1> = Systems::new(["counter"]);

        fn fold_systems(&self, mix: &mut [Mix; 1]) {
            mix[0].u64(self.0);
        }
    }

    impl DetInputSim<1> for Counter {
        type Input = u64;

        fn step(&mut self, tick: u64, inputs: &TickInputs<u64>) {
            self.0 = self
                .0
                .wrapping_add(tick ^ inputs.get(0).copied().unwrap_or_default());
        }
    }

    let mut sim = Counter(3);
    let mut log = InputLog::for_sim::<Counter, 1>(8);
    log.set_start_snapshot(state::snapshot(&sim, 8).expect("snapshot"))
        .expect("carry");
    let frame = TickInputs::from_sorted(8, [(0, Some(7))]).expect("input");
    replay::step_recorded(&mut sim, frame, &mut log, true).expect("step");
    assert!(log.entry_mut(8).expect("entry").inputs.replace(0, Some(5)));
    let dir = TempDir::new("agent-resim-hook");
    let path = dir.join("game.detlog");
    write_atomic(&path, &log.encode().expect("encode")).expect("save");
    let params = json!({"path":path, "window_ticks":1});
    let mut world = World::new();
    let err = call(&mut world, params.clone()).expect_err("no registered game");
    assert_eq!(err.data.expect("details")["reason"], "unknown_sim");

    let mut hooks = crate::ResimHooks::default();
    hooks
        .0
        .register(Box::new(ReplayHook::<Counter, 1>::new()))
        .expect("register");
    world.insert_resource(hooks);
    let split = call(&mut world, params).expect("registered");
    assert_eq!(split["first_diverging_tick"], 8);
    assert_eq!(split["system"], "counter");
    assert!(split["last_agreed"].is_null());
}
