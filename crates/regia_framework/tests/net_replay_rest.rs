// SPDX-License-Identifier: MPL-2.0
//! The rest of SP-43 (plan § 2.2, `docs/specs/103-net-replay.md` § 15, ADR-11212): a client recording its own stream,
//! a demo that spans a level change, and a recording written at the previous `.netdemo` version playing through the
//! migrator. Loopback hub, fixed steps, no wall clock.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_ecs::ecs::system::RunSystemOnce;
use regia_ecs::prelude::*;
use regia_framework::net_replay::{NetReplayPlayer, ReplayOptions};
use regia_net::message::{NetMessages, NetSender, register_net_message};
use regia_net::model::{LocalPeer, NetId, NetMode, NetOwnedLocally, NetOwner, NetTick, PeerId};
use regia_net::recorder::demo_set::NetDemoSet;
use regia_net::recorder::format::{
    NETDEMO_FORMAT_VERSION, netdemo_as_version_1, netdemo_file_version, upgrade_netdemo_bytes,
};
use regia_net::recorder::{
    EndReason, NetDemoReader, RecorderConfig, RecorderView, recorder_status, start_recording,
    start_recording_set, stop_recording, stop_recording_set,
};
use regia_net::replication::{Audience, ReplicateOptions, Replicated, register_replicated};
use regia_net::runtime::{NetNode, ensure_resources, net_apply, net_receive, net_send};
use regia_net::settings::{NetSettings, StateChannel};
use regia_net::testing::LoopbackHub;
use regia_net::*;
use regia_scene::transform::Transform;

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Health {
    hp: i32,
}

/// Only its owner may see it.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct Secret {
    code: u32,
}

#[derive(Clone, Debug, PartialEq, NetMessage)]
#[net(direction = "broadcast", id = "rest.boom")]
struct Boom {
    power: u32,
}

#[derive(Clone, Debug, PartialEq, NetMessage)]
#[net(direction = "to_owner", id = "rest.whisper")]
struct Whisper {
    n: u32,
}

/// What a client says to the server.
#[derive(Clone, Debug, PartialEq, NetMessage)]
#[net(direction = "to_server", id = "rest.chat")]
struct Chat {
    n: u32,
}

/// The server relays every chat line to everyone, its sender included.
#[derive(Clone, Debug, PartialEq, NetMessage)]
#[net(direction = "broadcast", id = "rest.chat_echo")]
struct ChatEcho {
    from: u32,
    n: u32,
}

fn setup(world: &mut World) {
    register_replicated::<Health>(world, ReplicateOptions::default());
    register_replicated::<Secret>(
        world,
        ReplicateOptions {
            audience: Audience::OwnerOnly,
            ..ReplicateOptions::default()
        },
    );
    register_net_message::<Boom>(world);
    register_net_message::<Whisper>(world);
    register_net_message::<Chat>(world);
    register_net_message::<ChatEcho>(world);
}

fn temp_dir(tag: &str) -> PathBuf {
    regia_test_utils::unique_temp_dir(tag)
}

fn replay_world() -> World {
    let mut w = World::new();
    w.insert_resource(NetMode::Client);
    w.insert_resource(LocalPeer(None));
    let mut settings = NetSettings::default();
    settings.replication.send_every_ticks = 1;
    settings.replication.state_channel = StateChannel::Reliable;
    w.insert_resource(settings);
    setup(&mut w);
    ensure_resources(&mut w);
    w
}

fn plain() -> ReplayOptions {
    ReplayOptions {
        interpolate: false,
        ..ReplayOptions::default()
    }
}

/// One fixed tick of a playback world, in the plugin's order.
fn replay_tick(world: &mut World, player: &mut NetReplayPlayer, ticks: f64) {
    player.advance_ticks(world, ticks);
    net_receive(world);
    net_apply(world);
    player.after_apply(world);
    regia_net::predict::net_predict(world);
    net_send(world);
    player.after_send(world);
}

fn applied(world: &World) -> NetTick {
    world.resource::<NetNode>().tick
}

/// What a world holds, owner-only values included: one row per copy, in id order.
fn digest(world: &mut World) -> String {
    let mut q = world.query::<(
        &NetId,
        Option<&Health>,
        Option<&Secret>,
        Option<&Transform>,
        Has<NetOwnedLocally>,
    )>();
    let mut rows = BTreeMap::new();
    for (id, h, s, t, owned) in q.iter(world) {
        let pos = t.map(|t| t.translation.to_array());
        rows.insert(id.0, format!("{h:?} {s:?} {pos:?} owned={owned}"));
    }
    format!("{rows:?}")
}

/// What a client delivered in one tick.
fn messages_of(world: &World) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(m) = world.get_resource::<NetMessages<Boom>>() {
        out.extend(m.iter().map(|r| format!("boom {}", r.msg.power)));
    }
    if let Some(m) = world.get_resource::<NetMessages<Whisper>>() {
        out.extend(m.iter().map(|r| format!("whisper {}", r.msg.n)));
    }
    if let Some(m) = world.get_resource::<NetMessages<ChatEcho>>() {
        out.extend(m.iter().map(|r| format!("echo {} from {}", r.msg.n, r.msg.from)));
    }
    out.sort();
    out
}

/// One scripted step: spawns, owner changes, owner-only values, a whisper to `owner`, a broadcast, and the chat relay.
fn script_step(hub: &mut LoopbackHub, t: u32, owner: PeerId, alive: &mut Vec<Entity>) {
    let w = &mut hub.server.world;
    if t.is_multiple_of(6) {
        let e = w
            .spawn((
                Replicated::default(),
                Transform::from_translation(regia_core::math::Vec3::new(t as f32, 0.0, 0.0)),
                Health { hp: t as i32 },
                Secret { code: t * 7 },
            ))
            .id();
        alive.push(e);
    }
    if t % 9 == 4
        && let Some(e) = alive.last().copied()
    {
        w.entity_mut(e).insert(NetOwner(owner));
    }
    for (i, e) in alive.iter().enumerate() {
        if (t as usize + i).is_multiple_of(2) {
            if let Some(mut h) = w.get_mut::<Health>(*e) {
                h.hp += 1;
            }
            if let Some(mut s) = w.get_mut::<Secret>(*e) {
                s.code += 1;
            }
        }
    }
    // The server relays the chat lines it applied this tick to everyone.
    let lines: Vec<(u32, u32)> = w
        .get_resource::<NetMessages<Chat>>()
        .map(|m| m.iter().map(|r| (r.from.0, r.msg.n)).collect())
        .unwrap_or_default();
    w.run_system_once(move |mut net: NetSender| {
        for (from, n) in &lines {
            let _ = net.broadcast_session(ChatEcho { from: *from, n: *n });
        }
        if t > 2 && t.is_multiple_of(4) {
            let _ = net.broadcast_session(Boom { power: t });
            let _ = net.send_session_to_peer(owner, Whisper { n: t });
        }
    })
    .expect("system runs");
    hub.step();
}

/// SP-43 row 1 (spec 103 § 15.1, `RecorderView::Own`): a loopback client records its own stream from its join. The
/// file holds what that client alone was delivered (owner-only values of its entities, a message addressed to it) and
/// its own chat lines as the server relayed them back to it; playback shows, tick by tick, what the live client
/// showed and delivers the same messages.
#[test]
fn client_records_own_stream() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 7, setup);
    let me = hub.add_client();
    let _other = hub.add_client();
    let peer = hub.clients[me].peer;
    // An own stream records the stream wire (`REGIA_NET_TEST_STATE_CHANNEL=unreliable` would put this client on the
    // state channel).
    hub.server
        .world
        .resource_mut::<regia_net::replication::ServerReplication>()
        .set_wire(peer, regia_net::replication::ConnWire::Stream);
    let path = temp_dir("net_replay_own").join("me.netdemo");
    // Before the join frame: an own stream starts at the client's join.
    start_recording(
        &mut hub.clients[me].world,
        &path,
        RecorderConfig {
            view: RecorderView::Own(peer),
            ..RecorderConfig::default()
        },
    )
    .expect("a client records its own stream");
    assert_eq!(
        recorder_status(&hub.clients[me].world).view,
        Some(RecorderView::Own(peer))
    );
    // The server recorder refuses an own view.
    let refused = start_recording(
        &mut hub.server.world,
        &temp_dir("net_replay_own_server").join("x.netdemo"),
        RecorderConfig {
            view: RecorderView::Own(peer),
            ..RecorderConfig::default()
        },
    );
    assert_eq!(
        refused.expect_err("own on a server").code(),
        "recorder_view_invalid"
    );

    let mut alive = Vec::new();
    let mut live: BTreeMap<u32, String> = BTreeMap::new();
    let mut live_messages: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for t in 0..80u32 {
        if t % 10 == 3 {
            hub.clients[me]
                .world
                .run_system_once(move |mut net: NetSender| {
                    let _ = net.send_session_to_server(Chat { n: t });
                })
                .expect("system runs");
        }
        script_step(&mut hub, t, peer, &mut alive);
        let w = &mut hub.clients[me].world;
        let tick = applied(w).0;
        live.insert(tick, digest(w));
        let m = messages_of(w);
        if !m.is_empty() {
            live_messages.entry(tick).or_default().extend(m);
        }
    }
    let summary = stop_recording(&mut hub.clients[me].world).expect("stops");
    assert_eq!(summary.reason, EndReason::Stopped);
    assert!(summary.ticks >= 70, "{summary:?}");

    let reader =
        NetDemoReader::open(std::fs::File::open(&path).expect("the file is in place")).expect("a valid file");
    assert_eq!(reader.header().view, RecorderView::Own(peer));
    assert_eq!(
        netdemo_file_version(&std::fs::read(&path).expect("reads")),
        Ok(Some(NETDEMO_FORMAT_VERSION))
    );

    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(&mut world, &path, plain()).expect("opens");
    let mut compared = 0;
    let mut secrets_seen = 0;
    let mut replay_messages: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for _ in summary.first_tick.0..=summary.last_tick.0 + 2 {
        replay_tick(&mut world, &mut player, 1.0);
        let t = applied(&world).0;
        let m = messages_of(&world);
        if !m.is_empty() {
            replay_messages.entry(t).or_default().extend(m);
        }
        if let Some(want) = live.get(&t) {
            assert_eq!(&digest(&mut world), want, "tick {t}");
            compared += 1;
        }
        let mut q = world.query::<&Secret>();
        secrets_seen += q.iter(&world).count();
    }
    assert!(compared >= 70, "compared {compared} ticks");
    assert!(
        secrets_seen > 0,
        "owner-only values of its own entities are in its stream"
    );
    let mut owned = world.query_filtered::<(), With<NetOwnedLocally>>();
    assert!(
        owned.iter(&world).count() > 0,
        "what it owned it owns in playback"
    );
    let live: BTreeMap<u32, Vec<String>> = live_messages
        .into_iter()
        .filter(|(t, _)| (summary.first_tick.0..=summary.last_tick.0).contains(t))
        .collect();
    assert_eq!(replay_messages, live, "the same messages at the same ticks");
    let all: Vec<&String> = replay_messages.values().flatten().collect();
    assert!(
        all.iter().any(|m| m.starts_with("whisper")),
        "a message to this client is in its stream"
    );
    assert!(
        all.iter()
            .any(|m| m.starts_with("echo") && m.ends_with(&format!("from {}", peer.0))),
        "its own outbound chat lines, as the server relayed them back: {all:?}"
    );
    assert_eq!(player.error(), None);
}

fn hosted(hub: &mut LoopbackHub, level: &str) {
    let mut session = regia_net::NetSession::default();
    session
        .host_local(
            regia_net::session::lifecycle::HostOptions {
                level: level.to_string(),
                ..Default::default()
            },
            true,
        )
        .expect("hosts");
    hub.server.world.insert_resource(session);
}

fn travel(hub: &mut LoopbackHub, level: &str) {
    hub.server
        .world
        .resource_mut::<regia_net::NetSession>()
        .travel(level)
        .expect("travels");
}

static RESTORED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn note_level(_world: &mut World, level: &str) {
    if let Ok(mut r) = RESTORED.lock() {
        r.push(level.to_string());
    }
}

/// SP-43 row 2 (spec 103 § 15.2, `.netdemoset.ron`): a server records one demo across a level change. The set lists
/// two segments, one per level, the first ended by the travel. Playback crosses the boundary in fixed steps: the level
/// id changes once, the world is reset and the host's hook loads the new level, and every tick on both sides shows
/// what the live client showed.
#[test]
fn demo_spans_a_level_change() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 9, setup);
    let watcher = hub.add_client();
    let owner = hub.add_client();
    let owner_peer = hub.clients[owner].peer;
    hosted(&mut hub, "levels/harbor");
    let dir = temp_dir("net_replay_set");
    let manifest = dir.join("match.netdemoset.ron");
    start_recording_set(&mut hub.server.world, &manifest, RecorderConfig::default()).expect("starts a set");
    let mut alive = Vec::new();
    let mut live: BTreeMap<u32, String> = BTreeMap::new();
    let mut live_messages: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut travelled_at = 0;
    for t in 0..90u32 {
        if t == 45 {
            travel(&mut hub, "levels/lighthouse");
            travelled_at = hub.server_tick().0;
        }
        script_step(&mut hub, t, owner_peer, &mut alive);
        let w = &mut hub.clients[watcher].world;
        let tick = applied(w).0;
        // The watcher is a non-owner: owner-only values are not in a server recording.
        live.insert(tick, digest(w));
        let m: Vec<String> = messages_of(w)
            .into_iter()
            .filter(|m| !m.starts_with("whisper"))
            .collect();
        if !m.is_empty() {
            live_messages.entry(tick).or_default().extend(m);
        }
    }
    let summary = stop_recording_set(&mut hub.server.world).expect("stops the set");
    assert_eq!(summary.segments.len(), 2, "{summary:?}");
    assert_eq!(summary.segments[0].reason, EndReason::LevelChanged);
    assert_eq!(summary.segments[1].reason, EndReason::Stopped);
    assert_eq!(summary.manifest, manifest);

    let text = std::fs::read_to_string(&manifest).expect("the manifest is in place");
    let set = NetDemoSet::from_ron_str(&text).expect("a valid set");
    let levels: Vec<&str> = set.segments.iter().map(|s| s.level.as_str()).collect();
    assert_eq!(levels, ["levels/harbor", "levels/lighthouse"]);
    assert!(set.segments[0].last_tick < set.segments[1].first_tick);
    assert_eq!(
        set.segments[0].last_tick,
        travelled_at - 1,
        "{set:?} travel at {travelled_at}"
    );
    assert_eq!(
        set.segments[1].first_tick, travelled_at,
        "{set:?} travel at {travelled_at}"
    );
    for s in &set.segments {
        assert!(
            Path::new(&dir).join(&s.file).is_file(),
            "{} is next to the manifest",
            s.file
        );
    }

    if let Ok(mut r) = RESTORED.lock() {
        r.clear();
    }
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(
        &mut world,
        &manifest,
        ReplayOptions {
            interpolate: false,
            level_restore: Some(note_level),
            ..ReplayOptions::default()
        },
    )
    .expect("opens the set as one timeline");
    let first = set.segments[0].first_tick;
    let last = set.segments[1].last_tick;
    let state = player.state(&world);
    assert_eq!((state.first_tick, state.last_tick), (first, last));
    assert_eq!((state.segment, state.segments), (0, 2));
    assert_eq!(state.level, "levels/harbor");

    let mut level_by_tick: Vec<(u32, String)> = Vec::new();
    let mut compared = 0;
    let mut replay_messages: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for _ in 0..200 {
        replay_tick(&mut world, &mut player, 1.0);
        let state = player.state(&world);
        let t = applied(&world).0;
        if level_by_tick.last().is_none_or(|(_, l)| *l != state.level) {
            level_by_tick.push((t, state.level.clone()));
        }
        if let Some(want) = live.get(&t) {
            assert_eq!(&digest(&mut world), want, "tick {t} on {}", state.level);
            compared += 1;
        }
        let m = messages_of(&world);
        if !m.is_empty() {
            replay_messages.entry(t).or_default().extend(m);
        }
        if state.ended {
            break;
        }
    }
    let state = player.state(&world);
    assert!(state.ended, "{state:?}");
    assert_eq!(applied(&world).0, last);
    assert_eq!(
        level_by_tick.iter().map(|(_, l)| l.as_str()).collect::<Vec<_>>(),
        ["levels/harbor", "levels/lighthouse"],
        "the level id changes once: {level_by_tick:?}"
    );
    assert_eq!(
        level_by_tick[1].0, set.segments[1].first_tick,
        "at the second segment's first tick"
    );
    assert!(compared >= 80, "compared {compared} ticks");
    let live_msgs: BTreeMap<u32, Vec<String>> = live_messages
        .into_iter()
        .filter(|(t, _)| {
            set.segments
                .iter()
                .any(|s| (s.first_tick..=s.last_tick).contains(t))
        })
        .collect();
    assert_eq!(
        replay_messages, live_msgs,
        "the same messages at the same ticks on both levels"
    );
    assert_eq!(
        RESTORED.lock().map(|r| r.clone()).unwrap_or_default(),
        ["levels/lighthouse"],
        "crossing the boundary loads the new level through the host's hook"
    );

    // A seek back across the boundary lands on the first level's state.
    let back = set.segments[0].first_tick + 20;
    player.seek(back).expect("in range");
    replay_tick(&mut world, &mut player, 0.0);
    assert_eq!(player.state(&world).level, "levels/harbor");
    assert_eq!(applied(&world).0, back);
    assert_eq!(
        Some(&digest(&mut world)),
        live.get(&back),
        "tick {back} after the seek"
    );
    player.close(&mut world);
}

/// SP-43 row 3 (spec 103 § 11 "playing a recording of an older protocol", ADR-10748's migrator): a recording written
/// at the previous `.netdemo` version (1: every chunk raw) loads through the version 1 → 2 migrator and plays the same
/// per-tick hash as the upgraded recording, which is the live client's.
#[test]
fn old_protocol_recording_plays() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 11, setup);
    let watcher = hub.add_client();
    let owner = hub.add_client();
    let owner_peer = hub.clients[owner].peer;
    let dir = temp_dir("net_replay_v1");
    let current = dir.join("current.netdemo");
    start_recording(&mut hub.server.world, &current, RecorderConfig::default()).expect("starts");
    let mut alive = Vec::new();
    let mut live: BTreeMap<u32, String> = BTreeMap::new();
    for t in 0..60u32 {
        script_step(&mut hub, t, owner_peer, &mut alive);
        let w = &mut hub.clients[watcher].world;
        live.insert(applied(w).0, digest(w));
    }
    let summary = stop_recording(&mut hub.server.world).expect("stops");
    let written = std::fs::read(&current).expect("reads");

    // The previous version's file: version word 1, no compressed chunk.
    let v1 = netdemo_as_version_1(&written).expect("writes version 1");
    assert_eq!(netdemo_file_version(&v1), Ok(Some(1)));
    assert!(v1.len() >= written.len(), "version 1 stores every chunk raw");
    let v1_path = dir.join("old.netdemo");
    std::fs::write(&v1_path, &v1).expect("writes");
    // The migrator: version 1 becomes version 2 by its version word.
    let upgraded = upgrade_netdemo_bytes(&v1).expect("migrates");
    assert_eq!(netdemo_file_version(&upgraded), Ok(Some(NETDEMO_FORMAT_VERSION)));
    let upgraded_path = dir.join("upgraded.netdemo");
    std::fs::write(&upgraded_path, &upgraded).expect("writes");

    let hashes = |path: &Path| -> BTreeMap<u32, String> {
        let mut world = replay_world();
        let mut player = NetReplayPlayer::open(&mut world, path, plain()).expect("opens");
        let mut out = BTreeMap::new();
        for _ in summary.first_tick.0..=summary.last_tick.0 {
            replay_tick(&mut world, &mut player, 1.0);
            out.insert(applied(&world).0, digest(&mut world));
        }
        assert_eq!(player.error(), None, "{}", path.display());
        assert!(player.state(&world).ended);
        out
    };
    let old = hashes(&v1_path);
    let up = hashes(&upgraded_path);
    let now = hashes(&current);
    assert_eq!(old.len() as u32, summary.last_tick.0 - summary.first_tick.0 + 1);
    assert_eq!(old, up, "version 1 plays the upgraded recording's tick hashes");
    assert_eq!(up, now, "and the current file's");
    for (t, h) in &old {
        if let Some(want) = live.get(t) {
            assert_eq!(h, want, "tick {t} is the live client's");
        }
    }
}

/// The tick that first observes a level change must NOT be written into the previous segment under
/// the old level name. Segment 1 ends strictly before the travel tick, segment 2 starts at the travel tick from its
/// forced keyframe, and playback calls `level_restore` for the new level before applying the travel tick's state.
#[test]
fn travel_tick_is_not_written_into_previous_segment() {
    static BOUNDARY_RESTORED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    fn note_boundary(_world: &mut World, level: &str) {
        if let Ok(mut r) = BOUNDARY_RESTORED.lock() {
            r.push(level.to_string());
        }
    }

    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 13, setup);
    let _watcher = hub.add_client();
    hosted(&mut hub, "levels/harbor");
    let dir = temp_dir("net_replay_travel_tick");
    let manifest = dir.join("boundary.netdemoset.ron");
    start_recording_set(&mut hub.server.world, &manifest, RecorderConfig::default()).expect("starts");

    hub.server
        .world
        .spawn((Replicated::default(), Health { hp: 100 }));
    for _ in 0..10 {
        hub.step();
    }
    travel(&mut hub, "levels/lighthouse");
    let travelled_at = hub.server_tick().0;
    // Spawn a distinctive lighthouse entity right on the travel tick, before `hub.step()` gathers it.
    const LIGHTHOUSE_HP: i32 = 9999;
    hub.server
        .world
        .spawn((Replicated::default(), Health { hp: LIGHTHOUSE_HP }));
    for _ in 0..10 {
        hub.step();
    }
    let summary = stop_recording_set(&mut hub.server.world).expect("stops");
    assert_eq!(summary.segments.len(), 2);

    let set = NetDemoSet::from_ron_str(&std::fs::read_to_string(&manifest).expect("reads")).expect("valid");
    assert!(
        set.segments[0].last_tick < travelled_at,
        "segment 0 ({:?}) must end before travel tick {travelled_at}",
        set.segments[0]
    );
    assert_eq!(
        set.segments[1].first_tick, travelled_at,
        "segment 1 ({:?}) must start at travel tick {travelled_at}",
        set.segments[1]
    );

    if let Ok(mut r) = BOUNDARY_RESTORED.lock() {
        r.clear();
    }
    let mut world = replay_world();
    let mut player = NetReplayPlayer::open(
        &mut world,
        &manifest,
        ReplayOptions {
            interpolate: false,
            level_restore: Some(note_boundary),
            ..ReplayOptions::default()
        },
    )
    .expect("opens");

    let mut saw_lighthouse_after_restore = false;
    for _ in 0..40 {
        replay_tick(&mut world, &mut player, 1.0);
        let restored = BOUNDARY_RESTORED.lock().map(|r| r.clone()).unwrap_or_default();
        let has_lighthouse = world
            .query::<&Health>()
            .iter(&world)
            .any(|h| h.hp == LIGHTHOUSE_HP);
        if restored.is_empty() {
            assert!(
                !has_lighthouse,
                "new-level state from travel tick {travelled_at} applied before level_restore (at tick {})",
                applied(&world).0
            );
        } else if applied(&world).0 == travelled_at {
            assert!(
                has_lighthouse,
                "travel tick {travelled_at} must appear in segment 1 right after level_restore"
            );
            saw_lighthouse_after_restore = true;
        }
        if player.state(&world).ended {
            break;
        }
    }
    assert!(saw_lighthouse_after_restore);
    player.close(&mut world);
}

/// Spec 103 § 12 item 15: opening a replay must refuse a client world that has an active
/// `NetClientRecorder` (`netdemo_session_active`) so playback frames are never spliced into the live recording.
#[test]
fn replay_open_refuses_a_world_with_an_own_stream_recorder() {
    let dir = temp_dir("net_replay_refuse_own");
    let demo_path = dir.join("source.netdemo");

    // Record a short valid `.netdemo` to open.
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 17, setup);
    let me = hub.add_client();
    let peer = hub.clients[me].peer;
    hub.server
        .world
        .resource_mut::<regia_net::replication::ServerReplication>()
        .set_wire(peer, regia_net::replication::ConnWire::Stream);
    start_recording(&mut hub.server.world, &demo_path, RecorderConfig::default()).expect("starts");
    hub.server.world.spawn((Replicated::default(), Health { hp: 42 }));
    hub.run(5);
    stop_recording(&mut hub.server.world).expect("stops");

    // Case A: client world with LocalPeer set, no session, and an own-stream recorder started before join.
    let own_path_a = dir.join("own_a.netdemo");
    let mut client = replay_world();
    client.insert_resource(LocalPeer(Some(PeerId(1))));
    start_recording(
        &mut client,
        &own_path_a,
        RecorderConfig {
            view: RecorderView::Own(PeerId(1)),
            ..RecorderConfig::default()
        },
    )
    .expect("starts own recorder");
    let err = NetReplayPlayer::open(&mut client, &demo_path, plain())
        .expect_err("replay open must refuse a world with a busy NetClientRecorder");
    assert_eq!(err.code(), "netdemo_session_active");
    assert_eq!(
        recorder_status(&client).view,
        Some(RecorderView::Own(PeerId(1))),
        "recorder stays intact after refused open"
    );
    let _ = stop_recording(&mut client);
    let player = NetReplayPlayer::open(&mut client, &demo_path, plain())
        .expect("open succeeds once own-stream recorder is stopped");
    player.close(&mut client);

    // Case B: live client recorded ticks, has no NetSession, and still has its own-stream recorder active.
    let own_path_b = dir.join("own_b.netdemo");
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 19, setup);
    let me = hub.add_client();
    let peer = hub.clients[me].peer;
    hub.server
        .world
        .resource_mut::<regia_net::replication::ServerReplication>()
        .set_wire(peer, regia_net::replication::ConnWire::Stream);
    start_recording(
        &mut hub.clients[me].world,
        &own_path_b,
        RecorderConfig {
            view: RecorderView::Own(peer),
            ..RecorderConfig::default()
        },
    )
    .expect("starts own recorder");
    hub.server.world.spawn((Replicated::default(), Health { hp: 7 }));
    hub.run(5);
    let err = NetReplayPlayer::open(&mut hub.clients[me].world, &demo_path, plain())
        .expect_err("replay open must refuse a client still recording its own stream");
    assert_eq!(err.code(), "netdemo_session_active");
    let summary = stop_recording(&mut hub.clients[me].world).expect("live own recording closes cleanly");
    assert!(summary.ticks >= 4);
    let player = NetReplayPlayer::open(&mut hub.clients[me].world, &demo_path, plain())
        .expect("open succeeds after stop_recording");
    player.close(&mut hub.clients[me].world);
}
