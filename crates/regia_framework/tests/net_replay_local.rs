// SPDX-License-Identifier: MPL-2.0
//! The replay player's local player and scrub bar (spec 103 § 15, ADR-11213): a recorded player predicted between
//! snapshots in playback, and a keyboard-operable bar that seeks the playback cursor. No wall clock: fixed steps only.

use std::collections::BTreeMap;
use std::path::PathBuf;

use regia_app::prelude::*;
use regia_framework::net_replay::{NetReplayPlayer, ReplayOptions};
use regia_net::model::{LocalPeer, NetId, NetMode, NetOwnedLocally, NetOwner, NetRole, NetTick};
use regia_net::predict::{
    MotionMode, PredictionState, TickDrivenMotion, Tolerance, add_predicted_systems, predict,
};
use regia_net::recorder::{NetDemoError, RecorderConfig, start_recording, stop_recording};
use regia_net::replication::{NetPredicted, ReplicateOptions, Replicated, register_replicated};
use regia_net::runtime::{NetEntities, NetNode, ensure_resources, net_apply, net_receive, net_send};
use regia_net::settings::{NetSettings, StateChannel};
use regia_net::testing::LoopbackHub;
use regia_net::*;
use regia_scene::transform::Transform;

/// Meters per tick along x, replicated so a playback knows the recorded speed.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Drift {
    per_tick: f32,
}

/// The game's predicted system: runs on the server for every entity and, in playback, on the local player only.
fn drift(state: Res<PredictionState>, mut q: Query<(Option<&NetRole>, &Drift, &mut Transform)>) {
    for (role, d, mut t) in &mut q {
        if state.simulates(role) {
            t.translation.x += d.per_tick;
        }
    }
}

fn setup(world: &mut World) {
    register_replicated::<Drift>(world, ReplicateOptions::default());
    predict::<Transform>(world, Tolerance::position(0.01)).expect("transform predicts");
    add_predicted_systems(world, drift);
}

/// Server ticks between snapshots.
const SEND_EVERY: u32 = 3;

struct Recorded {
    path: PathBuf,
    /// The player's id.
    id: NetId,
    /// Another copy, never predicted.
    other: NetId,
    /// The server's x of the player and of the other copy after each tick.
    server_x: BTreeMap<u32, (f32, f32)>,
    /// The tick whose step first ran the new speed.
    changed_at: u32,
    first: u32,
    last: u32,
}

fn temp_file(tag: &str) -> PathBuf {
    regia_test_utils::unique_temp_dir(tag).join("local.netdemo")
}

/// A session where a client's player drifts at 0.25 m per tick, then 0.5 from tick `change_after` steps in, while a
/// server-owned copy drifts at 0.1. Snapshots go every [`SEND_EVERY`] ticks.
fn record(tag: &str, steps: u32, change_after: u32) -> Recorded {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 11, setup);
    hub.server
        .world
        .resource_mut::<NetSettings>()
        .replication
        .send_every_ticks = SEND_EVERY;
    let owner = hub.add_client();
    let peer = hub.clients[owner].peer;
    let w = &mut hub.server.world;
    let player = w
        .spawn((
            Replicated::default(),
            Transform::default(),
            Drift { per_tick: 0.25 },
            NetOwner(peer),
            NetPredicted,
        ))
        .id();
    let other = w
        .spawn((
            Replicated::default(),
            Transform::default(),
            Drift { per_tick: 0.1 },
        ))
        .id();
    hub.run(2);
    let path = temp_file(tag);
    start_recording(&mut hub.server.world, &path, RecorderConfig::default()).expect("records");
    let mut server_x = BTreeMap::new();
    let mut changed_at = 0;
    for step in 0..steps {
        if step == change_after {
            let w = &mut hub.server.world;
            w.get_mut::<Drift>(player).expect("player").per_tick = 0.5;
            changed_at = w.resource::<NetNode>().tick.0;
        }
        hub.step();
        let w = &hub.server.world;
        let simulated = w.resource::<NetNode>().tick.0 - 1;
        let x = |e: Entity| w.get::<Transform>(e).expect("copy").translation.x;
        server_x.insert(simulated, (x(player), x(other)));
    }
    let summary = stop_recording(&mut hub.server.world).expect("stops");
    let w = &hub.server.world;
    Recorded {
        path,
        id: *w.get::<NetId>(player).expect("an id"),
        other: *w.get::<NetId>(other).expect("an id"),
        server_x,
        changed_at,
        first: summary.first_tick.0,
        last: summary.last_tick.0,
    }
}

fn replay_world() -> World {
    let mut w = World::new();
    w.insert_resource(NetMode::Client);
    w.insert_resource(LocalPeer(None));
    let mut settings = NetSettings::default();
    settings.replication.send_every_ticks = SEND_EVERY;
    settings.replication.state_channel = StateChannel::Reliable;
    w.insert_resource(settings);
    setup(&mut w);
    ensure_resources(&mut w);
    w
}

/// One fixed tick of a playback world, in the plugin's order: the feed (`PreUpdate`), then the local player's
/// prediction before `NetSet::Apply`, the apply and the check after it.
fn replay_tick(world: &mut World, player: &mut NetReplayPlayer, ticks: f64) {
    player.advance_ticks(world, ticks);
    net_receive(world);
    player.predict(world);
    net_apply(world);
    player.after_apply(world);
    regia_net::predict::net_predict(world);
    net_send(world);
    player.after_send(world);
}

fn x_of(world: &World, id: NetId) -> Option<f32> {
    let e = world.resource::<NetEntities>().entity(id)?;
    world.get::<Transform>(e).map(|t| t.translation.x)
}

fn options(local: Option<NetId>) -> ReplayOptions {
    ReplayOptions {
        interpolate: false,
        local_player: local,
        ..ReplayOptions::default()
    }
}

/// Spec 103 § 15 acceptance `playback_local_player_predicts`: during playback the local player advances on the predicted
/// tick (its x is the server's x at every tick, between snapshots too), and its prediction matches the recorded tick at
/// each next snapshot. The one snapshot after the recorded speed changed (a recording holds no input: playback learns
/// the new speed from that snapshot) is a counted correction, and the checks after it match again. A copy that is not
/// the local player stays a proxy and moves only at snapshots.
#[test]
fn playback_local_player_predicts() {
    let rec = record("net_replay_local_predicts", 90, 40);
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(&mut world, &rec.path, options(Some(rec.id))).expect("opens");
    assert_eq!(player.local_player(), Some(rec.id));
    let mut predicted_between = 0;
    let mut proxy_held = 0;
    for t in rec.first..=rec.last {
        replay_tick(&mut world, &mut player, 1.0);
        let state = player.state(&world);
        let Some(snapshot) = state.snapshot_tick else {
            continue;
        };
        assert_eq!(
            state.predicted_tick,
            Some(t),
            "the local player is predicted at the playhead's tick {t}"
        );
        let (want, other_live) = rec.server_x[&t];
        let got = x_of(&world, rec.id).expect("the local player's copy");
        // Between the change and the first snapshot that carries it, playback still predicts the old speed.
        let after_change = t >= rec.changed_at && snapshot < rec.changed_at && snapshot < t;
        if !after_change {
            assert!(
                (got - want).abs() < 1e-3,
                "tick {t} (snapshot {snapshot}): x {got}, the server had {want}"
            );
        }
        if snapshot < t {
            predicted_between += 1;
            let other = x_of(&world, rec.other).expect("the other copy");
            let (_, other_at_snapshot) = rec.server_x[&snapshot];
            assert!(
                (other - other_at_snapshot).abs() < 1e-3 && (other - other_live).abs() > 1e-3,
                "tick {t}: a proxy holds the snapshot's x ({other_at_snapshot}), not the server's ({other_live})"
            );
            proxy_held += 1;
        }
        let e = world.resource::<NetEntities>().entity(rec.id).expect("copy");
        assert!(
            world.get::<NetOwnedLocally>(e).is_some(),
            "interpolation leaves the local player alone"
        );
        assert_ne!(
            world.get::<NetRole>(e),
            Some(&NetRole::Predicted),
            "the live pipeline never sees it"
        );
    }
    let state = player.state(&world);
    let stats = state.prediction;
    assert!(
        predicted_between >= 50,
        "ticks between snapshots: {predicted_between}"
    );
    assert_eq!(proxy_held, predicted_between);
    assert!(stats.checked >= 25, "snapshots checked: {stats:?}");
    assert_eq!(
        stats.corrections, 1,
        "only the snapshot after the speed change: {stats:?}"
    );
    assert_eq!(stats.matched, stats.checked - 1, "{stats:?}");
    assert!(
        stats.max_error_m > 0.2,
        "the correction's error is recorded: {stats:?}"
    );
    assert_eq!(
        stats.resimulated, 0,
        "one tick per step never runs ahead of a snapshot"
    );
    assert!(state.ended);
    assert_eq!(player.error(), None);
}

/// Without a local player every copy is a proxy: between snapshots it holds the last recorded x (the base behavior the
/// prediction adds to).
#[test]
fn without_a_local_player_the_copy_moves_only_at_snapshots() {
    let rec = record("net_replay_local_none", 30, u32::MAX);
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(&mut world, &rec.path, options(None)).expect("opens");
    let mut held = 0;
    for t in rec.first..=rec.last {
        replay_tick(&mut world, &mut player, 1.0);
        let Some(got) = x_of(&world, rec.id) else {
            continue;
        };
        if (got - rec.server_x[&t].0).abs() > 1e-3 {
            held += 1;
        }
    }
    assert!(held >= 15, "between snapshots the proxy lags the server: {held}");
    let state = player.state(&world);
    assert_eq!((state.local_player, state.predicted_tick), (None, None));
    assert_eq!(state.prediction.checked, 0);
}

/// A fast play passes several ticks per step: the prediction runs ahead of the snapshot that then applies, re-runs from
/// it, and still matches at every snapshot it predicted.
#[test]
fn a_fast_play_re_runs_from_each_snapshot_and_still_matches() {
    let rec = record("net_replay_local_fast", 60, u32::MAX);
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(&mut world, &rec.path, options(Some(rec.id))).expect("opens");
    for _ in 0..60 {
        replay_tick(&mut world, &mut player, 2.0);
        let state = player.state(&world);
        if let Some(p) = state.predicted_tick {
            let got = x_of(&world, rec.id).expect("copy");
            let want = rec.server_x[&p].0;
            assert!(
                (got - want).abs() < 1e-3,
                "predicted tick {p}: x {got}, the server had {want}"
            );
            assert_eq!(p, state.tick, "the local player stays on the playhead's tick");
        }
        if state.ended {
            break;
        }
    }
    let stats = player.state(&world).prediction;
    assert!(stats.checked >= 10, "{stats:?}");
    assert_eq!(stats.corrections, 0, "{stats:?}");
    assert_eq!(stats.matched, stats.checked);
}

/// With interpolation on (the default), the local player still moves on the predicted tick: the interpolation clock
/// leaves it to the prediction, and the recorded values still apply to it at each snapshot.
#[test]
fn the_local_player_predicts_with_interpolation_on() {
    let rec = record("net_replay_local_interp", 45, u32::MAX);
    let mut world = replay_world();
    let opts = ReplayOptions {
        local_player: Some(rec.id),
        ..ReplayOptions::default()
    };
    assert!(opts.interpolate);
    let mut player = NetReplayPlayer::open(&mut world, &rec.path, opts).expect("opens");
    let mut compared = 0;
    for _ in rec.first..=rec.last {
        replay_tick(&mut world, &mut player, 1.0);
        player.interpolate(&mut world);
        let state = player.state(&world);
        let Some(p) = state.predicted_tick else {
            continue;
        };
        let got = x_of(&world, rec.id).expect("copy");
        let want = rec.server_x[&p].0;
        assert!(
            (got - want).abs() < 1e-3,
            "predicted tick {p}: x {got}, the server had {want}"
        );
        compared += 1;
    }
    let stats = player.state(&world).prediction;
    assert!(compared >= 35, "compared {compared}");
    assert!(stats.checked >= 10, "{stats:?}");
    assert_eq!(stats.corrections, 0, "{stats:?}");
}

/// A seek forgets the timeline: the prediction starts again from the first snapshot after the landing, and matches.
#[test]
fn a_seek_starts_the_prediction_over() {
    let rec = record("net_replay_local_seek", 60, u32::MAX);
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(&mut world, &rec.path, options(Some(rec.id))).expect("opens");
    for _ in 0..40 {
        replay_tick(&mut world, &mut player, 1.0);
    }
    let before = player.state(&world).prediction;
    let target = rec.first + 10;
    player.seek(target).expect("in range");
    replay_tick(&mut world, &mut player, 1.0);
    let landed = player.state(&world);
    assert_eq!(landed.tick, target);
    assert!(landed.snapshot_tick.is_none_or(|s| s <= target), "{landed:?}");
    for _ in 0..12 {
        replay_tick(&mut world, &mut player, 1.0);
        let state = player.state(&world);
        if let Some(p) = state.predicted_tick {
            let got = x_of(&world, rec.id).expect("copy");
            assert!(
                (got - rec.server_x[&p].0).abs() < 1e-3,
                "after the seek, tick {p}"
            );
        }
    }
    let after = player.state(&world).prediction;
    assert!(after.checked > before.checked, "checks continue after the seek");
    assert_eq!(after.corrections, 0, "{after:?}");
}

/// The player's own switch: another copy as the local player starts over, `None` makes every copy a proxy again.
#[test]
fn the_local_player_can_change_and_be_released() {
    let rec = record("net_replay_local_switch", 30, u32::MAX);
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(&mut world, &rec.path, options(Some(rec.id))).expect("opens");
    for _ in 0..10 {
        replay_tick(&mut world, &mut player, 1.0);
    }
    let first = world.resource::<NetEntities>().entity(rec.id).expect("copy");
    assert!(world.get::<NetOwnedLocally>(first).is_some());
    player.set_local_player(&mut world, Some(rec.other));
    assert!(
        world.get::<NetOwnedLocally>(first).is_none(),
        "the old one is a proxy again"
    );
    for _ in 0..10 {
        replay_tick(&mut world, &mut player, 1.0);
    }
    let state = player.state(&world);
    assert_eq!(state.local_player, Some(rec.other));
    assert!(state.prediction.checked >= 1, "{state:?}");
    assert_eq!(state.prediction.corrections, 0);
    let p = state.predicted_tick.expect("predicting");
    let got = x_of(&world, rec.other).expect("copy");
    assert!(
        (got - rec.server_x[&p].1).abs() < 1e-3,
        "the other copy predicts at 0.1 m per tick"
    );
    player.set_local_player(&mut world, None);
    let mut owned = world.query_filtered::<(), With<NetOwnedLocally>>();
    assert_eq!(owned.iter(&world).count(), 0, "released");
    player.close(&mut world);
}

/// A session started during playback stops the replay with `netdemo_session_active` and
/// releases `NetOwnedLocally` on the replay copy without resetting the world; closing directly after a session starts
/// releases the marker too while keeping entities and mode.
#[test]
fn a_session_started_during_playback_releases_local_owner_marker() {
    let rec = record("net_replay_local_takeover", 25, u32::MAX);

    // Path A: session starts, `advance_ticks` records `SessionActive`, then `close` runs.
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(&mut world, &rec.path, options(Some(rec.id))).expect("opens");
    for _ in 0..10 {
        replay_tick(&mut world, &mut player, 1.0);
    }
    let copy = world
        .resource::<NetEntities>()
        .entity(rec.id)
        .expect("local copy");
    assert!(
        world.get::<NetOwnedLocally>(copy).is_some(),
        "local player carries NetOwnedLocally during playback"
    );

    let mut session = regia_net::session::NetSession::default();
    session
        .host_local(regia_net::session::lifecycle::HostOptions::default(), true)
        .expect("hosts");
    world.insert_resource(session);
    world.insert_resource(NetMode::DedicatedServer);
    let live_entity = world.spawn((Replicated::default(), Drift { per_tick: 1.0 })).id();

    player.advance_ticks(&mut world, 1.0);
    assert_eq!(
        player.error().map(NetDemoError::code),
        Some("netdemo_session_active")
    );
    assert!(!player.state(&world).playing);
    assert!(
        world.get::<NetOwnedLocally>(copy).is_none(),
        "NetOwnedLocally must be released when SessionActive stops playback"
    );
    assert!(
        world.get_entity(copy).is_ok(),
        "session takeover keeps replay entities (no reset_client_world)"
    );
    assert!(world.get_entity(live_entity).is_ok());

    player.close(&mut world);
    assert!(
        world.get::<NetOwnedLocally>(copy).is_none(),
        "NetOwnedLocally stays released after close"
    );
    assert!(
        world.get_entity(copy).is_ok(),
        "close keeps replay entities when a session owns the world"
    );
    assert!(world.get_entity(live_entity).is_ok());
    assert_eq!(*world.resource::<NetMode>(), NetMode::DedicatedServer);

    // Path B: session starts and `close` is called directly before any `advance_ticks`.
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(&mut world, &rec.path, options(Some(rec.id))).expect("opens");
    for _ in 0..10 {
        replay_tick(&mut world, &mut player, 1.0);
    }
    let copy = world
        .resource::<NetEntities>()
        .entity(rec.id)
        .expect("local copy");
    assert!(world.get::<NetOwnedLocally>(copy).is_some());

    let mut session = regia_net::session::NetSession::default();
    session
        .host_local(regia_net::session::lifecycle::HostOptions::default(), true)
        .expect("hosts");
    world.insert_resource(session);
    world.insert_resource(NetMode::DedicatedServer);
    let live_entity = world.spawn((Replicated::default(), Drift { per_tick: 1.0 })).id();

    player.close(&mut world);
    assert!(
        world.get::<NetOwnedLocally>(copy).is_none(),
        "close must release NetOwnedLocally even when a session already runs"
    );
    assert!(
        world.get_entity(copy).is_ok(),
        "close must not call reset_client_world when a session runs"
    );
    assert!(world.get_entity(live_entity).is_ok());
    assert_eq!(*world.resource::<NetMode>(), NetMode::DedicatedServer);
}

/// A non-local `TickDrivenMotion` proxy stays on its snapshot pose between snapshots
/// while the local player predicts (both at 1x speed and on fast play where `reconcile_local` steps ahead after apply),
/// whereas a local copy carrying `TickDrivenMotion` itself still predicts at the playhead tick.
#[test]
fn non_local_tick_driven_mover_stays_on_snapshot_pose() {
    fn setup_with_mover(world: &mut World) {
        setup(world);
        register_replicated::<TickDrivenMotion>(world, ReplicateOptions::default());
    }

    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 13, setup_with_mover);
    hub.server
        .world
        .resource_mut::<NetSettings>()
        .replication
        .send_every_ticks = SEND_EVERY;
    let owner = hub.add_client();
    let peer = hub.clients[owner].peer;
    let w = &mut hub.server.world;
    let player_ent = w
        .spawn((
            Replicated::default(),
            Transform::default(),
            Drift { per_tick: 0.25 },
            NetOwner(peer),
            NetPredicted,
        ))
        .id();
    let mover_ent = w
        .spawn((
            Replicated::default(),
            Transform::default(),
            TickDrivenMotion {
                keys: vec![
                    (
                        0.0,
                        Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, 0.0)),
                    ),
                    (
                        2.0,
                        Transform::from_translation(regia_core::math::Vec3::new(0.0, 120.0, 0.0)),
                    ),
                ],
                start_tick: NetTick(0),
                mode: MotionMode::Loop,
            },
        ))
        .id();
    hub.run(2);
    let path = temp_file("net_replay_local_mover");
    start_recording(&mut hub.server.world, &path, RecorderConfig::default()).expect("records");
    let mut server_pos: BTreeMap<u32, (f32, f32)> = BTreeMap::new();
    for _ in 0..45 {
        hub.step();
        let w = &hub.server.world;
        let simulated = w.resource::<NetNode>().tick.0 - 1;
        let px = w.get::<Transform>(player_ent).expect("player").translation.x;
        let my = w.get::<Transform>(mover_ent).expect("mover").translation.y;
        server_pos.insert(simulated, (px, my));
    }
    let summary = stop_recording(&mut hub.server.world).expect("stops");
    let player_id = *hub.server.world.get::<NetId>(player_ent).expect("player id");
    let mover_id = *hub.server.world.get::<NetId>(mover_ent).expect("mover id");

    let make_world = || {
        let mut w = World::new();
        w.insert_resource(NetMode::Client);
        w.insert_resource(LocalPeer(None));
        let mut settings = NetSettings::default();
        settings.replication.send_every_ticks = SEND_EVERY;
        settings.replication.state_channel = StateChannel::Reliable;
        w.insert_resource(settings);
        setup_with_mover(&mut w);
        ensure_resources(&mut w);
        w
    };
    let y_of = |w: &World, id: NetId| -> Option<f32> {
        let e = w.resource::<NetEntities>().entity(id)?;
        w.get::<Transform>(e).map(|t| t.translation.y)
    };

    // 1x playback: local player predicts every tick; non-local TickDrivenMotion proxy holds its snapshot y between snapshots.
    let mut world = make_world();
    let mut player = NetReplayPlayer::open(&mut world, &path, options(Some(player_id))).expect("opens");
    let mut checked_between = 0;
    for t in summary.first_tick.0..=summary.last_tick.0 {
        replay_tick(&mut world, &mut player, 1.0);
        let state = player.state(&world);
        let Some(snapshot) = state.snapshot_tick else {
            continue;
        };
        let (want_px, live_my) = server_pos[&t];
        let got_px = x_of(&world, player_id).expect("player copy");
        assert!(
            (got_px - want_px).abs() < 1e-3,
            "tick {t}: local player predicts to {want_px}, got {got_px}"
        );
        if snapshot < t {
            let (_, snap_my) = server_pos[&snapshot];
            let got_my = y_of(&world, mover_id).expect("mover copy");
            assert!(
                (got_my - snap_my).abs() < 1e-3 && (got_my - live_my).abs() > 0.1,
                "tick {t} (snapshot {snapshot}): non-local TickDrivenMotion proxy must hold snapshot y ({snap_my}), not playhead y ({live_my}); got {got_my}"
            );
            checked_between += 1;
        }
    }
    assert!(
        checked_between >= 20,
        "checked {checked_between} between-snapshot ticks"
    );
    player.close(&mut world);

    // 2x fast playback: reconcile_local's trailing step_ahead after NetSet::Apply also leaves the non-local mover on its snapshot pose.
    let mut world = make_world();
    let mut player = NetReplayPlayer::open(&mut world, &path, options(Some(player_id))).expect("opens");
    let mut checked_fast = 0;
    for _ in 0..30 {
        replay_tick(&mut world, &mut player, 2.0);
        let state = player.state(&world);
        if let (Some(snapshot), Some(p)) = (state.snapshot_tick, state.predicted_tick)
            && snapshot < p
        {
            let (_, snap_my) = server_pos[&snapshot];
            let (_, live_my) = server_pos[&p];
            let got_my = y_of(&world, mover_id).expect("mover copy");
            assert!(
                (got_my - snap_my).abs() < 1e-3 && (got_my - live_my).abs() > 0.1,
                "fast tick {p} (snapshot {snapshot}): non-local TickDrivenMotion proxy must hold snapshot y ({snap_my}), not playhead y ({live_my}); got {got_my}"
            );
            checked_fast += 1;
        }
        if state.ended {
            break;
        }
    }
    assert!(
        checked_fast >= 5,
        "checked {checked_fast} fast-play between-snapshot ticks"
    );
    player.close(&mut world);

    // Local copy carrying TickDrivenMotion itself still predicts at the playhead tick.
    let mut world = make_world();
    let mut player = NetReplayPlayer::open(&mut world, &path, options(Some(mover_id))).expect("opens");
    let mut checked_local_mover = 0;
    for t in summary.first_tick.0..=summary.last_tick.0 {
        replay_tick(&mut world, &mut player, 1.0);
        let state = player.state(&world);
        let Some(snapshot) = state.snapshot_tick else {
            continue;
        };
        if snapshot < t {
            let (_, live_my) = server_pos[&t];
            let got_my = y_of(&world, mover_id).expect("local mover copy");
            assert!(
                (got_my - live_my).abs() < 1e-3,
                "tick {t}: local TickDrivenMotion copy predicts to {live_my}, got {got_my}"
            );
            checked_local_mover += 1;
        }
    }
    assert!(
        checked_local_mover >= 20,
        "checked {checked_local_mover} local-mover ticks"
    );
    player.close(&mut world);
}

#[cfg(feature = "client")]
mod scrub {
    use regia_framework::net_replay::{NetReplayPlugin, open_replay, replay_state};
    use regia_framework::net_replay_scrub::{NetReplayScrubBar, NetReplayScrubPlugin};
    use regia_input::{InputConfig, InputPlugin};
    use regia_net::plugin::NetPlugin;
    use regia_platform::{ButtonState, KeyboardInput};
    use regia_ui::focus::FocusState;
    use regia_ui::interaction::{UiEvent, UiEventKind, UiValue};

    use super::*;

    fn app() -> App {
        let mut app = App::new();
        regia_app::enable_fixed_step(&mut app, 60.0);
        app.add_plugins(NetPlugin {
            mode: NetMode::Client,
        });
        {
            let mut settings = app.world_mut().resource_mut::<NetSettings>();
            settings.replication.state_channel = StateChannel::Reliable;
            settings.replication.send_every_ticks = SEND_EVERY;
        }
        setup(app.world_mut());
        app.add_plugins(regia_ui::UiPlugin::code_only())
            .add_plugins(InputPlugin::new(InputConfig::new()))
            .add_plugins((NetReplayPlugin, NetReplayScrubPlugin));
        app.add_message::<regia_platform::WindowResized>()
            .add_message::<regia_platform::WindowScaleFactorChanged>()
            .add_message::<regia_platform::CursorMoved>()
            .add_message::<regia_platform::MouseButtonInput>()
            .add_message::<regia_platform::TouchInput>()
            .add_message::<regia_platform::MouseWheel>()
            .add_message::<regia_platform::ImeEvent>()
            .add_message::<KeyboardInput>();
        app
    }

    fn press(app: &mut App, name: &str) {
        for state in [ButtonState::Pressed, ButtonState::Released] {
            app.world_mut().write_message(KeyboardInput {
                window: Entity::PLACEHOLDER,
                physical_key: name.to_owned(),
                logical_key: name.to_owned(),
                state,
                repeat: false,
                timestamp: regia_platform::InputTimestamp::ZERO,
            });
            app.update();
        }
    }

    fn focused(app: &App) -> Option<Entity> {
        app.world().resource::<FocusState>().focused
    }

    /// Tab until `target` has the focus (at most a full round of the bar's three controls and then some).
    fn tab_to(app: &mut App, target: Entity) {
        for _ in 0..8 {
            if focused(app) == Some(target) {
                return;
            }
            press(app, "Tab");
        }
        assert_eq!(focused(app), Some(target), "Tab reaches it");
    }

    fn cursor(app: &App) -> u32 {
        replay_state(app.world()).expect("open").tick
    }

    /// Spec 103 § 15 acceptance `scrub_bar_seeks_to_tick`: a widget event with tick T leaves the playback cursor at T,
    /// and the same works from the keyboard alone: Tab to the slider, the arrows and Page Down choose, Enter seeks; Tab
    /// to the Seek button and Enter seeks too; Enter on the play button runs and pauses.
    #[test]
    fn scrub_bar_seeks_to_tick() {
        let rec = record("net_replay_scrub", 150, u32::MAX);
        let mut app = app();
        app.update();
        open_replay(
            app.world_mut(),
            &rec.path,
            ReplayOptions {
                paused: true,
                interpolate: false,
                ..ReplayOptions::default()
            },
        )
        .expect("opens");
        app.world_mut().resource_mut::<NetReplayScrubBar>().open = true;
        app.update();
        app.update();
        let bar = app.world().resource::<NetReplayScrubBar>();
        let (slider, seek, play) = (
            bar.slider().expect("open"),
            bar.seek_button().expect("seek button"),
            bar.play_button().expect("play button"),
        );
        assert_eq!(bar.marker_count(), 1, "one keyframe in the recording");

        // The widget event: the slider chose T and the pointer let go.
        let t = rec.first + 37;
        app.world_mut().write_message(UiEvent::new(
            slider,
            UiEventKind::ValueChanged(UiValue::Number(t as f32)),
        ));
        app.world_mut()
            .write_message(UiEvent::new(slider, UiEventKind::DragEnd));
        app.update();
        app.update();
        assert_eq!(cursor(&app), t, "the playback cursor is at T");
        assert_eq!(app.world().resource::<NetReplayScrubBar>().seeks(), 1);

        // The keyboard: Tab to the slider, choose with the arrows and Page Down, nothing moves until Enter.
        tab_to(&mut app, slider);
        for _ in 0..4 {
            press(&mut app, "ArrowRight");
        }
        press(&mut app, "ArrowLeft");
        press(&mut app, "PageDown");
        let second = replay_state(app.world()).expect("open").tick_hz.round() as u32;
        let want = t + 3 + second;
        assert!(
            want < rec.last,
            "the recording is long enough for a second's step"
        );
        assert_eq!(
            app.world().resource::<NetReplayScrubBar>().chosen_tick(),
            Some(want)
        );
        assert_eq!(cursor(&app), t, "choosing does not seek");
        press(&mut app, "Enter");
        app.update();
        assert_eq!(cursor(&app), want, "Enter seeks to the chosen tick");
        assert_eq!(app.world().resource::<NetReplayScrubBar>().chosen_tick(), None);

        // Home chooses the first tick; Tab to the Seek button and Enter there commits it.
        press(&mut app, "Home");
        tab_to(&mut app, seek);
        press(&mut app, "Enter");
        app.update();
        assert_eq!(cursor(&app), rec.first, "the Seek button commits the choice");
        assert_eq!(app.world().resource::<NetReplayScrubBar>().seeks(), 3);

        // Enter on the play button runs the replay; again pauses it.
        tab_to(&mut app, play);
        press(&mut app, "Enter");
        assert!(replay_state(app.world()).expect("open").playing);
        press(&mut app, "Enter");
        assert!(!replay_state(app.world()).expect("open").playing);

        app.world_mut().resource_mut::<NetReplayScrubBar>().open = false;
        app.update();
        assert!(
            app.world().get_entity(slider).is_err(),
            "closing despawns the bar"
        );
    }
}
