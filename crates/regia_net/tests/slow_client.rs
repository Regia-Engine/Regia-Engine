// SPDX-License-Identifier: MPL-2.0
//! Headless reproduction and verification suite for slow and uneven-FPS clients (ADR-17190).
//!
//! Covers:
//! 1. Full 60/30/20/10 fps and uneven-hitch (165-240 ms) matrix against a 60 Hz listen server
//!    (`NetPlugin` + `NetLinkPlugin` + `NetInterest` + moving replicated entities + predicted
//!    player + periodic reliable stream traffic) over ~111 ms RTT alongside a ~6 ms RTT LAN seat,
//!    with frame-independent 16 ms I/O pumping (`NetLink::pump_io_at`).
//! 2. Host-side graceful degradation (`SlowSeatPolicy` / `SeatHealth`) against an unpatched
//!    frame-coupled slow client (no client I/O pump), verifying per-seat coalescing, LAN/60 fps
//!    isolation, `NetAgentState` reporting, and hysteresis recovery.
//! 3. Real native `LinkClock::Wall` background `IoPumpThread` keeping ACKs flowing during a 350 ms
//!    main-thread stall and joining cleanly on teardown.
//! 4. `ExternalReplication` slow-seat degradation and `publish_stats` `SeatHealth` export.
//! 5. ECS-free `ClientIoHandle` + `NetClient::pump_io`: `MAX_STREAM_DATA` flow-control credits
//!    under a 32 KiB stream window (`stream_blocked == 0`, `credit_limited_ms == 0` with pump vs
//!    credit-starved without) and catch-up input coalescing.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glam::Vec3;
use regia_app::{App, FixedTime, FixedUpdate, PostUpdate, PreUpdate, TimeUpdateStrategy};
use regia_ecs::prelude::*;
use regia_net::bits::BitReader;
use regia_net::bridge::NetFrame;
use regia_net::conditioner::{ConditionerConfig, NetConditioner};
use regia_net::external_replication::{
    ExternalClass, ExternalConfig, ExternalInterpolator, ExternalReplication, ExternalSource,
    InterpolatorConfig, NetExternalStats,
};
use regia_net::io_pump::{ClientIoHandle, IoPumpConfig};
use regia_net::link::{LinkClock, LinkEvent, LinkOptions, NetLink, NetLinkPlugin};
use regia_net::message::{Direction, NetMessage, NetSender, ToOwnerMessage, register_net_message};
use regia_net::predict::{ClientPrediction, InputCommand, NetInput, PredictionCx, Tolerance};
use regia_net::replication::{ClientReplication, NetPredicted, ReplicateOptions, ServerReplication};
use regia_net::runtime::NetNode;
use regia_net::slow_seat::{SeatHealth, SeatTransportSample, SlowSeatPolicy};
use regia_net::snapshot_delta::{FieldDef, FieldKind, FieldValue, SnapshotSchema};
use regia_net::*;
use regia_scene::transform::Transform;

const TAG_ACK: u8 = 4;
const TAG_INPUT: u8 = 5;

struct HarnessGame;
impl NetGame for HarnessGame {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "test.slow_client";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Moving world unit replicated to every client.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct UnitState {
    hp: u32,
    ammo: u32,
    seq: u32,
    #[replicate(quantize(min = -2000.0, max = 2000.0, bits = 16))]
    heading: f32,
}

/// Periodic reliable stream message (exercises `MAX_STREAM_DATA` flow-control credit).
#[derive(Clone, Debug, PartialEq, Replicate)]
struct StreamChunk {
    seq: u32,
    payload: Vec<u8>,
}

impl NetMessage for StreamChunk {
    const DIRECTION: Direction = Direction::ToOwner;
    const CHANNEL: regia_net::message::Channel = regia_net::message::Channel::ReliableOrdered;
}
impl ToOwnerMessage for StreamChunk {}

/// Client prediction input for the player's own unit.
#[derive(Clone, Debug, Default, PartialEq, Replicate)]
struct PilotInput {
    throttle: i8,
    steer: i8,
    fire: bool,
}

impl NetInput for PilotInput {
    fn on_missing(last: &Self) -> Self {
        Self {
            fire: false,
            ..last.clone()
        }
    }
}

/// Predicted velocity component on the player entity.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct PilotMotion {
    vx: f32,
    vz: f32,
}

type PredictedPilotQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut PilotMotion,
        &'static mut Transform,
        Option<&'static NetOwner>,
        Option<&'static NetRole>,
    ),
    With<NetPredicted>,
>;

fn step_pilot(
    cx: PredictionCx,
    inputs: Query<(&NetPlayer, &InputCommand<PilotInput>)>,
    mut q: PredictedPilotQuery<'_, '_>,
) {
    for (mut motion, mut tf, owner, role) in &mut q {
        if !cx.simulates(role) {
            continue;
        }
        let cmd = cx
            .owner_player(owner)
            .and_then(|p| inputs.iter().find(|(np, _)| np.id == p).map(|(_, c)| &c.value))
            .cloned()
            .unwrap_or_default();
        motion.vx = f32::from(cmd.steer) * 0.5;
        motion.vz = f32::from(cmd.throttle) * 0.5;
        tf.translation.x += motion.vx * (1.0 / 60.0);
        tf.translation.z += motion.vz * (1.0 / 60.0);
    }
}

/// Shared conditioner handle so the test harness can release delayed server packets at each
/// virtual millisecond without owning the socket inside `NetLink`.
#[derive(Clone)]
struct ServerConditionerHandle {
    inner: Arc<Mutex<LoopbackSocket>>,
    lanes: Arc<Mutex<HashMap<SocketAddr, NetConditioner>>>,
}

impl ServerConditionerHandle {
    fn release_due(&self, now: u64) {
        let mut lanes = self.lanes.lock().expect("lanes lock");
        let mut sock = self.inner.lock().expect("socket lock");
        for cond in lanes.values_mut() {
            for (bytes, dest) in cond.release_due(now) {
                let _ = sock.send_to(&bytes, dest);
            }
        }
    }
}

/// Server-side socket wrapper applying a per-destination `NetConditioner` so a LAN client
/// (~6 ms RTT) and a remote client (~111 ms RTT) share the same listen server.
struct PerPeerConditionedSocket {
    inner: Arc<Mutex<LoopbackSocket>>,
    now_ms: Arc<Mutex<u64>>,
    lanes: Arc<Mutex<HashMap<SocketAddr, NetConditioner>>>,
}

impl PerPeerConditionedSocket {
    fn new(inner: LoopbackSocket, now_ms: Arc<Mutex<u64>>) -> (Self, ServerConditionerHandle) {
        let inner = Arc::new(Mutex::new(inner));
        let lanes = Arc::new(Mutex::new(HashMap::new()));
        let handle = ServerConditionerHandle {
            inner: Arc::clone(&inner),
            lanes: Arc::clone(&lanes),
        };
        (Self { inner, now_ms, lanes }, handle)
    }

    fn set_peer_conditioner(&self, addr: SocketAddr, config: ConditionerConfig) {
        self.lanes
            .lock()
            .expect("lanes lock")
            .insert(addr, NetConditioner::new(config));
    }
}

impl DatagramSocket for PerPeerConditionedSocket {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.lock().expect("socket lock").local_addr()
    }

    fn send_to(&mut self, buf: &[u8], addr: SocketAddr) -> io::Result<()> {
        let now = *self.now_ms.lock().expect("clock lock");
        let mut lanes = self.lanes.lock().expect("lanes lock");
        let mut sock = self.inner.lock().expect("socket lock");
        if let Some(cond) = lanes.get_mut(&addr) {
            for (bytes, dest) in cond.process(buf.to_vec(), addr, now) {
                let _ = sock.send_to(&bytes, dest);
            }
            for (bytes, dest) in cond.release_due(now) {
                let _ = sock.send_to(&bytes, dest);
            }
            Ok(())
        } else {
            sock.send_to(buf, addr)
        }
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        self.inner.lock().expect("socket lock").recv_from(buf)
    }
}

/// Deterministic render-frame schedule for a simulated client.
#[derive(Clone, Copy, Debug)]
enum FrameProfile {
    Fps60,
    Fps30,
    Fps20,
    Fps10,
    Uneven,
}

impl FrameProfile {
    fn name(self) -> &'static str {
        match self {
            Self::Fps60 => "60fps",
            Self::Fps30 => "30fps",
            Self::Fps20 => "20fps",
            Self::Fps10 => "10fps",
            Self::Uneven => "uneven",
        }
    }

    fn frame_us(self, frame_index: u64) -> u64 {
        match self {
            Self::Fps60 => 16_667,
            Self::Fps30 => 33_333,
            Self::Fps20 => 50_000,
            Self::Fps10 => 100_000,
            Self::Uneven => {
                const PATTERN_MS: &[u64] =
                    &[45, 55, 48, 180, 52, 60, 42, 220, 55, 50, 165, 48, 240, 50, 58, 45];
                PATTERN_MS[(frame_index as usize) % PATTERN_MS.len()] * 1_000
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct SeatMetrics {
    rtt_ms: f64,
    seat_lag_mean: f64,
    seat_lag_max: u32,
    ack_interval_mean_ms: f64,
    ack_interval_max_ms: u64,
    credit_kibs_mean: f64,
    stream_blocked_polls: u64,
    credit_limited_ms: u64,
    state_packets_sent: u64,
    state_packets_acked: u64,
    held_back_total: u64,
    max_input_burst: usize,
    max_ack_burst: usize,
    bytes_sent: u64,
    io_pumps: u64,
    pumped_state_acks: u64,
    seat_health: SeatHealth,
}

#[derive(Debug, Clone)]
struct RunSummary {
    profile: &'static str,
    remote: SeatMetrics,
    lan: SeatMetrics,
}

#[derive(Resource, Default)]
struct ClientProbe {
    max_input_burst: usize,
    max_ack_burst: usize,
    tick_counter: u64,
}

fn sample_client_input(
    cp: Option<Res<ClientPrediction>>,
    mut q: Query<&mut InputCommand<PilotInput>>,
    mut probe: ResMut<ClientProbe>,
) {
    probe.tick_counter += 1;
    let step = cp.map_or(probe.tick_counter, |c| u64::from(c.client_tick().0) + 1);
    for mut cmd in &mut q {
        cmd.value = PilotInput {
            throttle: 1,
            steer: if (step / 20).is_multiple_of(2) { 1 } else { -1 },
            fire: step.is_multiple_of(15),
        };
    }
}

fn observe_client_outbox(node: Option<Res<NetNode>>, mut probe: ResMut<ClientProbe>) {
    let Some(node) = node else {
        return;
    };
    let mut inputs = 0usize;
    let mut acks = 0usize;
    for d in &node.outbox {
        match d.bytes.first().copied() {
            Some(TAG_ACK) => acks += 1,
            Some(TAG_INPUT) => inputs += 1,
            _ => {}
        }
    }
    probe.max_input_burst = probe.max_input_burst.max(inputs);
    probe.max_ack_burst = probe.max_ack_burst.max(acks);
}

#[derive(Resource, Default)]
struct StreamEmitter {
    active: bool,
    tick: u64,
    targets: Vec<Entity>,
}

fn emit_stream_chunks(mut emitter: ResMut<StreamEmitter>, mut sender: NetSender) {
    if !emitter.active {
        return;
    }
    let tick = emitter.tick;
    emitter.tick += 1;
    if !tick.is_multiple_of(4) {
        return;
    }
    let targets = emitter.targets.clone();
    for target in targets {
        let chunk = StreamChunk {
            seq: tick as u32,
            payload: vec![0xAB; 3_200],
        };
        let _ = sender.send_to_owner(target, chunk);
    }
}

#[derive(Resource, Default)]
struct ServerAckProbe {
    now_ms: Arc<Mutex<u64>>,
    last_acked_tick: HashMap<PeerId, u32>,
    last_ack_rx_ms: HashMap<PeerId, u64>,
    ack_gaps_ms: HashMap<PeerId, Vec<u64>>,
    lag_samples: HashMap<PeerId, Vec<u32>>,
    credit_samples_bps: HashMap<PeerId, Vec<u32>>,
    measuring: bool,
}

fn parse_ack_tick(bytes: &[u8]) -> Option<u32> {
    if bytes.first().copied() != Some(TAG_ACK) {
        return None;
    }
    let mut r = BitReader::new(&bytes[1..]);
    let tick = r.read_varint().ok()?;
    u32::try_from(tick).ok()
}

fn observe_server_acks(node: Option<Res<NetNode>>, mut probe: ResMut<ServerAckProbe>) {
    let Some(node) = node else {
        return;
    };
    let now = *probe.now_ms.lock().expect("clock lock");
    for d in &node.inbox {
        if let Some(acked) = parse_ack_tick(&d.bytes) {
            let prev = probe.last_acked_tick.entry(d.peer).or_insert(0);
            *prev = (*prev).max(acked);
            if probe.measuring {
                if let Some(&prev_ms) = probe.last_ack_rx_ms.get(&d.peer) {
                    let gap = now.saturating_sub(prev_ms);
                    if gap > 0 {
                        probe.ack_gaps_ms.entry(d.peer).or_default().push(gap);
                    }
                }
                probe.last_ack_rx_ms.insert(d.peer, now);
            }
        }
    }
}

fn sample_server_post(
    node: Option<Res<NetNode>>,
    agent: Option<Res<NetAgentState>>,
    mut probe: ResMut<ServerAckProbe>,
) {
    if !probe.measuring {
        return;
    }
    let Some(node) = node else {
        return;
    };
    let Some(agent) = agent else {
        return;
    };
    let Some(report) = agent.reports().get("server") else {
        return;
    };
    let tick = node.tick.0;
    for row in &report.peers {
        let peer = PeerId(row.id);
        if let Some(&acked) = probe.last_acked_tick.get(&peer) {
            probe
                .lag_samples
                .entry(peer)
                .or_default()
                .push(tick.saturating_sub(acked));
        }
        let bps = row.link.send_allowance_bps.min(row.link.rate_target_bps);
        probe.credit_samples_bps.entry(peer).or_default().push(bps);
    }
}

fn register_common(app: &mut App) {
    app.replicate::<UnitState>(ReplicateOptions::default())
        .replicate::<PilotMotion>(ReplicateOptions::default())
        .add_net_input::<PilotInput>()
        .predict::<PilotMotion>(Tolerance::Exact)
        .predict::<Transform>(Tolerance::position(0.01))
        .add_predicted_systems(step_pilot);
    register_net_message::<StreamChunk>(app.world_mut());
}

fn build_server_app(
    net: &LoopbackNet,
    server_addr: SocketAddr,
    now_ms: Arc<Mutex<u64>>,
    lan_addr: SocketAddr,
    remote_addr: SocketAddr,
    policy: SlowSeatPolicy,
) -> (App, ServerConditionerHandle) {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(16_667)));
    app.add_plugins((
        NetPlugin {
            mode: NetMode::ListenServer,
        },
        NetLinkPlugin,
    ));
    register_common(&mut app);
    install_net_interest(app.world_mut());
    {
        let mut settings = app.world_mut().resource_mut::<NetSettings>();
        settings.replication.send_every_ticks = 3;
        settings.replication.client_rate_bytes = 160 * 1024;
        settings.replication.mtu_bytes = 1200;
    }
    app.world_mut()
        .resource_mut::<ServerReplication>()
        .set_slow_seat_policy(policy);

    let raw_sock = net.bind(server_addr).expect("bind server");
    let (cond_sock, cond_handle) = PerPeerConditionedSocket::new(raw_sock, now_ms.clone());
    cond_sock.set_peer_conditioner(
        lan_addr,
        ConditionerConfig {
            enabled: true,
            seed: 10,
            delay_ms: 3,
            jitter_ms: 1,
            ..ConditionerConfig::default()
        },
    );
    cond_sock.set_peer_conditioner(
        remote_addr,
        ConditionerConfig {
            enabled: true,
            seed: 20,
            delay_ms: 54,
            jitter_ms: 3,
            ..ConditionerConfig::default()
        },
    );

    let server_opts = LinkOptions {
        label: "server".into(),
        crypto: CryptoMode::Required,
        tick_rate_hz: 60,
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 16_667,
        },
        ..LinkOptions::default()
    };
    app.world_mut()
        .resource_mut::<NetLink>()
        .host::<HarnessGame>(Box::new(cond_sock), &server_opts)
        .expect("host");

    app.insert_resource(ServerAckProbe {
        now_ms,
        ..ServerAckProbe::default()
    });
    app.init_resource::<StreamEmitter>();
    app.add_systems(
        PreUpdate,
        observe_server_acks
            .after(regia_net::link::net_link_receive)
            .before(NetSet::Receive),
    );
    app.add_systems(FixedUpdate, emit_stream_chunks.in_set(NetSet::Gameplay));
    app.add_systems(PostUpdate, sample_server_post.after(NetSet::Flush));

    for i in 0..96u32 {
        let angle = (i as f32) * 0.25;
        let radius = 20.0 + (i as f32) * 2.5;
        app.world_mut().spawn((
            Replicated::default(),
            Transform::from_translation(Vec3::new(angle.cos() * radius, 0.0, angle.sin() * radius)),
            UnitState {
                hp: 100 + i,
                ammo: 50,
                seq: 0,
                heading: angle,
            },
        ));
    }

    (app, cond_handle)
}

fn build_client_app(
    net: &LoopbackNet,
    local_addr: SocketAddr,
    server_addr: SocketAddr,
    name: &str,
    conditioner: ConditionerConfig,
) -> App {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut().resource_mut::<FixedTime>().max_substeps = 16;
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(16_667)));
    app.add_plugins((
        NetPlugin {
            mode: NetMode::Client,
        },
        NetLinkPlugin,
    ));
    register_common(&mut app);

    let sock = net.bind(local_addr).expect("bind client");
    let client_opts = LinkOptions {
        label: name.to_owned(),
        name: name.to_owned(),
        crypto: CryptoMode::Required,
        conditioner,
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 16_667,
        },
        ..LinkOptions::default()
    };
    app.world_mut()
        .resource_mut::<NetLink>()
        .connect::<HarnessGame>(Box::new(sock), server_addr, &client_opts)
        .expect("connect");

    app.init_resource::<ClientProbe>();
    app.add_systems(FixedUpdate, sample_client_input.in_set(NetSet::Gameplay));
    app.add_systems(PostUpdate, observe_client_outbox.before(NetSet::Flush));
    app
}

fn server_peer_row(server: &App, peer: PeerId) -> PeerRow {
    server
        .world()
        .resource::<NetAgentState>()
        .reports()
        .get("server")
        .expect("server report")
        .peers
        .iter()
        .find(|r| r.id == peer.0)
        .cloned()
        .expect("peer row")
}

fn run_scenario(
    profile: FrameProfile,
    decoupled_pump: bool,
    policy: SlowSeatPolicy,
    recovery_ticks: u64,
) -> (RunSummary, Option<SeatHealth>) {
    let net = LoopbackNet::new();
    let server_addr = SocketAddr::from(([127, 0, 0, 1], 7700));
    let lan_addr = SocketAddr::from(([127, 0, 0, 1], 7701));
    let remote_addr = SocketAddr::from(([127, 0, 0, 1], 7702));
    let now_ms = Arc::new(Mutex::new(0u64));

    let (mut server, cond_handle) =
        build_server_app(&net, server_addr, now_ms.clone(), lan_addr, remote_addr, policy);
    let mut lan_client = build_client_app(
        &net,
        lan_addr,
        server_addr,
        "lan",
        ConditionerConfig {
            enabled: true,
            seed: 11,
            delay_ms: 3,
            jitter_ms: 1,
            ..ConditionerConfig::default()
        },
    );
    let mut remote_client = build_client_app(
        &net,
        remote_addr,
        server_addr,
        "remote",
        ConditionerConfig {
            enabled: true,
            seed: 21,
            delay_ms: 54,
            jitter_ms: 3,
            ..ConditionerConfig::default()
        },
    );

    // Phase 1: Warm-up handshake and initial state sync at 60 fps (2 seconds = 120 ticks).
    let mut sim_us = 0u64;
    let mut joined_peers: HashMap<String, PeerId> = HashMap::new();
    let mut lan_pawn: Option<Entity> = None;
    let mut remote_pawn: Option<Entity> = None;
    for _ in 0..120u64 {
        sim_us += 16_667;
        let now = sim_us / 1_000;
        *now_ms.lock().expect("clock") = now;
        server.world_mut().resource_mut::<NetLink>().set_manual_ms(now);
        lan_client
            .world_mut()
            .resource_mut::<NetLink>()
            .set_manual_ms(now);
        remote_client
            .world_mut()
            .resource_mut::<NetLink>()
            .set_manual_ms(now);
        cond_handle.release_due(now);
        server.update();
        cond_handle.release_due(now);
        lan_client.update();
        remote_client.update();

        for ev in server.world_mut().resource_mut::<NetLink>().take_events() {
            if let LinkEvent::Joined { peer, name } = ev {
                joined_peers.insert(name, peer);
            }
        }
        if lan_pawn.is_none()
            && let Some(&peer) = joined_peers.get("lan")
        {
            lan_pawn = Some(
                server
                    .world_mut()
                    .spawn((
                        Replicated::default(),
                        NetOwner(peer),
                        NetPredicted,
                        Transform::from_translation(Vec3::ZERO),
                        PilotMotion::default(),
                    ))
                    .id(),
            );
        }
        if remote_pawn.is_none()
            && let Some(&peer) = joined_peers.get("remote")
        {
            remote_pawn = Some(
                server
                    .world_mut()
                    .spawn((
                        Replicated::default(),
                        NetOwner(peer),
                        NetPredicted,
                        Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
                        PilotMotion::default(),
                    ))
                    .id(),
            );
        }
    }

    let lan_peer = *joined_peers.get("lan").expect("lan client joined");
    let remote_peer = *joined_peers.get("remote").expect("remote client joined");
    assert!(
        lan_client.world().resource::<ClientReplication>().state.active(),
        "lan client negotiated state channel"
    );
    assert!(
        remote_client
            .world()
            .resource::<ClientReplication>()
            .state
            .active(),
        "remote client negotiated state channel"
    );

    // Phase 2: Measurement window (12 seconds = 720 server ticks at 60 Hz).
    lan_client
        .world_mut()
        .resource_mut::<ClientProbe>()
        .max_input_burst = 0;
    lan_client.world_mut().resource_mut::<ClientProbe>().max_ack_burst = 0;
    remote_client
        .world_mut()
        .resource_mut::<ClientProbe>()
        .max_input_burst = 0;
    remote_client
        .world_mut()
        .resource_mut::<ClientProbe>()
        .max_ack_burst = 0;
    server.world_mut().resource_mut::<ServerAckProbe>().measuring = true;

    let lan_row_before = server_peer_row(&server, lan_peer);
    let remote_row_before = server_peer_row(&server, remote_peer);

    let mut next_remote_frame_us = sim_us + profile.frame_us(0);
    let mut remote_frame_idx = 0u64;
    let mut remote_last_update_us = sim_us;

    let mut unit_entities: Vec<Entity> = {
        let mut q = server.world_mut().query_filtered::<Entity, With<UnitState>>();
        q.iter(server.world()).collect()
    };
    unit_entities.sort();

    {
        let mut emitter = server.world_mut().resource_mut::<StreamEmitter>();
        emitter.active = true;
        emitter.tick = 0;
        emitter.targets = [lan_pawn, remote_pawn].into_iter().flatten().collect();
    }

    for tick in 0..720u64 {
        sim_us += 16_667;
        let now = sim_us / 1_000;
        *now_ms.lock().expect("clock") = now;
        server.world_mut().resource_mut::<NetLink>().set_manual_ms(now);
        lan_client
            .world_mut()
            .resource_mut::<NetLink>()
            .set_manual_ms(now);

        for (i, &e) in unit_entities.iter().enumerate() {
            if (tick as usize + i).is_multiple_of(3) {
                if let Some(mut u) = server.world_mut().get_mut::<UnitState>(e) {
                    u.seq = u.seq.wrapping_add(1);
                    u.heading = ((tick as f32) * 0.05 + (i as f32) * 0.1) % 360.0;
                }
                if let Some(mut tf) = server.world_mut().get_mut::<Transform>(e) {
                    tf.translation.x += 0.15;
                }
            }
        }

        cond_handle.release_due(now);
        server.update();
        cond_handle.release_due(now);
        lan_client.update();

        // Decoupled fixed-cadence I/O pump runs every 16 ms regardless of render FPS.
        if decoupled_pump {
            remote_client
                .world_mut()
                .resource_mut::<NetLink>()
                .pump_io_at(now);
        }

        // Render frame runs only at the client's throttled/uneven frame rate.
        if sim_us >= next_remote_frame_us {
            let dt_us = sim_us.saturating_sub(remote_last_update_us);
            remote_last_update_us = sim_us;
            remote_client
                .world_mut()
                .resource_mut::<NetLink>()
                .set_manual_ms(now);
            remote_client
                .world_mut()
                .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(dt_us)));
            remote_client.update();
            remote_frame_idx += 1;
            next_remote_frame_us = sim_us + profile.frame_us(remote_frame_idx);
        }
    }

    let collect = |peer: PeerId, client_app: &App, before: &PeerRow| -> SeatMetrics {
        let row = server_peer_row(&server, peer);
        let probe = server.world().resource::<ServerAckProbe>();
        let lags = probe.lag_samples.get(&peer).cloned().unwrap_or_default();
        let lag_mean = if lags.is_empty() {
            0.0
        } else {
            lags.iter().map(|&l| f64::from(l)).sum::<f64>() / lags.len() as f64
        };
        let lag_max = lags.iter().copied().max().unwrap_or(0);

        let gaps = probe.ack_gaps_ms.get(&peer).cloned().unwrap_or_default();
        let gap_mean = if gaps.is_empty() {
            0.0
        } else {
            gaps.iter().map(|&g| g as f64).sum::<f64>() / gaps.len() as f64
        };
        let gap_max = gaps.iter().copied().max().unwrap_or(0);

        let credits = probe.credit_samples_bps.get(&peer).cloned().unwrap_or_default();
        let credit_mean = if credits.is_empty() {
            0.0
        } else {
            credits.iter().map(|&b| f64::from(b) / 1024.0).sum::<f64>() / credits.len() as f64
        };

        let link_counters = server
            .world()
            .resource::<ServerReplication>()
            .state_link(peer)
            .map(|l| l.counters)
            .unwrap_or_default();
        let held_back = server
            .world()
            .resource::<NetInterest>()
            .peers
            .get(&peer)
            .map_or(0, |p| u64::from(p.send.counters.deferred));
        let cp = client_app.world().resource::<ClientProbe>();
        let pump_stats = client_app.world().resource::<NetLink>().io_pump_stats();
        let rep_health = server
            .world()
            .resource::<ServerReplication>()
            .seat_health(peer)
            .unwrap_or_default();
        // Verify published `NetAgentState` peer row carries the same degradation tier.
        assert_eq!(row.seat_health.degradation_tier, rep_health.degradation_tier);

        SeatMetrics {
            rtt_ms: row.rtt_ms,
            seat_lag_mean: lag_mean,
            seat_lag_max: lag_max,
            ack_interval_mean_ms: gap_mean,
            ack_interval_max_ms: gap_max,
            credit_kibs_mean: credit_mean,
            stream_blocked_polls: row.link.stream_blocked.saturating_sub(before.link.stream_blocked),
            credit_limited_ms: row
                .link
                .credit_limited_ms
                .saturating_sub(before.link.credit_limited_ms),
            state_packets_sent: link_counters.packets_sent,
            state_packets_acked: link_counters.packets_acked,
            held_back_total: held_back,
            max_input_burst: cp.max_input_burst,
            max_ack_burst: cp.max_ack_burst,
            bytes_sent: row.link.bytes_sent.saturating_sub(before.link.bytes_sent),
            io_pumps: pump_stats.pumps,
            pumped_state_acks: pump_stats.state_acks_sent,
            seat_health: row.seat_health,
        }
    };

    let summary = RunSummary {
        profile: profile.name(),
        remote: collect(remote_peer, &remote_client, &remote_row_before),
        lan: collect(lan_peer, &lan_client, &lan_row_before),
    };

    // Optional Phase 3: Client returns to 60 fps so we can verify Part C hysteresis recovery.
    let recovered = if recovery_ticks > 0 {
        for tick in 0..recovery_ticks {
            sim_us += 16_667;
            let now = sim_us / 1_000;
            *now_ms.lock().expect("clock") = now;
            server.world_mut().resource_mut::<NetLink>().set_manual_ms(now);
            lan_client
                .world_mut()
                .resource_mut::<NetLink>()
                .set_manual_ms(now);
            remote_client
                .world_mut()
                .resource_mut::<NetLink>()
                .set_manual_ms(now);
            remote_client
                .world_mut()
                .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(16_667)));
            for (i, &e) in unit_entities.iter().enumerate() {
                if (tick as usize + i).is_multiple_of(3)
                    && let Some(mut u) = server.world_mut().get_mut::<UnitState>(e)
                {
                    u.seq = u.seq.wrapping_add(1);
                }
            }
            cond_handle.release_due(now);
            server.update();
            cond_handle.release_due(now);
            lan_client.update();
            remote_client.update();
        }
        server
            .world()
            .resource::<ServerReplication>()
            .seat_health(remote_peer)
    } else {
        None
    };

    (summary, recovered)
}

#[test]
fn slow_and_uneven_clients_with_decoupled_io_pump() {
    let profiles = [
        FrameProfile::Fps60,
        FrameProfile::Fps30,
        FrameProfile::Fps20,
        FrameProfile::Fps10,
        FrameProfile::Uneven,
    ];
    let mut results = Vec::new();
    for profile in profiles {
        let (s, _) = run_scenario(profile, true, SlowSeatPolicy::default(), 0);
        eprintln!(
            "AFTER-PUMP PROFILE={:<6} | REMOTE rtt={:5.1}ms lag={:4.1}/{:2} ack_gap={:5.1}/{:3}ms credit={:6.1}KiB/s blocked={} cred_ms={} sent/acked={}/{} held={} tier={} coal={} burst(in/ack)={}/{} pumps={} p_acks={} bytes={} | LAN rtt={:4.1}ms lag={:3.1}/{:2} credit={:6.1}KiB/s tier={}",
            s.profile,
            s.remote.rtt_ms,
            s.remote.seat_lag_mean,
            s.remote.seat_lag_max,
            s.remote.ack_interval_mean_ms,
            s.remote.ack_interval_max_ms,
            s.remote.credit_kibs_mean,
            s.remote.stream_blocked_polls,
            s.remote.credit_limited_ms,
            s.remote.state_packets_sent,
            s.remote.state_packets_acked,
            s.remote.held_back_total,
            s.remote.seat_health.degradation_tier,
            s.remote.seat_health.coalesced_states,
            s.remote.max_input_burst,
            s.remote.max_ack_burst,
            s.remote.io_pumps,
            s.remote.pumped_state_acks,
            s.remote.bytes_sent,
            s.lan.rtt_ms,
            s.lan.seat_lag_mean,
            s.lan.seat_lag_max,
            s.lan.credit_kibs_mean,
            s.lan.seat_health.degradation_tier,
        );
        results.push(s);
    }

    for s in &results {
        assert!(
            s.remote.seat_lag_max <= 16,
            "{}: seat_lag_max={} exceeds 16 ticks",
            s.profile,
            s.remote.seat_lag_max
        );
        assert!(
            s.remote.ack_interval_max_ms <= 90,
            "{}: ack_interval_max_ms={} ms exceeds 90 ms",
            s.profile,
            s.remote.ack_interval_max_ms
        );
        assert_eq!(
            s.remote.stream_blocked_polls, 0,
            "{}: stream_blocked_polls={}",
            s.profile, s.remote.stream_blocked_polls
        );
        assert_eq!(
            s.remote.credit_limited_ms, 0,
            "{}: credit_limited_ms={}",
            s.profile, s.remote.credit_limited_ms
        );
        assert!(
            s.remote.max_input_burst <= 1 && s.remote.max_ack_burst <= 1,
            "{}: catch-up burst sent {} inputs and {} acks in one flush",
            s.profile,
            s.remote.max_input_burst,
            s.remote.max_ack_burst
        );
        assert!(
            s.lan.seat_lag_max <= 6,
            "{}: slow remote client hurt LAN client (lan lag_max={})",
            s.profile,
            s.lan.seat_lag_max
        );
        assert_eq!(
            s.lan.seat_health.degradation_tier, 0,
            "{}: LAN seat must never degrade",
            s.profile
        );
        assert_eq!(
            s.remote.seat_health.degradation_tier, 0,
            "{}: decoupled pump keeps remote seat healthy at tier 0",
            s.profile
        );
        assert!(s.remote.io_pumps > 0, "{}: pump must run", s.profile);
    }
    // Slow and hitching profiles must actually emit pumped state ACKs between render frames.
    for s in &results[2..] {
        assert!(
            s.remote.pumped_state_acks > 0,
            "{}: expected pumped state ACKs between slow frames",
            s.profile
        );
    }
}

#[test]
fn host_gracefully_degrades_unpatched_frame_coupled_slow_client() {
    // 60 fps control at ~111 ms RTT must NEVER degrade even without client I/O pump.
    let (fps60, _) = run_scenario(FrameProfile::Fps60, false, SlowSeatPolicy::default(), 0);
    assert_eq!(
        fps60.remote.seat_health.degradation_tier, 0,
        "healthy 60 fps high-RTT client must stay tier 0: {:?}",
        fps60.remote.seat_health
    );
    assert_eq!(fps60.remote.seat_health.coalesced_states, 0);

    // 10 fps and uneven frame-coupled clients (no client pump) trigger targeted Part C degradation,
    // keep the LAN seat completely untouched, and recover cleanly when frame rate returns to 60 fps.
    for profile in [FrameProfile::Fps10, FrameProfile::Uneven] {
        let (s, recovered) = run_scenario(profile, false, SlowSeatPolicy::default(), 360);
        let recovered = recovered.expect("recovery sample");
        eprintln!(
            "COUPLED-PART-C PROFILE={:<6} | REMOTE tier={} scale={} detail={:.2} coal={} lag={:.1}/{} ack_int={:.1}/{}ms bytes={} recovered_tier={} | LAN tier={} coal={} lag={:.1}/{}",
            s.profile,
            s.remote.seat_health.degradation_tier,
            s.remote.seat_health.send_interval_scale,
            s.remote.seat_health.detail_scale,
            s.remote.seat_health.coalesced_states,
            s.remote.seat_lag_mean,
            s.remote.seat_lag_max,
            s.remote.seat_health.ack_interval_ms,
            s.remote.seat_health.ack_interval_max_ms,
            s.remote.bytes_sent,
            recovered.degradation_tier,
            s.lan.seat_health.degradation_tier,
            s.lan.seat_health.coalesced_states,
            s.lan.seat_lag_mean,
            s.lan.seat_lag_max,
        );
        assert!(
            s.remote.seat_health.degradation_tier >= 1,
            "{}: expected host degradation tier >= 1 for frame-coupled slow client, got {:?}",
            s.profile,
            s.remote.seat_health
        );
        assert!(
            s.remote.seat_health.coalesced_states > 0,
            "{}: expected coalesced state sends for degraded seat",
            s.profile
        );
        assert!(
            s.remote.seat_health.send_interval_scale >= 2,
            "{}: expected widened send interval scale",
            s.profile
        );
        assert!(
            s.remote.seat_health.detail_scale < 1.0,
            "{}: expected reduced non-owned detail scale",
            s.profile
        );
        assert!(
            s.remote.seat_health.estimated_client_fps.is_none(),
            "no wire change: estimated_client_fps stays None"
        );
        // LAN client stays completely unaffected.
        assert_eq!(s.lan.seat_health.degradation_tier, 0);
        assert_eq!(s.lan.seat_health.coalesced_states, 0);
        assert!(s.lan.seat_lag_max <= 6);
        // Catch-up input and ACK bursts remain coalesced even on a frame-coupled client.
        assert!(s.remote.max_input_burst <= 1 && s.remote.max_ack_burst <= 1);
        // Once frame rate recovers to 60 fps, host steps back down to tier 0.
        assert_eq!(
            recovered.degradation_tier, 0,
            "{}: expected recovery to tier 0 after 60 fps return, got {:?}",
            s.profile, recovered
        );
    }
}

#[test]
fn wall_clock_io_pump_thread_keeps_acks_and_credits_flowing_during_frame_stall() {
    let net = LoopbackNet::new();
    let server_addr = SocketAddr::from(([127, 0, 0, 1], 7740));
    let client_addr = SocketAddr::from(([127, 0, 0, 1], 7741));

    let mut server = App::new();
    regia_app::enable_fixed_step(&mut server, 60.0);
    server.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    server.add_plugins((
        NetPlugin {
            mode: NetMode::ListenServer,
        },
        NetLinkPlugin,
    ));
    register_common(&mut server);
    install_net_interest(server.world_mut());
    server
        .world_mut()
        .resource_mut::<NetSettings>()
        .replication
        .send_every_ticks = 2;
    server
        .world_mut()
        .resource_mut::<NetLink>()
        .host::<HarnessGame>(
            Box::new(net.bind(server_addr).expect("bind server")),
            &LinkOptions {
                label: "server".into(),
                crypto: CryptoMode::Required,
                clock: LinkClock::Wall,
                io_pump_interval_ms: 10,
                ..LinkOptions::default()
            },
        )
        .expect("host");

    for i in 0..16u32 {
        server.world_mut().spawn((
            Replicated::default(),
            Transform::from_translation(Vec3::new(i as f32, 0.0, 0.0)),
            UnitState {
                hp: 100 + i,
                ammo: 10,
                seq: 0,
                heading: 0.0,
            },
        ));
    }

    let mut client = App::new();
    regia_app::enable_fixed_step(&mut client, 60.0);
    client.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    client.add_plugins((
        NetPlugin {
            mode: NetMode::Client,
        },
        NetLinkPlugin,
    ));
    register_common(&mut client);
    client
        .world_mut()
        .resource_mut::<NetLink>()
        .connect::<HarnessGame>(
            Box::new(net.bind(client_addr).expect("bind client")),
            server_addr,
            &LinkOptions {
                label: "client".into(),
                crypto: CryptoMode::Required,
                clock: LinkClock::Wall,
                io_pump_interval_ms: 10,
                ..LinkOptions::default()
            },
        )
        .expect("connect");

    // Connect and apply initial state frames.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        server.update();
        client.update();
        if client.world().resource::<ClientReplication>().applied.is_some()
            && client.world().resource::<ClientReplication>().state.active()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        client.world().resource::<ClientReplication>().applied.is_some(),
        "client joined and applied initial state"
    );

    let pumps_before = client.world().resource::<NetLink>().io_pump_stats().pumps;
    let acks_before = client
        .world()
        .resource::<NetLink>()
        .io_pump_stats()
        .state_acks_sent;

    // Stall the client render thread completely for 300 ms while the server keeps ticking.
    let units: Vec<Entity> = {
        let mut q = server.world_mut().query_filtered::<Entity, With<UnitState>>();
        q.iter(server.world()).collect()
    };
    for step in 0..18u32 {
        for &e in &units {
            if let Some(mut u) = server.world_mut().get_mut::<UnitState>(e) {
                u.seq = u.seq.wrapping_add(1);
            }
        }
        server.update();
        std::thread::sleep(Duration::from_millis(16));
        let _ = step;
    }

    let stats = client.world().resource::<NetLink>().io_pump_stats();
    assert!(
        stats.pumps > pumps_before + 5,
        "background wall-clock I/O thread must keep pumping during frame stall: before={pumps_before} after={}",
        stats.pumps
    );
    assert!(
        stats.state_acks_sent > acks_before,
        "background wall-clock I/O thread must pre-ack in-order state frames during stall: before={acks_before} after={}",
        stats.state_acks_sent
    );

    // Client recovers and joins threads cleanly on close/drop.
    client.update();
    assert!(client.world().resource::<NetLink>().is_connected());
    client.world_mut().resource_mut::<NetLink>().close();
    server.world_mut().resource_mut::<NetLink>().close();
}

#[test]
fn external_replication_degrades_slow_seat_and_keeps_healthy_seat_full_rate() {
    struct WorldSim {
        tick: u32,
        count: u32,
    }
    impl ExternalSource<u32> for WorldSim {
        fn priority(&self, _key: u32, _client: PeerId, _distance: Option<f32>) -> f32 {
            1.0
        }
        fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
            let x = (key as f32) * 3.0 + (self.tick as f32) * 0.25;
            out.push(FieldValue::Vec3(Vec3::new(x, 0.0, 0.0)));
            out.push(FieldValue::U8(((self.tick + key) % 250) as u8));
        }
    }

    let schema = SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-4096.0),
                max: Vec3::splat(4096.0),
                bits: 21,
            },
        ),
        FieldDef::new("state", FieldKind::U8),
    ])
    .expect("schema");

    let cfg = ExternalConfig {
        tick_hz: 60.0,
        send_every_ticks: 3,
        rate: 160 * 1024,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::World,
            rate_tiers: Some(RateTiers::default()),
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    };

    let mut rep = ExternalReplication::<u32>::new(schema.clone(), cfg).expect("ext rep");
    let fast = PeerId(1);
    let slow = PeerId(2);
    rep.add_client(fast).expect("fast");
    rep.add_client(slow).expect("slow");

    let mut sim = WorldSim { tick: 0, count: 48 };
    for k in 0..sim.count {
        rep.upsert(k, Vec3::new((k as f32) * 3.0, 0.0, 0.0), 0)
            .expect("upsert");
    }

    let mut fast_interp = ExternalInterpolator::<u32>::new(schema.clone(), InterpolatorConfig::default());
    let mut slow_interp = ExternalInterpolator::<u32>::new(schema, InterpolatorConfig::default());
    let mut slow_delayed: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut fast_packets = 0u64;
    let mut slow_packets = 0u64;
    let mut packets = Vec::new();

    for tick in 1..=240u32 {
        sim.tick = tick;
        for k in 0..sim.count {
            let x = (k as f32) * 3.0 + (tick as f32) * 0.25;
            rep.upsert(k, Vec3::new(x, 0.0, 0.0), 0).expect("move");
        }
        rep.update_seat_transport(
            fast,
            SeatTransportSample {
                rtt_ms: 6.0,
                ack_interval_ms: 18.0,
                ack_interval_max_ms: 25,
                credit_limited_ms: 0,
                send_allowance_bps: Some(160 * 1024),
                base_rate_bytes: 160 * 1024,
            },
        )
        .expect("fast transport");
        rep.update_seat_transport(
            slow,
            SeatTransportSample {
                rtt_ms: 110.0,
                ack_interval_ms: 165.0,
                ack_interval_max_ms: 230,
                credit_limited_ms: 120,
                send_allowance_bps: Some(64 * 1024),
                base_rate_bytes: 160 * 1024,
            },
        )
        .expect("slow transport");

        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets)
            .expect("send_tick");
        for p in &packets {
            if p.peer == fast {
                fast_packets += 1;
                fast_interp.receive(&p.bytes).expect("fast decode");
                if let Some(ack) = fast_interp.ack() {
                    rep.ack(fast, ack).expect("fast ack");
                }
            } else if p.peer == slow {
                slow_packets += 1;
                slow_delayed.push((tick + 30, p.bytes.clone()));
            }
        }
        // Slow client only drains and acks delayed packets once every 6 ticks (10 fps).
        if tick.is_multiple_of(6) {
            let mut due = Vec::new();
            slow_delayed.retain(|(deliver_at, bytes)| {
                if *deliver_at <= tick {
                    due.push(bytes.clone());
                    false
                } else {
                    true
                }
            });
            for bytes in due {
                slow_interp.receive(&bytes).expect("slow decode");
            }
            if let Some(ack) = slow_interp.ack() {
                rep.ack(slow, ack).expect("slow ack");
            }
        }
    }

    let fast_health = rep.seat_health(fast).expect("fast health");
    let slow_health = rep.seat_health(slow).expect("slow health");
    assert_eq!(fast_health.degradation_tier, 0, "fast={fast_health:?}");
    assert_eq!(fast_health.coalesced_states, 0);
    assert!(
        slow_health.degradation_tier >= 2,
        "slow seat should degrade: {slow_health:?}"
    );
    assert!(
        slow_health.coalesced_states > 0,
        "slow seat should coalesce intermediate sends: {slow_health:?}"
    );
    assert!(
        slow_packets < fast_packets,
        "degraded seat sends fewer packets ({slow_packets}) than healthy seat ({fast_packets})"
    );

    let mut published = NetExternalStats::default();
    assert!(rep.publish_stats("world", NetTick(240), &mut published));
    let entry = published.get("world").expect("published");
    let slow_row = entry
        .stats
        .clients
        .iter()
        .find(|c| c.peer == slow.0)
        .expect("slow row");
    assert_eq!(
        slow_row.seat_health.degradation_tier,
        slow_health.degradation_tier
    );
    assert_eq!(
        slow_row.seat_health.coalesced_states,
        slow_health.coalesced_states
    );
}

#[test]
fn ecs_free_client_io_handle_pumps_acks_and_coalesces_catchup_inputs() {
    #[derive(Debug, Clone, PartialEq)]
    struct Blob(Vec<u8>);
    impl NetCodec for Blob {
        fn encode(&self, w: &mut WireWriter) {
            let _ = w.bytes_u16(&self.0, 16 * 1024);
        }
        fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
            Ok(Self(r.bytes_u16(16 * 1024)?.to_vec()))
        }
    }
    struct DirectGame;
    impl NetGame for DirectGame {
        type Message = Blob;
        type Input = u32;
        type JoinData = ();
        const GAME_ID: &'static str = "test.slow_client.direct";
        const PROTOCOL_VERSION: u32 = 1;
    }

    let run_stream_case = |with_pump: bool| -> (u64, u64, u64) {
        let net = LoopbackNet::new();
        let saddr = SocketAddr::from(([127, 0, 0, 1], 7760));
        let caddr = SocketAddr::from(([127, 0, 0, 1], 7761));

        let stream_chan = regia_net::connection::Channel::Stream(regia_net::connection::StreamId(
            regia_net::connection::StreamId::FIRST_GAME,
        ));
        let small_stream = vec![regia_net::connection::StreamSpec {
            window_bytes: 24 * 1024,
            ..regia_net::connection::StreamSpec::ordered(0)
        }];

        let mut scfg = ServerConfig {
            tick_rate_hz: 60,
            crypto: CryptoMode::Required,
            conditioner: ConditionerConfig {
                enabled: true,
                seed: 42,
                delay_ms: 54,
                jitter_ms: 2,
                ..ConditionerConfig::default()
            },
            ..ServerConfig::default()
        };
        scfg.link.rate.enabled = false;
        scfg.link.streams = small_stream.clone();
        let mut server =
            NetServer::<DirectGame, _>::with_secret(net.bind(saddr).expect("bind"), scfg, [9; 32]);

        let mut ccfg = ClientConfig {
            crypto: CryptoMode::Required,
            conditioner: ConditionerConfig {
                enabled: true,
                seed: 43,
                delay_ms: 54,
                jitter_ms: 2,
                ..ConditionerConfig::default()
            },
            ..ClientConfig::default()
        };
        ccfg.link.rate.enabled = false;
        ccfg.link.streams = small_stream;
        let client = NetClient::<DirectGame, _>::connect(net.bind(caddr).expect("bind"), saddr, ccfg, &())
            .expect("connect");
        let handle = ClientIoHandle::manual(client, IoPumpConfig::default());

        // Handshake at 60 Hz.
        let mut now = 0u64;
        let mut peer = None;
        for _ in 0..80 {
            now += 16;
            server.receive(now);
            while let Some(ev) = server.poll_event() {
                if let ServerEvent::PeerJoined { peer: p, .. } = ev {
                    peer = Some(p);
                }
            }
            server.flush(now);
            handle.with_client(|c| {
                c.receive(now);
                while c.poll_event().is_some() {}
                c.flush(now);
            });
        }
        let peer = peer.expect("peer joined");

        // Now run the client render loop at ~4 fps (250 ms/frame) while the server streams
        // 4 KiB every 32 ms (~125 KiB/s) over a 24 KiB window.
        let mut next_frame = now + 250;
        let mut input_tick = 1u64;
        for step in 0..240u64 {
            now += 16;
            server.receive(now);
            while server.poll_event().is_some() {}
            if step.is_multiple_of(2) {
                let _ = server.send(peer, stream_chan, &Blob(vec![0x5A; 4_000]));
            }
            server.flush(now);

            if with_pump {
                handle.pump_at(now);
            }

            if now >= next_frame {
                next_frame = now + 250;
                handle.with_client(|c| {
                    c.receive(now);
                    while c.poll_event().is_some() {}
                    // Simulate 6 catch-up fixed steps emitting inputs in one render frame.
                    for _ in 0..6 {
                        let _ = c.send_input(input_tick, input_tick as u32);
                        input_tick += 1;
                    }
                    c.flush(now);
                });
            }
        }

        let row = server
            .peer_rows()
            .into_iter()
            .find(|r| r.id == peer.0)
            .expect("peer row");
        let client = handle.into_client().expect("into_client");
        (
            row.link.stream_blocked,
            row.link.credit_limited_ms,
            client.catchup_inputs_coalesced(),
        )
    };

    let (blocked_off, credit_ms_off, coalesced_off) = run_stream_case(false);
    let (blocked_on, credit_ms_on, coalesced_on) = run_stream_case(true);
    eprintln!(
        "DIRECT-24K-WINDOW | no_pump: blocked={blocked_off} credit_ms={credit_ms_off} coal={coalesced_off} | with_pump: blocked={blocked_on} credit_ms={credit_ms_on} coal={coalesced_on}"
    );
    assert!(
        blocked_off > 0 && credit_ms_off > 0,
        "without decoupled pump, 24 KiB window must stall on MAX_STREAM_DATA credit"
    );
    assert_eq!(
        blocked_on, 0,
        "with decoupled 16 ms pump, MAX_STREAM_DATA credits never stall (got {blocked_on})"
    );
    assert_eq!(
        credit_ms_on, 0,
        "with decoupled 16 ms pump, credit_limited_ms must stay 0 (got {credit_ms_on})"
    );
    assert!(
        coalesced_on > 0 && coalesced_off > 0,
        "multi-substep catch-up inputs must coalesce unsent overlapping bundles"
    );
}

/// The background pump follows the clock the game drives the client on, wherever that clock
/// started: during a stall it resends the newest input and the client's time moves on.
#[test]
fn a_spawned_pump_continues_the_games_clock() {
    struct ClockGame;
    impl NetGame for ClockGame {
        type Message = NetFrame;
        type Input = u32;
        type JoinData = ();
        const GAME_ID: &'static str = "test.slow_client.clock";
        const PROTOCOL_VERSION: u32 = 1;
    }
    // The game's clock is hours ahead of the pump's own.
    const START_MS: u64 = 10_000_000;
    let net = LoopbackNet::new();
    let saddr = SocketAddr::from(([127, 0, 0, 1], 7770));
    let mut server = NetServer::<ClockGame, _>::with_secret(
        net.bind(saddr).expect("bind"),
        ServerConfig::default(),
        [9; 32],
    );
    let client = NetClient::<ClockGame, _>::connect(
        net.bind(SocketAddr::from(([127, 0, 0, 1], 7771))).expect("bind"),
        saddr,
        ClientConfig::default(),
        &(),
    )
    .expect("connect");
    let handle = ClientIoHandle::spawn(
        client,
        IoPumpConfig {
            interval_ms: 5,
            ..IoPumpConfig::default()
        },
    );
    let mut now = START_MS;
    while !handle.with_client(|c| c.is_connected()) {
        now += 16;
        server.update(now);
        handle.with_client(|c| c.update(now));
        assert!(now < START_MS + 5_000, "no join");
    }
    handle.with_client(|c| {
        c.receive(now);
        c.send_input(1, 7).expect("input");
        c.flush(now);
    });
    // The game loop stands still. The server is not run, so the input stays unacknowledged.
    let stalled = Instant::now();
    while handle.with_client(|c| c.input_resends()) == 0 {
        assert!(
            stalled.elapsed() < Duration::from_secs(10),
            "the stalled input was never resent"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
