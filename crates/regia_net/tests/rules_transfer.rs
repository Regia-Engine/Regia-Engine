// SPDX-License-Identifier: MPL-2.0
//! Host-to-client gameplay rules transfer and mid-match prediction arming tests (ADR-17231).
//!
//! Exercises reliable chunked transfer under simulated packet loss (`NetConditioner`), integrity
//! and cap enforcement, mid-match exact-tick rule switches, legacy client compatibility, single
//! mismatch event and warning emission on game refusal, security boundaries, and three engine-side
//! mid-match join prediction fixes.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glam::Vec3;
use regia_app::{App, FixedTime, FixedUpdate, TimeUpdateStrategy};
use regia_ecs::prelude::*;
use regia_net::conditioner::{ConditionerConfig, NetConditioner};
use regia_net::crypto::CryptoMode;
use regia_net::link::{LinkClock, LinkOptions, NetLink, NetLinkPlugin};
use regia_net::play_feel::PredictionRunState;
use regia_net::predict::{ClientPrediction, InputCommand, NetInput, prediction_status, report_rules_hashes};
use regia_net::prelude::*;
use regia_net::replication::{NetPredicted, TransformReplication};
use regia_net::session::lifecycle::{
    ClientSessionEvent, ClientSessionState, HostOptions, LinkId, PeerState, ServerSessionEvent,
    SessionClient, SessionServer, SessionSettings,
};
use regia_net::session::manifest::ContentManifest;
use regia_net::session::net_session::{ConnectOptions, NetSession, NetSessionPlugin, SessionRules};
use regia_net::session::proto::{DisconnectReason, Hello, SessionMsg};
use regia_net::session::rules_transfer::{
    RULES_TRANSFER_WIRE_VERSION, RulesApplyResult, RulesMismatchEvent, RulesPayload, RulesSyncState,
    RulesTransferError, RulesTransferStatus, rules_bytes_hash,
};
use regia_net::socket::{DatagramSocket, LoopbackNet, LoopbackSocket};
use regia_net::{
    NetMode, NetOwner, NetPlayer, NetPlugin, NetRole, NetSettings, Replicate, Replicated, Tolerance,
    add_net_input, add_predicted_systems, predict,
};
use regia_scene::transform::Transform;

// ---- conditioned loopback socket (existing NetConditioner loss harness) -------------------------

struct ConditionedSocket {
    inner: LoopbackSocket,
    cond: Arc<Mutex<NetConditioner>>,
    clock: Arc<AtomicU64>,
}

impl ConditionedSocket {
    fn new(
        inner: LoopbackSocket,
        cfg: ConditionerConfig,
        clock: Arc<AtomicU64>,
    ) -> (Self, Arc<Mutex<NetConditioner>>) {
        let cond = Arc::new(Mutex::new(NetConditioner::new(cfg)));
        (
            Self {
                inner,
                cond: Arc::clone(&cond),
                clock,
            },
            cond,
        )
    }

    fn flush_due(&mut self) {
        let now = self.clock.load(Ordering::Relaxed);
        let due = self.cond.lock().expect("cond").release_due(now);
        for (bytes, dest) in due {
            let _ = self.inner.send_to(&bytes, dest);
        }
    }
}

impl DatagramSocket for ConditionedSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        let now = self.clock.load(Ordering::Relaxed);
        self.flush_due();
        let immediate = self.cond.lock().expect("cond").process(bytes.to_vec(), dest, now);
        for (pkt, to) in immediate {
            let _ = self.inner.send_to(&pkt, to);
        }
        Ok(())
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        self.flush_due();
        self.inner.recv_from(buf)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

fn lossy_config(seed: u64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        delay_ms: 25,
        jitter_ms: 10,
        loss: 0.08,
        duplicate: 0.02,
        reorder: 0.12,
        reorder_max_ms: 20,
        seed,
        ..ConditionerConfig::default()
    }
}

fn manifest(protocol_hash: u64) -> ContentManifest {
    ContentManifest::build(
        "0.9.0",
        "1.0.0",
        regia_net::NET_PROTOCOL_VERSION,
        protocol_hash,
        &[],
    )
}

fn sample_rules_bytes(version_tag: &str, size_bytes: usize) -> Vec<u8> {
    let mut out = format!("rules_v={version_tag};gravity=9.81;").into_bytes();
    let mut i = 0u32;
    while out.len() < size_bytes {
        let chunk = format!("param_{i}={};", i.wrapping_mul(2654435761) % 997);
        out.extend_from_slice(chunk.as_bytes());
        i += 1;
    }
    out.truncate(size_bytes);
    out
}

// ---- test SessionRules implementations ----------------------------------------------------------

#[derive(Resource, Default, Debug, Clone)]
struct AppliedRulesLog {
    calls: Vec<(u64, u64, usize)>, // (apply_tick, hash, len)
    last_bytes: Vec<u8>,
}

struct AcceptingRules {
    host_payload: Option<RulesPayload>,
}

impl SessionRules for AcceptingRules {
    fn serialize_rules(&mut self, _world: &World) -> Option<RulesPayload> {
        self.host_payload.clone()
    }

    fn apply_rules(&mut self, world: &mut World, bytes: &[u8], apply_tick: u64) -> RulesApplyResult {
        let hash = rules_bytes_hash(bytes);
        let mut log = world.get_resource_or_insert_with(AppliedRulesLog::default);
        log.calls.push((apply_tick, hash, bytes.len()));
        log.last_bytes = bytes.to_vec();
        RulesApplyResult::Applied { local_hash: hash }
    }
}

struct RefusingRules {
    local_hash: u64,
    reason: &'static str,
    calls: Arc<AtomicU64>,
}

impl SessionRules for RefusingRules {
    fn apply_rules(&mut self, _world: &mut World, _bytes: &[u8], _apply_tick: u64) -> RulesApplyResult {
        self.calls.fetch_add(1, Ordering::Relaxed);
        RulesApplyResult::Refused {
            local_hash: self.local_hash,
            reason: self.reason.to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default, Replicate)]
struct MoveInput {
    dx: i8,
}

impl NetInput for MoveInput {}

fn session_app(mode: NetMode, settings: SessionSettings, rules_hash: Option<u64>) -> App {
    let mut app = App::new();
    let net_settings = NetSettings {
        session: settings.clone(),
        ..NetSettings::default()
    };
    app.insert_resource(net_settings);
    app.add_plugins((NetPlugin { mode }, NetSessionPlugin));
    regia_net::add_net_input::<MoveInput>(app.world_mut()).expect("input");
    app.finish_plugins();
    {
        let mut s = app.world_mut().resource_mut::<NetSession>();
        s.set_settings(settings);
        s.set_manifest(manifest(0x55AA));
        s.set_rules_hash(rules_hash);
        s.set_manual_clock(0);
    }
    app
}

fn plain_settings() -> SessionSettings {
    SessionSettings {
        encryption: CryptoMode::Off,
        ..SessionSettings::default()
    }
}

// ---- Test 1: Join with different local rules under simulated loss -> hashes match & prediction armed

#[test]
fn join_with_different_local_rules_transfers_under_loss_and_arms_prediction() {
    let host_bytes = sample_rules_bytes("host_match_v1", 52 * 1024); // > 3 chunks (16 KiB each)
    let host_payload = RulesPayload::from_bytes(host_bytes.clone());
    let host_hash = host_payload.rules_hash;
    let client_old_hash = rules_bytes_hash(b"client_stale_rules");
    assert_ne!(host_hash, client_old_hash);

    let mut host_settings = plain_settings();
    host_settings.predict_on_rules_mismatch = false;
    let mut client_settings = plain_settings();
    // Explicitly disable prediction on mismatch so prediction ONLY stays armed if rules transfer
    // brings the hashes into agreement.
    client_settings.predict_on_rules_mismatch = false;

    let mut server = session_app(NetMode::DedicatedServer, host_settings, Some(host_hash));
    server
        .world_mut()
        .resource_mut::<NetSession>()
        .set_rules(AcceptingRules {
            host_payload: Some(host_payload.clone()),
        });
    server
        .world_mut()
        .resource_mut::<NetSession>()
        .set_rules_payload(Some(host_payload))
        .expect("payload fits");

    let mut client = session_app(NetMode::Client, client_settings, Some(client_old_hash));
    client
        .world_mut()
        .resource_mut::<NetSession>()
        .set_rules(AcceptingRules { host_payload: None });
    // Client starts with mismatched hashes reported before join: prediction would be Disabled.
    report_rules_hashes(client.world_mut(), client_old_hash, host_hash, true);
    assert_eq!(
        prediction_status(client.world()).state,
        PredictionRunState::Disabled,
        "before transfer, differing rules hashes disable prediction when predict_on_rules_mismatch=false"
    );

    let net = LoopbackNet::new();
    let clock = Arc::new(AtomicU64::new(0));
    let server_addr: SocketAddr = "127.0.0.1:7791".parse().expect("addr");
    let (s_sock, s_cond) = ConditionedSocket::new(
        net.bind(server_addr).expect("bind server"),
        lossy_config(101),
        Arc::clone(&clock),
    );
    let (c_sock, c_cond) = ConditionedSocket::new(
        net.bind("127.0.0.1:0".parse().expect("addr"))
            .expect("bind client"),
        lossy_config(202),
        Arc::clone(&clock),
    );

    server
        .world_mut()
        .resource_mut::<NetSession>()
        .host_on(s_sock, HostOptions::default(), true)
        .expect("host");
    client
        .world_mut()
        .resource_mut::<NetSession>()
        .connect_on(c_sock, server_addr, ConnectOptions::default())
        .expect("connect");

    let mut now_ms = 0u64;
    for _ in 0..400 {
        now_ms += 16;
        clock.store(now_ms, Ordering::Relaxed);
        server
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        client
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        server.update();
        client.update();
        if client.world().resource::<NetSession>().state() == ClientSessionState::InGame {
            break;
        }
    }

    assert_eq!(
        client.world().resource::<NetSession>().state(),
        ClientSessionState::InGame,
        "client must finish joining under simulated loss"
    );
    let total_dropped = s_cond.lock().expect("s").stats().dropped + c_cond.lock().expect("c").stats().dropped;
    assert!(
        total_dropped > 0,
        "loss harness must actually drop packets so reliable chunked retransmit is exercised"
    );

    let applied = client.world().resource::<AppliedRulesLog>();
    assert_eq!(applied.calls.len(), 1);
    assert_eq!(applied.calls[0], (0, host_hash, host_bytes.len()));
    assert_eq!(applied.last_bytes, host_bytes);

    let status = client.world().resource::<RulesTransferStatus>();
    assert_eq!(status.state, RulesSyncState::Synced);
    assert_eq!(status.reason, "ok");
    assert_eq!(status.local_rules_hash, Some(host_hash));
    assert_eq!(status.remote_rules_hash, Some(host_hash));
    assert_eq!(status.transfers_completed, 1);
    assert_eq!(status.transfers_rejected, 0);

    // After transfer, hashes match and prediction is armed (not Disabled).
    let pred = prediction_status(client.world());
    assert_ne!(pred.state, PredictionRunState::Disabled, "{pred:?}");
    assert!(!pred.rules_mismatch, "{pred:?}");
    assert_eq!(pred.local_rules_hash, Some(host_hash));
    assert_eq!(pred.remote_rules_hash, Some(host_hash));
}

// ---- Helper for direct SessionServer <-> SessionClient wire tampering tests ---------------------

fn drive_pair(
    server: &mut SessionServer,
    client: &mut SessionClient,
    now_ms: u64,
    mut intercept_s2c: impl FnMut(&mut Vec<u8>) -> bool,
) {
    for out in server.take_outgoing() {
        let mut bytes = out.bytes;
        if intercept_s2c(&mut bytes) {
            client.receive(&bytes, now_ms);
        }
    }
    for (_, bytes) in client.take_outgoing() {
        server.receive(LinkId(1), &bytes, now_ms);
    }
}

fn setup_server_and_client(
    server_settings: SessionSettings,
    client_settings: SessionSettings,
    host_payload: Option<RulesPayload>,
    client_hash: Option<u64>,
    client_wire_ver: u8,
) -> (SessionServer, SessionClient) {
    let mut s_manifest = manifest(0x1234);
    if let Some(ref p) = host_payload {
        s_manifest = s_manifest.with_rules(p.rules_hash);
    }
    let mut c_manifest = manifest(0x1234);
    if let Some(h) = client_hash {
        c_manifest = c_manifest.with_rules(h);
    }
    let mut server = SessionServer::new(server_settings, HostOptions::default(), s_manifest, [9; 32]);
    if let Some(p) = host_payload {
        server.set_rules_payload(Some(p)).expect("payload fits");
    }
    let mut client = SessionClient::new(client_settings);
    client.set_rules_transfer_version(client_wire_ver);
    client.set_local_rules_hash(client_hash);

    let hello = Hello {
        protocol_version: regia_net::NET_PROTOCOL_VERSION,
        protocol_hash: 0x1234,
        manifest: c_manifest,
        player_names: vec!["Player".to_owned()],
        password: None,
        auth: None,
        client_rate_bytes: 0,
        reconnect_token: None,
    };
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4444);
    server.link_up(LinkId(1), addr, 0);
    client.connect(hello, 0);
    client.link_up(0);
    (server, client)
}

// ---- Test 2: Corrupted transfer is rejected before apply hook -----------------------------------

#[test]
fn corrupted_transfer_is_rejected_before_apply_hook() {
    let payload = RulesPayload::from_bytes(sample_rules_bytes("corrupt_test", 24 * 1024));
    let client_hash = rules_bytes_hash(b"local_before_corrupt");
    let (mut server, mut client) = setup_server_and_client(
        SessionSettings::default(),
        SessionSettings::default(),
        Some(payload.clone()),
        Some(client_hash),
        RULES_TRANSFER_WIRE_VERSION,
    );

    let mut flipped = false;
    let mut rules_received_count = 0usize;
    let mut mismatches = Vec::new();
    for step in 0..10u64 {
        let now = step * 16;
        drive_pair(&mut server, &mut client, now, |bytes| {
            // Flip 1 bit inside the first RulesChunk payload (tag 18).
            if !flipped && bytes.first() == Some(&18) && bytes.len() > 20 {
                let last = bytes.len() - 1;
                bytes[last] ^= 0x01;
                flipped = true;
            }
            true
        });
        while let Some(ev) = client.poll_event() {
            match ev {
                ClientSessionEvent::LoadLevel { travel_id, .. } => client.level_loaded(travel_id, now),
                ClientSessionEvent::RulesReceived { .. } => rules_received_count += 1,
                ClientSessionEvent::RulesMismatch {
                    local_hash,
                    remote_hash,
                    reason,
                    ..
                } => mismatches.push((local_hash, remote_hash, reason)),
                _ => {}
            }
        }
        server.update(now);
        client.update(now);
    }

    assert!(flipped, "test must corrupt a RulesChunk on the wire");
    assert_eq!(
        rules_received_count, 0,
        "corrupted bytes must never reach the game's apply hook"
    );
    assert_eq!(
        client.state(),
        &ClientSessionState::InGame,
        "client stays connected on corrupt rules transfer"
    );
    assert_eq!(mismatches.len(), 1);
    assert_eq!(
        mismatches[0],
        (client_hash, payload.rules_hash, "corrupt_transfer".to_owned())
    );
    assert_eq!(
        client.rules_transfer_status().state,
        RulesSyncState::RulesMismatch
    );
    assert_eq!(client.rules_transfer_status().transfers_rejected, 1);

    let mut server_ack = None;
    while let Some(ev) = server.poll_event() {
        if let ServerSessionEvent::PeerRulesAck { accepted, reason, .. } = ev {
            server_ack = Some((accepted, reason));
        }
    }
    assert_eq!(server_ack, Some((false, "corrupt_transfer".to_owned())));
}

// ---- Test 3: Truncated transfer is rejected before apply hook -----------------------------------

#[test]
fn truncated_transfer_is_rejected_before_apply_hook() {
    let payload = RulesPayload::from_bytes(sample_rules_bytes("trunc_test", 40 * 1024));
    let client_hash = rules_bytes_hash(b"local_before_trunc");
    let (mut server, mut client) = setup_server_and_client(
        SessionSettings::default(),
        SessionSettings::default(),
        Some(payload.clone()),
        Some(client_hash),
        RULES_TRANSFER_WIRE_VERSION,
    );

    let mut chunk_seen = 0usize;
    let mut dropped_chunk = false;
    let mut rules_received_count = 0usize;
    let mut mismatches = Vec::new();
    for step in 0..10u64 {
        let now = step * 16;
        drive_pair(&mut server, &mut client, now, |bytes| {
            if bytes.first() == Some(&18) {
                chunk_seen += 1;
                if chunk_seen >= 2 {
                    dropped_chunk = true;
                    return false; // Truncate the remaining tail before InGame arrives.
                }
            }
            true
        });
        while let Some(ev) = client.poll_event() {
            match ev {
                ClientSessionEvent::LoadLevel { travel_id, .. } => client.level_loaded(travel_id, now),
                ClientSessionEvent::RulesReceived { .. } => rules_received_count += 1,
                ClientSessionEvent::RulesMismatch { reason, .. } => mismatches.push(reason),
                _ => {}
            }
        }
        server.update(now);
        client.update(now);
    }

    assert!(dropped_chunk);
    assert_eq!(
        rules_received_count, 0,
        "truncated transfer must never reach apply hook"
    );
    assert_eq!(client.state(), &ClientSessionState::InGame);
    assert_eq!(mismatches, vec!["truncated_transfer".to_owned()]);
}

// ---- Test 4: Oversize transfer is rejected on host and client before allocation -----------------

#[test]
fn oversize_transfer_is_rejected_on_host_and_client_before_allocation() {
    let small_cap = SessionSettings {
        rules_transfer_max_bytes: 1024,
        ..SessionSettings::default()
    };
    let mut server = SessionServer::new(
        small_cap.clone(),
        HostOptions::default(),
        manifest(0x1234),
        [3; 32],
    );
    let too_big = RulesPayload::from_bytes(vec![0xAB; 1025]);
    assert_eq!(
        server.set_rules_payload(Some(too_big.clone())),
        Err(RulesTransferError::Oversize { len: 1025, max: 1024 })
    );
    assert_eq!(
        server.broadcast_rules(too_big, 10),
        Err(RulesTransferError::Oversize { len: 1025, max: 1024 })
    );

    // Client-side: hostile server advertises total_bytes = u32::MAX (and 2048 > 1024 cap).
    let (mut srv, mut cli) = setup_server_and_client(
        SessionSettings::default(),
        small_cap,
        None,
        None,
        RULES_TRANSFER_WIRE_VERSION,
    );
    for step in 0..8u64 {
        let now = step * 16;
        drive_pair(&mut srv, &mut cli, now, |_| true);
        while let Some(ev) = cli.poll_event() {
            if let ClientSessionEvent::LoadLevel { travel_id, .. } = ev {
                cli.level_loaded(travel_id, now);
            }
        }
        srv.update(now);
        cli.update(now);
    }
    assert_eq!(cli.state(), &ClientSessionState::InGame);

    let hostile_begin = SessionMsg::RulesBegin {
        version: RULES_TRANSFER_WIRE_VERSION,
        transfer_id: 1,
        rules_hash: 0xDEAD_BEEF,
        payload_digest: [0x11; 32],
        total_bytes: u32::MAX,
        apply_tick: 0,
    }
    .encode()
    .expect("encode");
    cli.receive(&hostile_begin, 200);
    // Subsequent chunk for rejected oversize transfer is cleanly ignored.
    let hostile_chunk = SessionMsg::RulesChunk {
        version: RULES_TRANSFER_WIRE_VERSION,
        transfer_id: 1,
        offset: 0,
        bytes: vec![0; 64],
    }
    .encode()
    .expect("encode");
    cli.receive(&hostile_chunk, 216);

    let mut received = 0usize;
    let mut mismatches = Vec::new();
    while let Some(ev) = cli.poll_event() {
        match ev {
            ClientSessionEvent::RulesReceived { .. } => received += 1,
            ClientSessionEvent::RulesMismatch { reason, .. } => mismatches.push(reason),
            _ => {}
        }
    }
    assert_eq!(received, 0);
    assert_eq!(mismatches, vec!["oversize_transfer".to_owned()]);
    assert_eq!(cli.state(), &ClientSessionState::InGame);
}

// ---- Test 5: Mid-match rotation / edit resends under loss and switches on exact same sim tick ---

#[test]
fn mid_match_rotation_resends_under_loss_and_switches_on_same_sim_tick() {
    let v1_bytes = sample_rules_bytes("round_1", 20 * 1024);
    let v1 = RulesPayload::from_bytes(v1_bytes);
    let v2_bytes = sample_rules_bytes("round_2_rotated", 40 * 1024);
    let v2 = RulesPayload::from_bytes(v2_bytes.clone());
    assert_ne!(v1.rules_hash, v2.rules_hash);

    let mut settings = plain_settings();
    settings.predict_on_rules_mismatch = false;

    let mut server = session_app(NetMode::DedicatedServer, settings.clone(), Some(v1.rules_hash));
    server
        .world_mut()
        .resource_mut::<NetSession>()
        .set_rules_payload(Some(v1.clone()))
        .expect("v1 fits");

    let mut client = session_app(NetMode::Client, settings, Some(rules_bytes_hash(b"old_local")));
    client
        .world_mut()
        .resource_mut::<NetSession>()
        .set_rules(AcceptingRules { host_payload: None });

    let net = LoopbackNet::new();
    let clock = Arc::new(AtomicU64::new(0));
    let server_addr: SocketAddr = "127.0.0.1:7792".parse().expect("addr");
    let (s_sock, s_cond) = ConditionedSocket::new(
        net.bind(server_addr).expect("bind s"),
        lossy_config(303),
        Arc::clone(&clock),
    );
    let (c_sock, c_cond) = ConditionedSocket::new(
        net.bind("127.0.0.1:0".parse().expect("addr")).expect("bind c"),
        lossy_config(404),
        Arc::clone(&clock),
    );
    server
        .world_mut()
        .resource_mut::<NetSession>()
        .host_on(s_sock, HostOptions::default(), true)
        .expect("host");
    client
        .world_mut()
        .resource_mut::<NetSession>()
        .connect_on(c_sock, server_addr, ConnectOptions::default())
        .expect("connect");

    let mut now_ms = 0u64;
    for _ in 0..300 {
        now_ms += 16;
        clock.store(now_ms, Ordering::Relaxed);
        server
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        client
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        server.update();
        client.update();
        if client.world().resource::<NetSession>().state() == ClientSessionState::InGame {
            break;
        }
    }
    assert_eq!(
        client.world().resource::<NetSession>().state(),
        ClientSessionState::InGame
    );
    assert_eq!(
        client.world().resource::<RulesTransferStatus>().local_rules_hash,
        Some(v1.rules_hash)
    );

    // Mid-match: advance both sides to sim tick 60, then broadcast v2 scheduled for apply_tick = 140.
    let apply_tick = 140u64;
    server
        .world_mut()
        .resource_mut::<NetSession>()
        .advance_sim_tick(60);
    client
        .world_mut()
        .resource_mut::<NetSession>()
        .advance_sim_tick(60);
    server
        .world_mut()
        .resource_mut::<NetSession>()
        .broadcast_rules(v2.clone(), apply_tick)
        .expect("broadcast v2");

    let mut host_activated_at: Option<u64> = None;
    let mut client_applied_at: Option<u64> = None;

    for sim_tick in 61..=150u64 {
        now_ms += 16;
        clock.store(now_ms, Ordering::Relaxed);
        server
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        client
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        server
            .world_mut()
            .resource_mut::<NetSession>()
            .advance_sim_tick(sim_tick);
        client
            .world_mut()
            .resource_mut::<NetSession>()
            .advance_sim_tick(sim_tick);
        server.update();
        client.update();

        for ev in &server.world().resource::<regia_net::NetSessionEvents>().server {
            if let ServerSessionEvent::RulesActivated { rules_hash, .. } = ev
                && *rules_hash == v2.rules_hash
            {
                host_activated_at = Some(sim_tick);
            }
        }
        for ev in &client.world().resource::<regia_net::NetSessionEvents>().client {
            if let ClientSessionEvent::RulesApplied { rules_hash, .. } = ev
                && *rules_hash == v2.rules_hash
            {
                client_applied_at = Some(sim_tick);
            }
        }

        if sim_tick < apply_tick {
            assert!(
                host_activated_at.is_none(),
                "host must not switch before apply_tick {apply_tick}"
            );
            assert!(
                client_applied_at.is_none(),
                "client must not switch before apply_tick {apply_tick}"
            );
        }
    }

    assert_eq!(host_activated_at, Some(apply_tick));
    assert_eq!(client_applied_at, Some(apply_tick));
    assert!(
        s_cond.lock().expect("s").stats().dropped + c_cond.lock().expect("c").stats().dropped > 0,
        "mid-match transfer must exercise reliable resend under loss"
    );
    assert_eq!(
        server
            .world()
            .resource::<NetSession>()
            .rules_payload()
            .map(|p| p.rules_hash),
        Some(v2.rules_hash)
    );
    assert_eq!(client.world().resource::<AppliedRulesLog>().last_bytes, v2_bytes);
    let pred = prediction_status(client.world());
    assert!(!pred.rules_mismatch);
    assert_ne!(pred.state, PredictionRunState::Disabled);
    assert_eq!(pred.local_rules_hash, Some(v2.rules_hash));
    assert_eq!(pred.remote_rules_hash, Some(v2.rules_hash));
}

// ---- Test 6: Legacy client (version 0) connects with fallback; future version never crashes -----

#[test]
fn old_client_without_rules_transfer_connects_with_fallback_and_future_version_does_not_crash() {
    let payload = RulesPayload::from_bytes(sample_rules_bytes("host_v1", 20 * 1024));
    // Server has a rules payload (without @rules in manifest, or dev_allow_content_mismatch).
    let srv_settings = SessionSettings {
        dev_allow_content_mismatch: true,
        ..SessionSettings::default()
    };
    let (mut server, mut legacy_client) = setup_server_and_client(
        srv_settings,
        SessionSettings::default(),
        Some(payload),
        Some(rules_bytes_hash(b"different_old_client")),
        0, // Legacy client: sends Hello with zero trailer bytes.
    );
    server.set_dev_build(true);

    let mut sent_rules_msgs = 0usize;
    for step in 0..10u64 {
        let now = step * 16;
        drive_pair(&mut server, &mut legacy_client, now, |bytes| {
            if matches!(bytes.first(), Some(&17 | &18)) {
                sent_rules_msgs += 1;
            }
            true
        });
        while let Some(ev) = legacy_client.poll_event() {
            if let ClientSessionEvent::LoadLevel { travel_id, .. } = ev {
                legacy_client.level_loaded(travel_id, now);
            }
        }
        server.update(now);
        legacy_client.update(now);
    }

    assert_eq!(
        sent_rules_msgs, 0,
        "server must never send RulesBegin/RulesChunk to a legacy client (version 0)"
    );
    assert_eq!(
        legacy_client.state(),
        &ClientSessionState::InGame,
        "legacy client finishes joining cleanly with fallback"
    );

    // Future wire version (version = 2) arriving on a v1 client must NOT cause MalformedPacket.
    let (mut s2, mut v1_client) = setup_server_and_client(
        SessionSettings::default(),
        SessionSettings::default(),
        None,
        None,
        RULES_TRANSFER_WIRE_VERSION,
    );
    for step in 0..8u64 {
        let now = step * 16;
        drive_pair(&mut s2, &mut v1_client, now, |_| true);
        while let Some(ev) = v1_client.poll_event() {
            if let ClientSessionEvent::LoadLevel { travel_id, .. } = ev {
                v1_client.level_loaded(travel_id, now);
            }
        }
        s2.update(now);
        v1_client.update(now);
    }
    assert_eq!(v1_client.state(), &ClientSessionState::InGame);
    // Synthetic v2 RulesBegin with arbitrary trailing bytes (future format).
    let future_begin = vec![17u8, 2u8, 0xAA, 0xBB, 0xCC, 0xDD];
    let future_chunk = vec![18u8, 2u8, 0x11, 0x22];
    v1_client.receive(&future_begin, 200);
    v1_client.receive(&future_chunk, 216);
    assert_eq!(
        v1_client.state(),
        &ClientSessionState::InGame,
        "unknown rules-transfer version must never disconnect or crash the client"
    );
    let mut reasons = Vec::new();
    while let Some(ev) = v1_client.poll_event() {
        if let ClientSessionEvent::RulesMismatch { reason, .. } = ev {
            reasons.push(reason);
        }
    }
    assert_eq!(reasons, vec!["unsupported_version".to_owned()]);
}

// ---- Test 7: Game refusal stays connected, raises one typed event, logs once (no spam) ----------

struct WarningCounter(Arc<AtomicU64>);

struct MsgVisitor(String);

impl tracing::field::Visit for MsgVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0 = value.to_owned();
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarningCounter {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        let mut v = MsgVisitor(String::new());
        event.record(&mut v);
        if v.0.contains("net.rules_mismatch") {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn game_refusal_keeps_client_connected_emits_single_event_and_no_log_spam() {
    use tracing_subscriber::layer::SubscriberExt;

    let warn_count = Arc::new(AtomicU64::new(0));
    let subscriber = tracing_subscriber::registry().with(WarningCounter(Arc::clone(&warn_count)));
    // Keep a second live dispatcher and rebuild callsite interest so parallel test threads with
    // no subscriber cannot cache `Interest::never()` for `net.rules_mismatch` (ADR-11011).
    let _second_dispatcher = tracing::Dispatch::new(tracing_subscriber::registry());
    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();

        let host_payload = RulesPayload::from_bytes(sample_rules_bytes("requires_dlc_pack", 24 * 1024));
        let host_hash = host_payload.rules_hash;
        let client_hash = rules_bytes_hash(b"base_only_rules");
        let apply_calls = Arc::new(AtomicU64::new(0));

        let mut server = session_app(NetMode::DedicatedServer, plain_settings(), Some(host_hash));
        server
            .world_mut()
            .resource_mut::<NetSession>()
            .set_rules_payload(Some(host_payload))
            .expect("payload fits");

        let mut client = session_app(NetMode::Client, plain_settings(), Some(client_hash));
        client
            .world_mut()
            .resource_mut::<NetSession>()
            .set_rules(RefusingRules {
                local_hash: client_hash,
                reason: "missing_content",
                calls: Arc::clone(&apply_calls),
            });

        let net = LoopbackNet::new();
        let clock = Arc::new(AtomicU64::new(0));
        let server_addr: SocketAddr = "127.0.0.1:7793".parse().expect("addr");
        let (s_sock, _) = ConditionedSocket::new(
            net.bind(server_addr).expect("bind s"),
            lossy_config(505),
            Arc::clone(&clock),
        );
        let (c_sock, _) = ConditionedSocket::new(
            net.bind("127.0.0.1:0".parse().expect("addr")).expect("bind c"),
            lossy_config(606),
            Arc::clone(&clock),
        );

        server
            .world_mut()
            .resource_mut::<NetSession>()
            .host_on(s_sock, HostOptions::default(), true)
            .expect("host");
        client
            .world_mut()
            .resource_mut::<NetSession>()
            .connect_on(c_sock, server_addr, ConnectOptions::default())
            .expect("connect");

        let mut now_ms = 0u64;
        let mut emitted_events: Vec<RulesMismatchEvent> = Vec::new();
        let mut in_game_ticks = 0u32;

        for _ in 0..450 {
            now_ms += 16;
            clock.store(now_ms, Ordering::Relaxed);
            server
                .world_mut()
                .resource_mut::<NetSession>()
                .set_manual_clock(now_ms);
            client
                .world_mut()
                .resource_mut::<NetSession>()
                .set_manual_clock(now_ms);
            server.update();
            client.update();

            let mut msgs = client.world_mut().resource_mut::<Messages<RulesMismatchEvent>>();
            emitted_events.extend(msgs.drain());

            if client.world().resource::<NetSession>().state() == ClientSessionState::InGame {
                in_game_ticks += 1;
                if in_game_ticks >= 60 {
                    break;
                }
            }
        }

        assert_eq!(
            client.world().resource::<NetSession>().state(),
            ClientSessionState::InGame,
            "refusal must keep the client connected"
        );
        assert_eq!(apply_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            emitted_events.len(),
            1,
            "refusal must raise exactly one RulesMismatchEvent across 60 ticks: {emitted_events:?}"
        );
        assert_eq!(emitted_events[0].local_hash, client_hash);
        assert_eq!(emitted_events[0].remote_hash, host_hash);
        assert_eq!(emitted_events[0].reason, "missing_content");
        assert_eq!(
            warn_count.load(Ordering::Relaxed),
            1,
            "net.rules_mismatch warning must log once, never per tick"
        );

        let status = client.world().resource::<RulesTransferStatus>();
        assert_eq!(status.state, RulesSyncState::RulesMismatch);
        assert_eq!(status.reason, "missing_content");
        assert_eq!(status.local_rules_hash, Some(client_hash));
        assert_eq!(status.remote_rules_hash, Some(host_hash));

        // Existing fallback stays intact (default predict_on_rules_mismatch = true keeps prediction
        // allowed under mismatch rather than silently disabling it).
        let pred = prediction_status(client.world());
        assert!(pred.rules_mismatch);
        assert_ne!(pred.state, PredictionRunState::Disabled);
    });
}

// ---- Test 8: Security — unjoined client ignores rules; server disconnects client pushing rules --

#[test]
fn security_host_only_and_server_rejects_client_pushed_rules() {
    // 1. Unjoined client (Disconnected and Handshaking) ignores injected RulesBegin/RulesChunk.
    let mut unjoined = SessionClient::new(SessionSettings::default());
    let payload = RulesPayload::from_bytes(b"rogue_rules".to_vec());
    let begin = SessionMsg::RulesBegin {
        version: RULES_TRANSFER_WIRE_VERSION,
        transfer_id: 1,
        rules_hash: payload.rules_hash,
        payload_digest: payload.digest(),
        total_bytes: payload.len() as u32,
        apply_tick: 0,
    }
    .encode()
    .expect("encode");
    let chunk = SessionMsg::RulesChunk {
        version: RULES_TRANSFER_WIRE_VERSION,
        transfer_id: 1,
        offset: 0,
        bytes: payload.bytes.clone(),
    }
    .encode()
    .expect("encode");

    unjoined.receive(&begin, 0);
    unjoined.receive(&chunk, 0);
    assert_eq!(unjoined.rules_transfer_status().state, RulesSyncState::Idle);
    assert!(unjoined.poll_event().is_none());

    // 2. Server disconnects a peer that tries to send RulesBegin or RulesChunk.
    let (mut server, mut client) = setup_server_and_client(
        SessionSettings::default(),
        SessionSettings::default(),
        None,
        None,
        RULES_TRANSFER_WIRE_VERSION,
    );
    for step in 0..8u64 {
        let now = step * 16;
        drive_pair(&mut server, &mut client, now, |_| true);
        while let Some(ev) = client.poll_event() {
            if let ClientSessionEvent::LoadLevel { travel_id, .. } = ev {
                client.level_loaded(travel_id, now);
            }
        }
        server.update(now);
        client.update(now);
    }
    assert_eq!(server.peer_state(PeerId(1)), Some(PeerState::InGame));

    server.receive(LinkId(1), &begin, 200);
    assert_eq!(
        server.peer_state(PeerId(1)),
        None,
        "server must immediately disconnect a client pushing RulesBegin"
    );
    let mut left_reason = None;
    while let Some(ev) = server.poll_event() {
        if let ServerSessionEvent::PlayerLeft { reason, .. } = ev {
            left_reason = Some(reason);
        }
    }
    assert_eq!(left_reason, Some(DisconnectReason::MalformedPacket));

    // 3. Replayed / non-monotonic transfer_id on a joined client is rejected without touching apply.
    let (mut s2, mut c2) = setup_server_and_client(
        SessionSettings::default(),
        SessionSettings::default(),
        Some(payload.clone()),
        Some(0x1111),
        RULES_TRANSFER_WIRE_VERSION,
    );
    for step in 0..8u64 {
        let now = step * 16;
        drive_pair(&mut s2, &mut c2, now, |_| true);
        while let Some(ev) = c2.poll_event() {
            match ev {
                ClientSessionEvent::LoadLevel { travel_id, .. } => c2.level_loaded(travel_id, now),
                ClientSessionEvent::RulesReceived {
                    transfer_id, bytes, ..
                } => {
                    c2.complete_rules_apply(
                        transfer_id,
                        RulesApplyResult::Applied {
                            local_hash: rules_bytes_hash(&bytes),
                        },
                    );
                }
                _ => {}
            }
        }
        s2.update(now);
        c2.update(now);
    }
    assert_eq!(c2.rules_transfer_status().state, RulesSyncState::Synced);
    // Replay transfer_id = 1 (already used).
    c2.receive(&begin, 300);
    c2.receive(&chunk, 300);
    let mut replay_received = 0usize;
    let mut replay_reason = None;
    while let Some(ev) = c2.poll_event() {
        match ev {
            ClientSessionEvent::RulesReceived { .. } => replay_received += 1,
            ClientSessionEvent::RulesMismatch { reason, .. } => replay_reason = Some(reason),
            _ => {}
        }
    }
    assert_eq!(replay_received, 0);
    assert_eq!(replay_reason.as_deref(), Some("invalid_transfer_id"));
}

// ---- Prediction startup and recovery when joining a match in progress ---------------------------

#[derive(Debug)]
struct PredLinkGame;

impl NetGame for PredLinkGame {
    type Message = regia_net::bridge::NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.rules_transfer_pred";
    const PROTOCOL_VERSION: u32 = 1;
}

fn step_pawn(
    mut q: Query<(&mut Transform, &NetOwner), With<NetPredicted>>,
    players: Query<(&NetPlayer, &InputCommand<MoveInput>)>,
) {
    for (mut tf, owner) in &mut q {
        for (player, cmd) in &players {
            if player.id.peer == owner.0 {
                tf.translation.x += f32::from(cmd.value.dx) * 0.25;
            }
        }
    }
}

fn build_pred_link_app(mode: NetMode, predict_on_rules_mismatch: bool) -> App {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut().resource_mut::<FixedTime>().max_substeps = FixedTime::default().max_substeps;
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(16_667)));
    let mut settings = NetSettings::default();
    settings.replication.send_every_ticks = 1;
    settings.session.encryption = CryptoMode::Off;
    settings.session.predict_on_rules_mismatch = predict_on_rules_mismatch;
    app.insert_resource(settings);
    app.add_plugins((NetPlugin { mode }, NetLinkPlugin));
    add_net_input::<MoveInput>(app.world_mut()).expect("input");
    predict::<Transform>(app.world_mut(), Tolerance::pose(0.02, 0.02)).expect("predict");
    add_predicted_systems(app.world_mut(), step_pawn);
    app.add_systems(FixedUpdate, || {});
    app.finish_plugins();
    app
}

fn manual_link_opts(label: &str) -> LinkOptions {
    LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        tick_rate_hz: 60,
        crypto: CryptoMode::Off,
        label: label.to_owned(),
        ..LinkOptions::default()
    }
}

fn drive_pred_pair(server: &mut App, client: &mut App, now_us: &mut u64, ticks: usize) {
    for _ in 0..ticks {
        *now_us += 16_667;
        server
            .world_mut()
            .resource_mut::<NetLink>()
            .set_manual_time_us(*now_us);
        client
            .world_mut()
            .resource_mut::<NetLink>()
            .set_manual_time_us(*now_us);
        server.update();
        client.update();
    }
}

/// Cause 7A (Requirement #7): a client joining mid-match over `NetLink` on an 80 ms WAN link
/// must arm prediction from `NetClient::handshake_rtt_ms` immediately on its first authoritative
/// state frame instead of stalling in `WaitingForRtt` for an extra full round trip.
#[test]
fn mid_match_join_arms_prediction_from_handshake_rtt_without_extra_rtt() {
    let wan_opts = |label: &str, seed: u64| {
        let mut opts = manual_link_opts(label);
        opts.conditioner = ConditionerConfig {
            enabled: true,
            delay_ms: 40,
            seed,
            ..ConditionerConfig::default()
        };
        opts
    };

    let net = LoopbackNet::new();
    let server_addr: SocketAddr = "127.0.0.1:7811".parse().expect("addr");
    let mut server = build_pred_link_app(NetMode::DedicatedServer, true);
    server
        .world_mut()
        .resource_mut::<NetLink>()
        .host::<PredLinkGame>(
            Box::new(net.bind(server_addr).expect("bind s")),
            &wan_opts("host", 71),
        )
        .expect("host");

    // Advance the server 60 ticks so the client joins mid-match.
    let mut now_us = 0u64;
    for _ in 0..60 {
        now_us += 16_667;
        server
            .world_mut()
            .resource_mut::<NetLink>()
            .set_manual_time_us(now_us);
        server.update();
    }

    let mut client = build_pred_link_app(NetMode::Client, true);
    client
        .world_mut()
        .resource_mut::<NetLink>()
        .connect::<PredLinkGame>(
            Box::new(net.bind("127.0.0.1:0".parse().expect("addr")).expect("bind c")),
            server_addr,
            &wan_opts("client", 72),
        )
        .expect("connect");

    // Spawn the joining client's own predicted pawn as soon as it connects.
    let mut spawned = false;
    let mut ticks_waiting_for_rtt = 0u32;
    for _ in 0..120 {
        drive_pred_pair(&mut server, &mut client, &mut now_us, 1);
        for ev in server.world_mut().resource_mut::<NetLink>().take_events() {
            if let regia_net::link::LinkEvent::Joined { peer, .. } = ev
                && !spawned
            {
                server.world_mut().spawn((
                    Replicated {
                        transform: TransformReplication::Movement,
                        ..Replicated::default()
                    },
                    NetOwner(peer),
                    NetRole::Predicted,
                    NetPredicted,
                    Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
                ));
                spawned = true;
            }
        }
        let status = prediction_status(client.world());
        if status.state == PredictionRunState::WaitingForRtt {
            ticks_waiting_for_rtt += 1;
        }
        if status.state == PredictionRunState::Active {
            break;
        }
    }

    assert!(spawned, "client must connect mid-match");
    let status = prediction_status(client.world());
    assert_eq!(
        status.state,
        PredictionRunState::Active,
        "client joining mid-match on WAN must arm prediction immediately from handshake RTT instead of stalling in WaitingForRtt: {status:?}"
    );
    assert_eq!(
        ticks_waiting_for_rtt, 0,
        "prediction must arm on the very first state frame with zero ticks spent in WaitingForRtt (waited {ticks_waiting_for_rtt})"
    );
}

/// Cause 7B (Requirement #7): disconnecting from a server after a rules mismatch must clear
/// `ClientPrediction::rules_hashes` so stale hashes do not leave prediction `Disabled` on the
/// next server.
#[test]
fn disconnect_clears_stale_rules_hashes_for_next_server() {
    let mut client_settings = plain_settings();
    client_settings.predict_on_rules_mismatch = false;

    let host_a_payload = RulesPayload::from_bytes(b"server_a_rules".to_vec());
    let mut server_a = session_app(
        NetMode::DedicatedServer,
        plain_settings(),
        Some(host_a_payload.rules_hash),
    );
    server_a
        .world_mut()
        .resource_mut::<NetSession>()
        .set_rules_payload(Some(host_a_payload))
        .expect("fit");

    let client_hash = rules_bytes_hash(b"client_rules");
    let mut client = session_app(NetMode::Client, client_settings, Some(client_hash));
    client
        .world_mut()
        .resource_mut::<NetSession>()
        .set_rules(RefusingRules {
            local_hash: client_hash,
            reason: "missing_content",
            calls: Arc::new(AtomicU64::new(0)),
        });

    let net = LoopbackNet::new();
    let addr_a: SocketAddr = "127.0.0.1:7812".parse().expect("addr");
    server_a
        .world_mut()
        .resource_mut::<NetSession>()
        .host_on(net.bind(addr_a).expect("bind"), HostOptions::default(), true)
        .expect("host a");
    client
        .world_mut()
        .resource_mut::<NetSession>()
        .connect_on(
            net.bind("127.0.0.1:0".parse().expect("addr")).expect("bind"),
            addr_a,
            ConnectOptions::default(),
        )
        .expect("connect a");

    let mut now_ms = 0u64;
    for _ in 0..80 {
        now_ms += 16;
        server_a
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        client
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        server_a.update();
        client.update();
        if client.world().resource::<NetSession>().state() == ClientSessionState::InGame {
            break;
        }
    }
    assert_eq!(
        prediction_status(client.world()).state,
        PredictionRunState::Disabled,
        "refusal on server A disables prediction when predict_on_rules_mismatch=false"
    );

    // Disconnect from server A.
    client.world_mut().resource_mut::<NetSession>().disconnect();
    for _ in 0..40 {
        now_ms += 16;
        server_a
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        client
            .world_mut()
            .resource_mut::<NetSession>()
            .set_manual_clock(now_ms);
        server_a.update();
        client.update();
        if matches!(
            client.world().resource::<NetSession>().state(),
            ClientSessionState::Disconnected(_)
        ) {
            break;
        }
    }

    assert!(
        client
            .world()
            .resource::<ClientPrediction>()
            .rules_hashes()
            .is_none(),
        "disconnecting must clear stale rules_hashes so the next server does not inherit a Disabled state"
    );
    assert_ne!(
        prediction_status(client.world()).state,
        PredictionRunState::Disabled
    );
}

/// Cause 7C (Requirement #7): re-arming prediction after rules synchronize (transitioning from
/// `Disabled` to enabled) must adopt predicted entities cleanly with zero rollback resets and
/// zero visual snaps.
#[test]
fn reenabling_prediction_after_rules_sync_adopts_without_reset_or_snap() {
    let net = LoopbackNet::new();
    let server_addr: SocketAddr = "127.0.0.1:7813".parse().expect("addr");
    let mut server = build_pred_link_app(NetMode::DedicatedServer, false);
    server
        .world_mut()
        .resource_mut::<NetLink>()
        .host::<PredLinkGame>(
            Box::new(net.bind(server_addr).expect("bind s")),
            &manual_link_opts("host"),
        )
        .expect("host");

    let mut client = build_pred_link_app(NetMode::Client, false);
    // Start mismatched with predict_on_rules_mismatch = false so prediction begins Disabled.
    report_rules_hashes(client.world_mut(), 0x1111, 0x2222, true);
    client
        .world_mut()
        .resource_mut::<NetLink>()
        .connect::<PredLinkGame>(
            Box::new(net.bind("127.0.0.1:0".parse().expect("addr")).expect("bind c")),
            server_addr,
            &manual_link_opts("client"),
        )
        .expect("connect");

    let mut now_us = 0u64;
    let mut spawned = false;
    for _ in 0..30 {
        drive_pred_pair(&mut server, &mut client, &mut now_us, 1);
        for ev in server.world_mut().resource_mut::<NetLink>().take_events() {
            if let regia_net::link::LinkEvent::Joined { peer, .. } = ev
                && !spawned
            {
                server.world_mut().spawn((
                    Replicated {
                        transform: TransformReplication::Movement,
                        ..Replicated::default()
                    },
                    NetOwner(peer),
                    NetRole::Predicted,
                    NetPredicted,
                    Transform::from_translation(Vec3::new(5.0, 0.0, 0.0)),
                ));
                spawned = true;
            }
        }
    }
    assert!(spawned);
    // Drive 20 ticks while disabled (and also seed transport RTT so clock has started).
    regia_net::predict::set_transport_rtt(client.world_mut(), 16.0, 0.0);
    drive_pred_pair(&mut server, &mut client, &mut now_us, 20);
    assert_eq!(
        prediction_status(client.world()).state,
        PredictionRunState::Disabled
    );

    // Rules now synchronize -> prediction re-arms.
    report_rules_hashes(client.world_mut(), 0x2222, 0x2222, true);
    drive_pred_pair(&mut server, &mut client, &mut now_us, 20);

    let status = prediction_status(client.world());
    assert_eq!(status.state, PredictionRunState::Active, "{status:?}");
    let cp = client.world().resource::<ClientPrediction>();
    assert_eq!(
        cp.stats.resets, 0,
        "re-arming prediction after rules sync must adopt cleanly with zero resets (got {})",
        cp.stats.resets
    );
    assert_eq!(
        cp.snaps_over_25cm(),
        0,
        "re-arming prediction after rules sync must not cause visual snaps"
    );
}

#[test]
fn host_game_hooks_serialize_rules_propagates_through_server_host_start_and_rotation() {
    use regia_net::server_host::{
        AppHostGame, CliOverrides, HostGameHooks, HostTransport, ServerHost, TestClock,
    };

    #[derive(Resource, Clone)]
    struct ActiveMatchRules(RulesPayload);

    fn read_rules(world: &World) -> Option<RulesPayload> {
        world.get_resource::<ActiveMatchRules>().map(|r| r.0.clone())
    }

    let dir = regia_test_utils::unique_temp_dir("rules-transfer-host");
    std::fs::write(
        dir.join("server.toml"),
        "format_version = 1\n[levels]\nrotation = [\"levels/a.level.ron\", \"levels/b.level.ron\"]\n",
    )
    .expect("server.toml");

    let r1 = RulesPayload::from_bytes(b"map=a;gravity=9.8".to_vec());
    let r2 = RulesPayload::from_bytes(b"map=b;gravity=4.9".to_vec());
    assert_ne!(r1.rules_hash, r2.rules_hash);

    let mut app = App::new();
    app.add_plugins(NetSessionPlugin);
    app.insert_resource(ActiveMatchRules(r1.clone()));
    let mut hooks = HostGameHooks::default();
    hooks.set_serialize_rules(read_rules);
    app.insert_resource(hooks);

    let mut game = AppHostGame::new(app);
    let clock = TestClock::new();
    let mut host =
        ServerHost::new(&dir, CliOverrides::default(), Box::new(|_| None), Box::new(clock)).expect("host");
    host.start(&mut game, HostTransport::Local).expect("start");
    assert_eq!(
        game.app
            .world()
            .resource::<NetSession>()
            .rules_payload()
            .map(|p| p.rules_hash),
        Some(r1.rules_hash)
    );

    // Update rules and rotate level -> ServerHost syncs the new rules payload before travel.
    game.app.world_mut().insert_resource(ActiveMatchRules(r2.clone()));
    host.next_level(&mut game).expect("rotate");
    assert_eq!(
        game.app
            .world()
            .resource::<NetSession>()
            .rules_payload()
            .map(|p| p.rules_hash),
        Some(r2.rules_hash)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
