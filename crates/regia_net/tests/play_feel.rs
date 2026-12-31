// SPDX-License-Identifier: MPL-2.0
//! Player-felt netcode harness (ADR-17195): runs a listen host (`NetMode::ListenServer`) and two
//! clients (`NetMode::Client`) as separate `App` worlds through the link conditioner with the full
//! plugin schedule (`PreUpdate` receive, `FixedUpdate` apply/gameplay/predict/assign/gather/send,
//! `PostUpdate` flush/interpolate + render-frame loop), driving scripted inputs on moving
//! vehicle-like bodies plus fast predicted projectiles.
//!
//! Virtual time only (no wall-clock sleeps, no sockets). Prints a per-client/per-second summary
//! table and writes JSON reports under `target/play_feel/` (atomically).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glam::{Quat, Vec3};
use regia_app::{App, FixedTime, FixedUpdate, TimeUpdateStrategy};
use regia_ecs::prelude::*;
use regia_net::crypto::CryptoMode;
use regia_net::interp::{NetInterpolation, install_interpolation};
use regia_net::link::{LinkClock, LinkInterpolationPlugin, LinkOptions, NetLink, NetLinkPlugin};
use regia_net::play_feel::{PLAY_FEEL_SNAP_THRESHOLD_M, PredictionRunState, PredictionStatus};
use regia_net::predict::{
    ClientPrediction, NetVisualOffset, PredictionEvents, PredictionStatusChanged, ServerPrediction,
    prediction_status, report_rules_hashes,
};
use regia_net::predict_driver::{
    DriverSettings, PredictedSim, PredictionDriver, Reconcile as DriverReconcile,
};
use regia_net::prelude::*;
use regia_net::replication::{NetPredicted, NetVelocity, TransformReplication, register_replicated};
use regia_net::runtime::NetNode;
use regia_net::{
    InputCommand, NetId, NetInput, NetMode, NetOwner, NetPlayer, NetPlayerId, NetPlugin, NetRole, NetSet,
    NetSettings, Replicate, ReplicateOptions, Replicated, Tolerance, add_net_input, add_predicted_systems,
    predict,
};
use regia_scene::transform::Transform;
use serde::Serialize;

const TICK_HZ: f64 = 60.0;
const TICK_US: u64 = 16_667;
const SEND_EVERY_TICKS: u32 = 2;
/// Non-origin spawn coordinate modeled on the field match's 1678 m spawn placement.
const SPAWN_ORIGIN_X: f32 = 1678.0;

// ---- game simulation ----------------------------------------------------------------------------

#[derive(Debug)]
struct PlayFeelGame;

impl NetGame for PlayFeelGame {
    type Message = regia_net::bridge::NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.play_feel";
    const PROTOCOL_VERSION: u32 = 1;
}

/// Scripted vehicle control input.
#[derive(Clone, Debug, PartialEq, Default, Replicate)]
struct VehicleInput {
    /// Throttle percentage in `-100..=100`.
    throttle: i8,
    /// Steering percentage in `-100..=100`.
    steer: i8,
    /// One-shot trigger for firing a fast projectile.
    fire: bool,
}

impl NetInput for VehicleInput {
    fn on_missing(last: &Self) -> Self {
        Self {
            fire: false,
            ..last.clone()
        }
    }

    fn merge_late(late: &Self, next: &Self) -> Self {
        Self {
            throttle: next.throttle,
            steer: next.steer,
            fire: late.fire || next.fire,
        }
    }
}

/// Replicated and predicted kinematic state of a vehicle-like hovercraft.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct VehicleState {
    vel: Vec3,
    yaw: f32,
}

/// Replicated fast projectile spawned via `spawn_predicted` (80 m/s).
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct FastBolt {
    vel: Vec3,
    ttl_ticks: u16,
}

/// Local gameplay tuning factor (1.0 normally; shifted on a rules-mismatch client).
#[derive(Resource, Clone, Copy, Debug)]
struct RuleTuning {
    accel_scale: f32,
}

impl Default for RuleTuning {
    fn default() -> Self {
        Self { accel_scale: 1.0 }
    }
}

/// Scripted input generator attached to each player world.
#[derive(Resource, Clone, Copy)]
struct InputDriver {
    seed_offset: u32,
    impulse_period: u32,
    active_tick: u32,
}

impl InputDriver {
    fn sample(self, tick: u32) -> VehicleInput {
        // Alternate cruising, steering curves, and clean zero-to-full throttle impulses so
        // input-to-own-motion latency can be observed accurately every second.
        let phase = (tick.wrapping_add(self.seed_offset)) % self.impulse_period;
        let throttle = if phase < 10 {
            0
        } else if phase < 45 {
            100
        } else {
            60
        };
        let steer = if phase < 10 {
            0
        } else if (tick / 90).is_multiple_of(2) {
            25
        } else {
            -25
        };
        let fire = phase == 18;
        VehicleInput {
            throttle,
            steer,
            fire,
        }
    }
}

/// Records the client's most recently written scripted input per tick for latency measurement.
#[derive(Resource, Default)]
struct LocalInputLog {
    /// `(sim_tick, speed_at_press)` recorded when throttle steps up from 0 to > 0.
    impulses: Vec<(u32, f32)>,
    last_throttle: i8,
    ticks_written: u32,
}

/// Server-only record of when the host seat's local input was written vs consumed.
#[derive(Resource, Default)]
struct HostSeatLagTracker {
    max_lag_ticks: u32,
    samples: u64,
}

type InputsQuery<'w, 's> = Query<'w, 's, (&'static NetPlayer, &'static InputCommand<VehicleInput>)>;

fn input_for_player(inputs: &InputsQuery, player: Option<NetPlayerId>) -> VehicleInput {
    let Some(player) = player else {
        return VehicleInput::default();
    };
    inputs
        .iter()
        .find(|(p, _)| p.id == player)
        .map(|(_, c)| c.value.clone())
        .unwrap_or_default()
}

type VehicleQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Transform,
        &'static mut VehicleState,
        Option<&'static mut NetVelocity>,
        Option<&'static NetOwner>,
        Option<&'static NetRole>,
    ),
    Without<FastBolt>,
>;

fn step_vehicles(
    cx: regia_net::PredictionCx,
    inputs: InputsQuery,
    tuning: Res<RuleTuning>,
    mut vehicles: VehicleQuery,
) {
    let dt = 1.0_f32 / TICK_HZ as f32;
    for (mut tr, mut st, vel_comp, owner, role) in &mut vehicles {
        if !cx.simulates(role) {
            continue;
        }
        let inp = input_for_player(&inputs, cx.owner_player(owner));
        let yaw_rate = (f32::from(inp.steer) / 100.0) * 1.4;
        st.yaw += yaw_rate * dt;
        let (sy, cy) = st.yaw.sin_cos();
        let fwd = Vec3::new(sy, 0.0, cy);
        let accel = (f32::from(inp.throttle) / 100.0) * 18.0 * tuning.accel_scale;
        let drag = 1.0 - 1.5 * dt;
        st.vel = st.vel * drag + fwd * (accel * dt);
        tr.translation += st.vel * dt;
        tr.rotation = Quat::from_rotation_y(st.yaw);
        if let Some(mut nv) = vel_comp {
            nv.0 = st.vel;
        }
    }
}

type VehicleShotQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static Transform,
        &'static VehicleState,
        Option<&'static NetOwner>,
        Option<&'static NetRole>,
    ),
    Without<FastBolt>,
>;

fn fire_bolts(mut cx: regia_net::PredictionCx, inputs: InputsQuery, vehicles: VehicleShotQuery<'_, '_>) {
    let mut shots = Vec::new();
    for (tr, st, owner, role) in &vehicles {
        if !cx.simulates(role) {
            continue;
        }
        let Some(player) = cx.owner_player(owner) else {
            continue;
        };
        if input_for_player(&inputs, Some(player)).fire {
            let (sy, cy) = st.yaw.sin_cos();
            let dir = Vec3::new(sy, 0.0, cy);
            shots.push((player, tr.translation + dir * 2.0, st.vel + dir * 80.0));
        }
    }
    for (player, pos, vel) in shots {
        cx.spawn_predicted(
            player,
            (
                Replicated {
                    transform: TransformReplication::Movement,
                    ..Replicated::default()
                },
                Transform::from_translation(pos),
                NetVelocity(vel),
                FastBolt { vel, ttl_ticks: 45 },
                NetPredicted,
                NetOwner(player.peer),
            ),
        );
    }
}

fn step_bolts(
    cx: regia_net::PredictionCx,
    mut commands: Commands,
    mut bolts: Query<(Entity, &mut Transform, &mut FastBolt, Option<&NetRole>)>,
) {
    let dt = 1.0_f32 / TICK_HZ as f32;
    for (e, mut tr, mut bolt, role) in &mut bolts {
        if !cx.simulates(role) {
            continue;
        }
        tr.translation += bolt.vel * dt;
        if bolt.ttl_ticks > 0 {
            bolt.ttl_ticks -= 1;
        }
        if cx.is_server() && bolt.ttl_ticks == 0 {
            commands.entity(e).despawn();
        }
    }
}

/// Client `NetSet::Gameplay` system: writes the scripted input into the local player controller.
fn feed_client_input(
    mut driver: ResMut<InputDriver>,
    mut log: ResMut<LocalInputLog>,
    mut q: Query<&mut InputCommand<VehicleInput>, With<NetPlayer>>,
    vehicles: Query<(&VehicleState, &NetRole), Without<FastBolt>>,
) {
    driver.active_tick = driver.active_tick.saturating_add(1);
    let inp = driver.sample(driver.active_tick);
    for mut cmd in &mut q {
        cmd.value = inp.clone();
    }
    log.ticks_written = log.ticks_written.saturating_add(1);
    if log.last_throttle == 0
        && inp.throttle > 0
        && let Some((st, _)) = vehicles.iter().find(|(_, r)| **r == NetRole::Predicted)
    {
        log.impulses.push((driver.active_tick, st.vel.length()));
    }
    log.last_throttle = inp.throttle;
}

/// Listen-host `NetSet::Gameplay` system: writes the host seat's local input and measures seat lag.
fn feed_host_input(
    mut driver: ResMut<InputDriver>,
    node: Res<NetNode>,
    mut tracker: ResMut<HostSeatLagTracker>,
    mut q: Query<(&NetPlayer, &mut InputCommand<VehicleInput>)>,
) {
    driver.active_tick = driver.active_tick.saturating_add(1);
    let inp = driver.sample(driver.active_tick);
    for (p, mut cmd) in &mut q {
        if p.id.peer == PeerId::SERVER {
            cmd.value = inp.clone();
            let lag = node.tick.0.saturating_sub(cmd.tick.0);
            if tracker.samples > 2 {
                tracker.max_lag_ticks = tracker.max_lag_ticks.max(lag);
            }
            tracker.samples += 1;
        }
    }
}

fn setup_net_world(world: &mut World) {
    register_replicated::<VehicleState>(world, ReplicateOptions::default());
    register_replicated::<FastBolt>(world, ReplicateOptions::default());
    add_net_input::<VehicleInput>(world).expect("register VehicleInput");
    predict::<Transform>(world, Tolerance::pose(0.02, 0.02)).expect("predict Transform");
    predict::<VehicleState>(world, Tolerance::Exact).expect("predict VehicleState");
    predict::<FastBolt>(world, Tolerance::Exact).expect("predict FastBolt");
    regia_net::predict::predict_local_writes::<NetVelocity>(world);
    add_predicted_systems(world, (step_vehicles, fire_bolts, step_bolts).chain());
}

fn build_app(mode: NetMode, seed_offset: u32, tuning: RuleTuning, predict_on_rules_mismatch: bool) -> App {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, TICK_HZ);
    // Real game clients allow catch-up fixed substeps on slow render frames (enable_fixed_step
    // pins max_substeps to 1 for single-step captures).
    app.world_mut().resource_mut::<FixedTime>().max_substeps = FixedTime::default().max_substeps;
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(TICK_US)));
    let mut settings = NetSettings::default();
    settings.replication.send_every_ticks = SEND_EVERY_TICKS;
    settings.session.predict_on_rules_mismatch = predict_on_rules_mismatch;
    app.insert_resource(settings);
    app.add_plugins((NetPlugin { mode }, NetLinkPlugin));
    if mode == NetMode::Client {
        install_interpolation(app.world_mut(), TICK_HZ, f64::from(SEND_EVERY_TICKS));
        app.add_plugins(LinkInterpolationPlugin);
    }
    setup_net_world(app.world_mut());
    app.insert_resource(tuning);
    app.insert_resource(InputDriver {
        seed_offset,
        impulse_period: 60,
        active_tick: 0,
    });
    if mode == NetMode::Client {
        app.init_resource::<LocalInputLog>();
        app.add_systems(FixedUpdate, feed_client_input.in_set(NetSet::Gameplay));
    } else {
        app.init_resource::<HostSeatLagTracker>();
        app.world_mut().spawn((
            NetPlayer {
                id: NetPlayerId {
                    peer: PeerId::SERVER,
                    local: 0,
                },
            },
            InputCommand::<VehicleInput>::default(),
        ));
        app.add_systems(FixedUpdate, feed_host_input.in_set(NetSet::Gameplay));
    }
    app
}

fn spawn_vehicle(world: &mut World, owner: PeerId, pos: Vec3) -> Entity {
    world
        .spawn((
            Replicated {
                transform: TransformReplication::Movement,
                ..Replicated::default()
            },
            Transform::from_translation(pos),
            NetVelocity(Vec3::ZERO),
            VehicleState::default(),
            NetPredicted,
            NetOwner(owner),
        ))
        .id()
}

// ---- scenario configuration & metrics -----------------------------------------------------------

#[derive(Clone, Debug)]
struct ClientFrameProfile {
    /// Repeating sequence of frame durations in microseconds.
    frame_pattern_us: Vec<u64>,
    /// Optional mid-match stall: `(start_measured_ms, duration_ms)` network blackout on this client.
    stall: Option<(u64, u64)>,
    /// Local rule tuning scale (`1.0` = matches host).
    accel_scale: f32,
    /// Optional `(local_hash, remote_hash, safe_to_predict)` to report on connect.
    rules_hashes: Option<(u64, u64, bool)>,
    /// `SessionSettings::predict_on_rules_mismatch`.
    predict_on_rules_mismatch: bool,
}

impl Default for ClientFrameProfile {
    fn default() -> Self {
        Self {
            frame_pattern_us: vec![TICK_US],
            stall: None,
            accel_scale: 1.0,
            rules_hashes: None,
            predict_on_rules_mismatch: true,
        }
    }
}

#[derive(Clone, Debug)]
struct ScenarioConfig {
    name: &'static str,
    port: u16,
    rtt_ms: u64,
    jitter_ms: u64,
    loss: f64,
    reorder: f64,
    reorder_max_ms: u64,
    seed: u64,
    warmup_ms: u64,
    measure_ms: u64,
    clients: Vec<ClientFrameProfile>,
    /// Spawn a late vehicle at `(SPAWN_ORIGIN_X, 0, 0)` after connect to verify spawn placement.
    spawn_at_far_origin: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
struct PerSecondMetrics {
    second: u32,
    predicted_ticks_delta: u64,
    own_snaps_over_25cm: u64,
    own_max_correction_m: f32,
    remote_jitter_max_m: f32,
    interp_underruns_delta: u64,
    interp_extrapolation_ms_delta: f64,
    dropped_inputs_delta: u64,
    duplicated_inputs_delta: u64,
    host_remote_seat_lag_max: u32,
}

#[derive(Clone, Debug, Default, Serialize)]
struct ClientReport {
    client_index: usize,
    peer_id: u32,
    prediction_state: String,
    prediction_reason: String,
    predicted_ticks_total: u64,
    input_latency_ticks_mean: f32,
    input_latency_ticks_max: u32,
    own_correction_snaps_over_25cm: u64,
    own_correction_max_m: f32,
    own_rendered_jump_max_m: f32,
    own_reconcile_snaps: u64,
    own_corrections: u64,
    own_resets: u64,
    own_resyncs: u64,
    spawn_placements: u64,
    remote_jitter_p95_m: f32,
    remote_jitter_max_m: f32,
    interp_underruns: u64,
    interp_extrapolation_ms: f64,
    interp_resyncs: u64,
    host_remote_seat_lag_mean: f32,
    host_remote_seat_lag_max: u32,
    dropped_inputs: u64,
    duplicated_inputs: u64,
    stall_recovery_ms: Option<f64>,
    post_recovery_snaps_over_25cm: u64,
    post_recovery_resyncs: u64,
    post_recovery_interp_underruns: u64,
    per_second: Vec<PerSecondMetrics>,
}

#[derive(Clone, Debug, Serialize)]
struct ScenarioReport {
    scenario: String,
    rtt_ms: u64,
    jitter_ms: u64,
    loss: f64,
    reorder: f64,
    host_local_seat_lag_max: u32,
    clients: Vec<ClientReport>,
}

struct ClientMeasureState {
    peer_id: Option<PeerId>,
    pattern_idx: usize,
    next_frame_us: u64,
    prev_own_pos: Option<Vec3>,
    prev_own_speed: Option<f32>,
    prev_own_tick: Option<u32>,
    own_rendered_jump_max_m: f32,
    /// Pending input impulses `(press_sim_tick, speed_at_press)` awaiting positive acceleration.
    pending_impulses: Vec<(u32, f32)>,
    seen_impulses: usize,
    latencies: Vec<u32>,
    prev_rollbacks: u64,
    /// Per remote proxy entity: recent `(frame_time_s, rendered_pos)` samples for 2nd difference.
    proxy_samples: BTreeMap<u32, Vec<(f64, Vec3)>>,
    jitter_samples_m: Vec<f32>,
    /// Baselines captured at end of warmup so metrics cover steady measured play.
    base_predicted_ticks: u64,
    base_snaps_over_25cm: u64,
    base_reconcile_snaps: u64,
    base_corrections: u64,
    base_resets: u64,
    base_resyncs: u64,
    base_interp_underruns: u64,
    base_interp_extrap_ms: f64,
    base_interp_resyncs: u64,
    base_dropped_inputs: u64,
    base_duplicated_inputs: u64,
    /// Per-second snapshots.
    last_sec_bucket: u32,
    sec_prev_pred: u64,
    sec_prev_snaps_25: u64,
    sec_prev_underruns: u64,
    sec_prev_extrap_ms: f64,
    sec_prev_dropped: u64,
    sec_prev_dup: u64,
    sec_max_corr_m: f32,
    sec_max_jitter_m: f32,
    sec_max_seat_lag: u32,
    per_second: Vec<PerSecondMetrics>,
    seat_lag_sum: u64,
    seat_lag_samples: u64,
    seat_lag_max: u32,
    /// Stall recovery tracking: `(time_ms_after_stall, healthy_now)` samples.
    stall_samples: Vec<(u64, bool, u64, u64, u64)>,
    stall_applied: bool,
    stall_cleared: bool,
}

impl ClientMeasureState {
    fn new() -> Self {
        Self {
            peer_id: None,
            pattern_idx: 0,
            next_frame_us: 0,
            prev_own_pos: None,
            prev_own_speed: None,
            prev_own_tick: None,
            own_rendered_jump_max_m: 0.0,
            pending_impulses: Vec::new(),
            seen_impulses: 0,
            latencies: Vec::new(),
            prev_rollbacks: 0,
            proxy_samples: BTreeMap::new(),
            jitter_samples_m: Vec::new(),
            base_predicted_ticks: 0,
            base_snaps_over_25cm: 0,
            base_reconcile_snaps: 0,
            base_corrections: 0,
            base_resets: 0,
            base_resyncs: 0,
            base_interp_underruns: 0,
            base_interp_extrap_ms: 0.0,
            base_interp_resyncs: 0,
            base_dropped_inputs: 0,
            base_duplicated_inputs: 0,
            last_sec_bucket: 0,
            sec_prev_pred: 0,
            sec_prev_snaps_25: 0,
            sec_prev_underruns: 0,
            sec_prev_extrap_ms: 0.0,
            sec_prev_dropped: 0,
            sec_prev_dup: 0,
            sec_max_corr_m: 0.0,
            sec_max_jitter_m: 0.0,
            sec_max_seat_lag: 0,
            per_second: Vec::new(),
            seat_lag_sum: 0,
            seat_lag_samples: 0,
            seat_lag_max: 0,
            stall_samples: Vec::new(),
            stall_applied: false,
            stall_cleared: false,
        }
    }
}

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn make_conditioner(cfg: &ScenarioConfig, seed: u64) -> ConditionerConfig {
    if cfg.rtt_ms == 0 && cfg.jitter_ms == 0 && cfg.loss == 0.0 && cfg.reorder == 0.0 {
        return ConditionerConfig::default();
    }
    ConditionerConfig {
        enabled: true,
        seed,
        loss: cfg.loss,
        duplicate: 0.0,
        reorder: cfg.reorder,
        reorder_max_ms: cfg.reorder_max_ms,
        delay_ms: cfg.rtt_ms / 2,
        jitter_ms: cfg.jitter_ms,
        burst_start_ms: 0,
        burst_len_ms: 0,
        burst_loss: 1.0,
    }
}

fn percentile_f32(values: &mut [f32], pct: usize) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f32::total_cmp);
    let idx = (values.len() - 1) * pct / 100;
    values[idx]
}

fn own_vehicle_rendered(world: &mut World) -> Option<(Vec3, Vec3)> {
    let mut q = world
        .query_filtered::<(&Transform, &VehicleState, Option<&NetVisualOffset>, &NetRole), Without<FastBolt>>(
        );
    q.iter(world)
        .find(|(_, _, _, r)| **r == NetRole::Predicted)
        .map(|(tr, st, off, _)| (tr.translation + off.map_or(Vec3::ZERO, |o| o.translation), st.vel))
}

fn remote_proxy_positions(world: &mut World) -> Vec<(u32, Vec3)> {
    let mut q = world.query_filtered::<(&NetId, &Transform, &NetRole), Without<FastBolt>>();
    q.iter(world)
        .filter(|(_, _, r)| **r == NetRole::Proxy)
        .map(|(id, tr, _)| (id.0, tr.translation))
        .collect()
}

fn server_input_counters(host: &World, peer: PeerId) -> (u64, u64, Option<u32>) {
    let player = NetPlayerId { peer, local: 0 };
    let Some(sp) = host.get_resource::<ServerPrediction>() else {
        return (0, 0, None);
    };
    match sp.players.get(&player) {
        Some(st) => (st.missing, st.late + st.flood, st.newest_tick.map(|t| t.0)),
        None => (0, 0, None),
    }
}

fn run_scenario(cfg: &ScenarioConfig) -> ScenarioReport {
    let net = LoopbackNet::new();
    let host_addr = addr(cfg.port);
    let mut host = build_app(NetMode::ListenServer, 0, RuleTuning::default(), true);
    let host_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        conditioner: make_conditioner(cfg, cfg.seed),
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        label: "host".into(),
        ..LinkOptions::default()
    };
    host.world_mut()
        .resource_mut::<NetLink>()
        .host::<PlayFeelGame>(Box::new(net.bind(host_addr).expect("bind host")), &host_opts)
        .expect("host start");
    let host_start_pos = if cfg.spawn_at_far_origin {
        Vec3::new(SPAWN_ORIGIN_X, 0.0, -20.0)
    } else {
        Vec3::new(0.0, 0.0, -20.0)
    };
    spawn_vehicle(host.world_mut(), PeerId::SERVER, host_start_pos);

    let mut clients: Vec<App> = Vec::with_capacity(cfg.clients.len());
    let mut states: Vec<ClientMeasureState> = Vec::with_capacity(cfg.clients.len());
    for (idx, cp) in cfg.clients.iter().enumerate() {
        let mut client = build_app(
            NetMode::Client,
            (idx as u32 + 1) * 17,
            RuleTuning {
                accel_scale: cp.accel_scale,
            },
            cp.predict_on_rules_mismatch,
        );
        let copts = LinkOptions {
            clock: LinkClock::Manual {
                start_ms: 0,
                step_us: 0,
            },
            conditioner: make_conditioner(cfg, cfg.seed.wrapping_add((idx as u64 + 1) * 97)),
            tick_rate_hz: TICK_HZ as u32,
            crypto: CryptoMode::Auto,
            name: format!("remote-client-{idx}"),
            label: format!("client-{idx}"),
            ..LinkOptions::default()
        };
        client
            .world_mut()
            .resource_mut::<NetLink>()
            .connect::<PlayFeelGame>(
                Box::new(net.bind(addr(0)).expect("bind client")),
                host_addr,
                &copts,
            )
            .expect("client connect");
        if let Some((local_h, remote_h, safe)) = cp.rules_hashes {
            report_rules_hashes(client.world_mut(), local_h, remote_h, safe);
        }
        clients.push(client);
        states.push(ClientMeasureState::new());
    }

    // Event-driven virtual clock across host and all clients.
    let mut host_next_us: u64 = 0;
    let mut connected_at_us: Option<u64> = None;
    let mut measure_start_us: Option<u64> = None;
    let mut spawned_clients: Vec<bool> = vec![false; clients.len()];
    let max_total_us = (cfg.warmup_ms + cfg.measure_ms + 8_000) * 1_000;

    loop {
        let mut next_us = host_next_us;
        for st in &states {
            next_us = next_us.min(st.next_frame_us);
        }
        if next_us > max_total_us {
            break;
        }
        if let Some(m_start) = measure_start_us
            && next_us >= m_start + cfg.measure_ms * 1_000
        {
            break;
        }

        // Step host when due.
        if host_next_us <= next_us {
            host.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(TICK_US)));
            host.world_mut()
                .resource_mut::<NetLink>()
                .set_manual_time_us(next_us);
            host.update();
            // Spawn vehicles for newly joined peers at the far spawn origin if configured.
            let events = host.world_mut().resource_mut::<NetLink>().take_events();
            for ev in events {
                if let regia_net::link::LinkEvent::Joined { peer, .. } = ev {
                    let slot = (peer.0 as usize).saturating_sub(1);
                    if slot < spawned_clients.len() && !spawned_clients[slot] {
                        spawned_clients[slot] = true;
                        let pos = if cfg.spawn_at_far_origin {
                            Vec3::new(SPAWN_ORIGIN_X, 0.0, (slot as f32) * 12.0)
                        } else {
                            Vec3::new(0.0, 0.0, (slot as f32) * 12.0)
                        };
                        spawn_vehicle(host.world_mut(), peer, pos);
                    }
                }
            }
            host_next_us = next_us + TICK_US;
        }

        // Step each client when due.
        for (idx, client) in clients.iter_mut().enumerate() {
            if states[idx].next_frame_us > next_us {
                continue;
            }
            let pat = &cfg.clients[idx].frame_pattern_us;
            let dt_us = pat[states[idx].pattern_idx % pat.len()];
            states[idx].pattern_idx += 1;

            // Apply or clear mid-match 400 ms stall on this client's conditioner (total blackout).
            if let (Some(m_start), Some((stall_at_ms, stall_dur_ms))) =
                (measure_start_us, cfg.clients[idx].stall)
            {
                let elapsed_ms = next_us.saturating_sub(m_start) / 1_000;
                if !states[idx].stall_applied && elapsed_ms >= stall_at_ms {
                    states[idx].stall_applied = true;
                    let mut c = make_conditioner(cfg, cfg.seed.wrapping_add(700 + idx as u64));
                    c.enabled = true;
                    c.loss = 1.0;
                    client.world_mut().resource_mut::<NetLink>().set_conditioner(c);
                    let mut hc = make_conditioner(cfg, cfg.seed.wrapping_add(800));
                    hc.enabled = true;
                    hc.loss = 1.0;
                    host.world_mut().resource_mut::<NetLink>().set_conditioner(hc);
                } else if states[idx].stall_applied
                    && !states[idx].stall_cleared
                    && elapsed_ms >= stall_at_ms + stall_dur_ms
                {
                    states[idx].stall_cleared = true;
                    client
                        .world_mut()
                        .resource_mut::<NetLink>()
                        .set_conditioner(make_conditioner(
                            cfg,
                            cfg.seed.wrapping_add((idx as u64 + 1) * 97 + 1),
                        ));
                    host.world_mut()
                        .resource_mut::<NetLink>()
                        .set_conditioner(make_conditioner(cfg, cfg.seed.wrapping_add(1)));
                }
            }

            client.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(dt_us)));
            client
                .world_mut()
                .resource_mut::<NetLink>()
                .set_manual_time_us(next_us);
            client.update();

            if states[idx].peer_id.is_none()
                && let Some(peer) = client
                    .world()
                    .resource::<NetLink>()
                    .status()
                    .and_then(|s| s.peer_id)
            {
                states[idx].peer_id = Some(PeerId(peer));
            }

            // Record measurements during the measured window.
            if let Some(m_start) = measure_start_us
                && next_us >= m_start
            {
                let elapsed_ms = (next_us - m_start) / 1_000;
                let sec_bucket = (elapsed_ms / 1_000) as u32;

                // 1. Input-to-own-motion latency (positive speed step after throttle 0 -> 100).
                let new_impulses: Vec<(u32, f32)> = {
                    let log = client.world().resource::<LocalInputLog>();
                    log.impulses[states[idx].seen_impulses..].to_vec()
                };
                states[idx].seen_impulses += new_impulses.len();
                states[idx].pending_impulses.extend(new_impulses);
                let cur_sim_tick = client.world().resource::<InputDriver>().active_tick;
                if let Some((own_pos, own_vel)) = own_vehicle_rendered(client.world_mut()) {
                    let own_speed = own_vel.length();
                    let prev_pos = states[idx].prev_own_pos;
                    let prev_speed = states[idx].prev_own_speed;
                    let prev_tick = states[idx].prev_own_tick;
                    if let (Some(pp), Some(pt)) = (prev_pos, prev_tick) {
                        let dt_ticks = cur_sim_tick.saturating_sub(pt).max(1) as f32;
                        let expected_step = own_speed * (dt_ticks / TICK_HZ as f32) + 0.35;
                        let step_dist = own_pos.distance(pp);
                        let excess = (step_dist - expected_step).max(0.0);
                        states[idx].own_rendered_jump_max_m = states[idx].own_rendered_jump_max_m.max(excess);
                    }
                    states[idx].prev_own_pos = Some(own_pos);
                    states[idx].prev_own_speed = Some(own_speed);
                    states[idx].prev_own_tick = Some(cur_sim_tick);

                    let pending = std::mem::take(&mut states[idx].pending_impulses);
                    let mut still_pending = Vec::new();
                    for (press_tick, press_speed) in pending {
                        let ref_speed = prev_speed.map_or(press_speed, |ps| ps.min(press_speed));
                        if own_speed > ref_speed + 0.02 || cur_sim_tick.saturating_sub(press_tick) > 30 {
                            states[idx]
                                .latencies
                                .push(cur_sim_tick.saturating_sub(press_tick));
                        } else {
                            still_pending.push((press_tick, press_speed));
                        }
                    }
                    states[idx].pending_impulses = still_pending;
                }

                // 2. Remote-entity jitter (2nd difference of rendered proxy position).
                let proxies = remote_proxy_positions(client.world_mut());
                let t_s = next_us as f64 / 1_000_000.0;
                for (nid, pos) in proxies {
                    let hist = states[idx].proxy_samples.entry(nid).or_default();
                    hist.push((t_s, pos));
                    if hist.len() >= 3 {
                        let n = hist.len();
                        let (t0, p0) = hist[n - 3];
                        let (t1, p1) = hist[n - 2];
                        let (t2, p2) = hist[n - 1];
                        let dt1 = (t1 - t0) as f32;
                        let dt2 = (t2 - t1) as f32;
                        if dt1 > 1e-4 && dt2 > 1e-4 {
                            let v1 = (p1 - p0) / dt1;
                            let v2 = (p2 - p1) / dt2;
                            // Normalize to a 60 Hz frame step so 20 fps and 60 fps compare cleanly.
                            let second_diff_m = (v2 - v1).length() * (1.0 / TICK_HZ as f32);
                            // Ignore spawn/teleport jumps > 10 m when computing steady jitter.
                            if p2.distance(p1) < 10.0 && p1.distance(p0) < 10.0 {
                                states[idx].jitter_samples_m.push(second_diff_m);
                                states[idx].sec_max_jitter_m =
                                    states[idx].sec_max_jitter_m.max(second_diff_m);
                            }
                        }
                    }
                }

                // 3. Host remote seat lag & per-second bucket rollup.
                let host_tick = host.world().resource::<NetNode>().tick.0;
                let cp = client.world().resource::<ClientPrediction>();
                let ni = client.world().resource::<NetInterpolation>();
                let cur_pred = cp.predicted_ticks_total();
                let cur_snaps_25 = cp.snaps_over_25cm();
                let cur_rollbacks = cp.stats.corrections.saturating_add(cp.stats.resets);
                let cur_corr_m = if cur_rollbacks > states[idx].prev_rollbacks {
                    states[idx].prev_rollbacks = cur_rollbacks;
                    cp.stats.last_correction_m
                } else {
                    0.0
                };
                let cur_underruns = ni.counters.frames_extrapolated + ni.counters.frames_starved;
                let cur_extrap_ms = ni.counters.extrapolation_ms;
                let cur_resyncs = cp.stats.resyncs;
                let (dropped, duplicated, newest_in) = states[idx]
                    .peer_id
                    .map_or((0, 0, None), |p| server_input_counters(host.world(), p));
                let seat_lag = newest_in.map_or(0, |n| host_tick.saturating_sub(n));
                states[idx].seat_lag_sum += u64::from(seat_lag);
                states[idx].seat_lag_samples += 1;
                states[idx].seat_lag_max = states[idx].seat_lag_max.max(seat_lag);
                states[idx].sec_max_seat_lag = states[idx].sec_max_seat_lag.max(seat_lag);
                states[idx].sec_max_corr_m = states[idx].sec_max_corr_m.max(cur_corr_m);

                // Track post-stall health samples for Scenario 5.
                if let Some((stall_at_ms, stall_dur_ms)) = cfg.clients[idx].stall {
                    let resume_ms = stall_at_ms + stall_dur_ms;
                    if elapsed_ms >= resume_ms {
                        let proxy_starved = ni.counters.frames_starved;
                        let proxy_extrap = ni.counters.frames_extrapolated;
                        let healthy = cp.stats.last_correction_m <= PLAY_FEEL_SNAP_THRESHOLD_M
                            && (ni.clock.interp_tick().is_some());
                        states[idx].stall_samples.push((
                            elapsed_ms - resume_ms,
                            healthy,
                            cur_snaps_25,
                            cur_resyncs,
                            proxy_starved + proxy_extrap,
                        ));
                    }
                }

                if sec_bucket > states[idx].last_sec_bucket {
                    let bucket = PerSecondMetrics {
                        second: states[idx].last_sec_bucket,
                        predicted_ticks_delta: cur_pred.saturating_sub(states[idx].sec_prev_pred),
                        own_snaps_over_25cm: cur_snaps_25.saturating_sub(states[idx].sec_prev_snaps_25),
                        own_max_correction_m: states[idx].sec_max_corr_m,
                        remote_jitter_max_m: states[idx].sec_max_jitter_m,
                        interp_underruns_delta: cur_underruns.saturating_sub(states[idx].sec_prev_underruns),
                        interp_extrapolation_ms_delta: (cur_extrap_ms - states[idx].sec_prev_extrap_ms)
                            .max(0.0),
                        dropped_inputs_delta: dropped.saturating_sub(states[idx].sec_prev_dropped),
                        duplicated_inputs_delta: duplicated.saturating_sub(states[idx].sec_prev_dup),
                        host_remote_seat_lag_max: states[idx].sec_max_seat_lag,
                    };
                    states[idx].per_second.push(bucket);
                    states[idx].last_sec_bucket = sec_bucket;
                    states[idx].sec_prev_pred = cur_pred;
                    states[idx].sec_prev_snaps_25 = cur_snaps_25;
                    states[idx].sec_prev_underruns = cur_underruns;
                    states[idx].sec_prev_extrap_ms = cur_extrap_ms;
                    states[idx].sec_prev_dropped = dropped;
                    states[idx].sec_prev_dup = duplicated;
                    states[idx].sec_max_corr_m = 0.0;
                    states[idx].sec_max_jitter_m = 0.0;
                    states[idx].sec_max_seat_lag = 0;
                }
            }

            states[idx].next_frame_us = next_us + dt_us;
        }

        // Check connection & warmup milestones.
        if connected_at_us.is_none()
            && clients
                .iter()
                .all(|c| c.world().resource::<NetLink>().is_connected())
        {
            connected_at_us = Some(next_us);
        }
        if measure_start_us.is_none()
            && let Some(c_at) = connected_at_us
            && next_us >= c_at + cfg.warmup_ms * 1_000
        {
            measure_start_us = Some(next_us);
            for (idx, client) in clients.iter().enumerate() {
                let cp = client.world().resource::<ClientPrediction>();
                let ni = client.world().resource::<NetInterpolation>();
                let (dropped, duplicated, _) = states[idx]
                    .peer_id
                    .map_or((0, 0, None), |p| server_input_counters(host.world(), p));
                states[idx].base_predicted_ticks = cp.predicted_ticks_total();
                states[idx].base_snaps_over_25cm = cp.snaps_over_25cm();
                states[idx].base_reconcile_snaps = cp.stats.snaps;
                states[idx].base_corrections = cp.stats.corrections;
                states[idx].base_resets = cp.stats.resets;
                states[idx].base_resyncs = cp.stats.resyncs;
                states[idx].base_interp_underruns =
                    ni.counters.frames_extrapolated + ni.counters.frames_starved;
                states[idx].base_interp_extrap_ms = ni.counters.extrapolation_ms;
                states[idx].base_interp_resyncs = ni.clock.resyncs();
                states[idx].base_dropped_inputs = dropped;
                states[idx].base_duplicated_inputs = duplicated;
                states[idx].sec_prev_pred = states[idx].base_predicted_ticks;
                states[idx].sec_prev_snaps_25 = states[idx].base_snaps_over_25cm;
                states[idx].sec_prev_underruns = states[idx].base_interp_underruns;
                states[idx].sec_prev_extrap_ms = states[idx].base_interp_extrap_ms;
                states[idx].sec_prev_dropped = dropped;
                states[idx].sec_prev_dup = duplicated;
                states[idx].seen_impulses = client.world().resource::<LocalInputLog>().impulses.len();
                states[idx].pending_impulses.clear();
                states[idx].prev_own_pos = None;
                states[idx].prev_own_speed = None;
                states[idx].prev_own_tick = None;
                states[idx].prev_rollbacks = cp.stats.corrections.saturating_add(cp.stats.resets);
                states[idx].proxy_samples.clear();
            }
        }
    }

    assert!(
        connected_at_us.is_some(),
        "scenario `{}`: clients failed to connect to listen host",
        cfg.name
    );

    let mut client_reports = Vec::with_capacity(clients.len());
    for (idx, client) in clients.iter().enumerate() {
        let st = &mut states[idx];
        let status = prediction_status(client.world());
        let cp = client.world().resource::<ClientPrediction>();
        let ni = client.world().resource::<NetInterpolation>();
        let (dropped, duplicated, _) = st
            .peer_id
            .map_or((0, 0, None), |p| server_input_counters(host.world(), p));

        let lat_mean = if st.latencies.is_empty() {
            0.0
        } else {
            st.latencies.iter().map(|&v| v as f32).sum::<f32>() / st.latencies.len() as f32
        };
        let lat_max = st.latencies.iter().copied().max().unwrap_or(0);
        let jitter_p95 = percentile_f32(&mut st.jitter_samples_m, 95);
        let jitter_max = st.jitter_samples_m.iter().copied().fold(0.0_f32, f32::max);
        let seat_lag_mean = if st.seat_lag_samples == 0 {
            0.0
        } else {
            st.seat_lag_sum as f32 / st.seat_lag_samples as f32
        };

        // Compute stall recovery time: earliest t >= 0 after which snaps/resyncs/underruns stay flat
        // for at least 1000 ms (no rubber-band loop).
        let (stall_recovery_ms, post_snaps, post_resyncs, post_underruns) =
            if cfg.clients[idx].stall.is_some() && !st.stall_samples.is_empty() {
                let last = st.stall_samples[st.stall_samples.len() - 1];
                // Find the earliest index after which snaps_over_25cm, resyncs, and underruns
                // never increase again up to the end of the run (with at least 1000 ms remaining).
                let mut rec: Option<f64> = None;
                for &(t_ms, _healthy, s25, res, und) in &st.stall_samples {
                    let quiet_after = s25 == last.2 && res == last.3 && und == last.4;
                    if quiet_after && last.0.saturating_sub(t_ms) >= 1_000 {
                        rec = Some(t_ms as f64);
                        break;
                    }
                }
                // Also count post-recovery (t >= 1000 ms after stall resume) activity.
                let at_1s = st
                    .stall_samples
                    .iter()
                    .find(|s| s.0 >= 1_000)
                    .copied()
                    .unwrap_or(last);
                (
                    rec,
                    last.2.saturating_sub(at_1s.2),
                    last.3.saturating_sub(at_1s.3),
                    last.4.saturating_sub(at_1s.4),
                )
            } else {
                (None, 0, 0, 0)
            };

        client_reports.push(ClientReport {
            client_index: idx,
            peer_id: st.peer_id.map_or(0, |p| p.0),
            prediction_state: status.state.as_str().to_owned(),
            prediction_reason: status.reason,
            predicted_ticks_total: cp.predicted_ticks_total().saturating_sub(st.base_predicted_ticks),
            input_latency_ticks_mean: lat_mean,
            input_latency_ticks_max: lat_max,
            own_correction_snaps_over_25cm: cp.snaps_over_25cm().saturating_sub(st.base_snaps_over_25cm),
            own_correction_max_m: cp.own_correction_max_m(),
            own_rendered_jump_max_m: st.own_rendered_jump_max_m,
            own_reconcile_snaps: cp.stats.snaps.saturating_sub(st.base_reconcile_snaps),
            own_corrections: cp.stats.corrections.saturating_sub(st.base_corrections),
            own_resets: cp.stats.resets.saturating_sub(st.base_resets),
            own_resyncs: cp.stats.resyncs.saturating_sub(st.base_resyncs),
            spawn_placements: cp.spawn_placements(),
            remote_jitter_p95_m: jitter_p95,
            remote_jitter_max_m: jitter_max,
            interp_underruns: (ni.counters.frames_extrapolated + ni.counters.frames_starved)
                .saturating_sub(st.base_interp_underruns),
            interp_extrapolation_ms: (ni.counters.extrapolation_ms - st.base_interp_extrap_ms).max(0.0),
            interp_resyncs: ni.clock.resyncs().saturating_sub(st.base_interp_resyncs),
            host_remote_seat_lag_mean: seat_lag_mean,
            host_remote_seat_lag_max: st.seat_lag_max,
            dropped_inputs: dropped.saturating_sub(st.base_dropped_inputs),
            duplicated_inputs: duplicated.saturating_sub(st.base_duplicated_inputs),
            stall_recovery_ms,
            post_recovery_snaps_over_25cm: post_snaps,
            post_recovery_resyncs: post_resyncs,
            post_recovery_interp_underruns: post_underruns,
            per_second: st.per_second.clone(),
        });
    }

    let report = ScenarioReport {
        scenario: cfg.name.to_owned(),
        rtt_ms: cfg.rtt_ms,
        jitter_ms: cfg.jitter_ms,
        loss: cfg.loss,
        reorder: cfg.reorder,
        host_local_seat_lag_max: host.world().resource::<HostSeatLagTracker>().max_lag_ticks,
        clients: client_reports,
    };
    print_and_write_report(&report);
    report
}

fn target_report_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CARGO_TARGET_DIR") {
        PathBuf::from(dir).join("play_feel")
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/play_feel")
    }
}

fn print_and_write_report(report: &ScenarioReport) {
    eprintln!(
        "\n=== PLAY FEEL SCENARIO: {} (rtt={}ms jitter={}ms loss={:.1}% reorder={:.1}% host_seat_lag_max={}) ===",
        report.scenario,
        report.rtt_ms,
        report.jitter_ms,
        report.loss * 100.0,
        report.reorder * 100.0,
        report.host_local_seat_lag_max,
    );
    eprintln!(
        "{:<8} {:<21} {:>6} {:>7} {:>7} {:>8} {:>8} {:>8} {:>8} {:>7} {:>7} {:>6} {:>6} {:>9}",
        "client",
        "pred_state",
        "pred",
        "lat_m",
        "lat_x",
        "snap25",
        "corr_m",
        "jit95",
        "jitMax",
        "underr",
        "extMs",
        "drop",
        "dup",
        "recovMs"
    );
    for c in &report.clients {
        let rec = c
            .stall_recovery_ms
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.0}"));
        eprintln!(
            "{:<8} {:<21} {:>6} {:>7.2} {:>7} {:>8} {:>8.3} {:>8.4} {:>8.4} {:>7} {:>7.1} {:>6} {:>6} {:>9}",
            format!("c{}", c.client_index),
            c.prediction_state,
            c.predicted_ticks_total,
            c.input_latency_ticks_mean,
            c.input_latency_ticks_max,
            c.own_correction_snaps_over_25cm,
            c.own_correction_max_m,
            c.remote_jitter_p95_m,
            c.remote_jitter_max_m,
            c.interp_underruns,
            c.interp_extrapolation_ms,
            c.dropped_inputs,
            c.duplicated_inputs,
            rec,
        );
    }
    let dir = target_report_dir();
    if std::fs::create_dir_all(&dir).is_ok()
        && let Ok(json) = serde_json::to_string_pretty(report)
    {
        let final_path = dir.join(format!("{}.json", report.scenario));
        let tmp_path = dir.join(format!(".{}.{}.tmp", report.scenario, std::process::id()));
        if std::fs::write(&tmp_path, json).is_ok() {
            let _ = std::fs::rename(&tmp_path, &final_path);
        }
    }
}

// ---- tracing capture helper for log-once verification -------------------------------------------

#[derive(Clone, Default)]
struct LogCapture {
    lines: Arc<Mutex<Vec<String>>>,
}

impl LogCapture {
    fn snapshot(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

struct CaptureWriter(Arc<Mutex<Vec<String>>>);

impl std::io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let s = String::from_utf8_lossy(buf).to_string();
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(s);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ---- Part 0 tests: rules mismatch policy, non-silent logging, ECS + PredictionDriver ------------

#[test]
fn part0_rules_mismatch_keeps_prediction_on_by_default_and_logs_once() {
    let capture = LogCapture::default();
    let lines = capture.lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || CaptureWriter(lines.clone()))
        .finish();

    let local_hash: u64 = 0x1122_3344_5566_7788;
    let remote_hash: u64 = 0x99aa_bbcc_ddee_ff00;

    let report_on = tracing::subscriber::with_default(subscriber, || {
        run_scenario(&ScenarioConfig {
            name: "scenario_0_rules_mismatch_on",
            port: 19_100,
            rtt_ms: 110,
            jitter_ms: 10,
            loss: 0.01,
            reorder: 0.0,
            reorder_max_ms: 0,
            seed: 1001,
            warmup_ms: 2_500,
            measure_ms: 5_000,
            spawn_at_far_origin: false,
            clients: vec![
                ClientFrameProfile {
                    accel_scale: 1.03,
                    rules_hashes: Some((local_hash, remote_hash, true)),
                    predict_on_rules_mismatch: true,
                    ..ClientFrameProfile::default()
                },
                ClientFrameProfile::default(),
            ],
        })
    });

    let c0 = &report_on.clients[0];
    assert_eq!(c0.prediction_state, "active_rules_mismatch", "{c0:#?}");
    assert_eq!(
        c0.prediction_reason, "rules_hash_mismatch_predicting_local",
        "{c0:#?}"
    );
    assert!(
        c0.predicted_ticks_total >= 250,
        "prediction must stay active on a safe rules mismatch: {c0:#?}"
    );
    assert!(
        c0.input_latency_ticks_max <= 1,
        "own-entity input latency must stay <= 1 tick on safe rules mismatch: {c0:#?}"
    );
    assert_eq!(
        c0.own_correction_snaps_over_25cm, 0,
        "3% rules mismatch should reconcile smoothly with zero > 0.25 m snaps: {c0:#?}"
    );

    let logged = capture.snapshot().join("");
    let mismatch_lines: Vec<&str> = logged
        .lines()
        .filter(|l| l.contains("net.prediction_rules_mismatch"))
        .collect();
    assert!(
        mismatch_lines
            .iter()
            .any(|l| l.contains("0x1122334455667788") && l.contains("0x99aabbccddeeff00")),
        "mismatch warning must include both hashes in hex; got:\n{logged}"
    );
    // At most one log per state transition (waiting -> active), never spamming every tick.
    assert!(
        mismatch_lines.len() <= 2,
        "mismatch must log once per state transition, not every tick ({} lines):\n{logged}",
        mismatch_lines.len()
    );
}

#[test]
fn part0_rules_mismatch_opt_out_and_unsafe_disable_non_silently() {
    let capture = LogCapture::default();
    let lines = capture.lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || CaptureWriter(lines.clone()))
        .finish();

    let local_hash: u64 = 0xaaaa_0000_0000_0001;
    let remote_hash: u64 = 0xbbbb_0000_0000_0002;

    let report_off = tracing::subscriber::with_default(subscriber, || {
        run_scenario(&ScenarioConfig {
            name: "scenario_0_rules_mismatch_off",
            port: 19_101,
            rtt_ms: 110,
            jitter_ms: 10,
            loss: 0.01,
            reorder: 0.0,
            reorder_max_ms: 0,
            seed: 1002,
            warmup_ms: 2_500,
            measure_ms: 4_000,
            spawn_at_far_origin: false,
            clients: vec![
                ClientFrameProfile {
                    accel_scale: 1.03,
                    rules_hashes: Some((local_hash, remote_hash, true)),
                    predict_on_rules_mismatch: false,
                    ..ClientFrameProfile::default()
                },
                ClientFrameProfile {
                    accel_scale: 1.03,
                    rules_hashes: Some((local_hash, remote_hash, false)),
                    predict_on_rules_mismatch: true,
                    ..ClientFrameProfile::default()
                },
            ],
        })
    });

    // Client 0 opted out via session setting.
    let c0 = &report_off.clients[0];
    assert_eq!(c0.prediction_state, "disabled", "{c0:#?}");
    assert_eq!(c0.prediction_reason, "rules_hash_mismatch_disabled", "{c0:#?}");
    assert_eq!(c0.predicted_ticks_total, 0, "{c0:#?}");
    assert!(
        c0.input_latency_ticks_mean >= 4.0,
        "disabled prediction must show full-RTT input latency (~6-9 ticks at 110 ms RTT): {c0:#?}"
    );

    // Client 1 had an unsafe mismatch: disabled even with default predict_on_rules_mismatch = true.
    let c1 = &report_off.clients[1];
    assert_eq!(c1.prediction_state, "disabled", "{c1:#?}");
    assert_eq!(c1.prediction_reason, "rules_hash_mismatch_unsafe", "{c1:#?}");
    assert_eq!(c1.predicted_ticks_total, 0, "{c1:#?}");

    let logged = capture.snapshot().join("");
    let disabled_lines: Vec<&str> = logged
        .lines()
        .filter(|l| l.contains("net.prediction_disabled"))
        .collect();
    assert_eq!(
        disabled_lines.len(),
        2,
        "expected exactly one disable log per client (opt-out + unsafe):\n{logged}"
    );
    assert!(
        disabled_lines
            .iter()
            .all(|l| l.contains("0xaaaa000000000001") && l.contains("0xbbbb000000000002")),
        "disable logs must include both hashes:\n{logged}"
    );
}

#[test]
fn part0_ecs_status_resource_event_and_driver_parity() {
    // 1. ECS resource + event transitions.
    let mut app = build_app(NetMode::Client, 1, RuleTuning::default(), true);
    app.update();
    let st0 = app.world().resource::<PredictionStatus>().clone();
    assert_eq!(st0.state, PredictionRunState::WaitingForServerState);
    assert_eq!(st0.reason, "awaiting_server_state");

    report_rules_hashes(app.world_mut(), 0x1234, 0x5678, false);
    let st1 = app.world().resource::<PredictionStatus>().clone();
    assert_eq!(st1.state, PredictionRunState::Disabled);
    assert_eq!(st1.reason, "rules_hash_mismatch_unsafe");
    assert!(st1.rules_mismatch);
    assert_eq!(st1.local_rules_hash, Some(0x1234));
    assert_eq!(st1.remote_rules_hash, Some(0x5678));
    let evs = &app.world().resource::<PredictionEvents>().status_changed;
    assert!(
        evs.iter()
            .any(|e| e.to == PredictionRunState::Disabled && e.reason == "rules_hash_mismatch_unsafe"),
        "expected PredictionStatusChanged in PredictionEvents: {evs:?}"
    );
    let mut reader = app
        .world_mut()
        .resource_mut::<Messages<PredictionStatusChanged>>();
    assert!(
        reader.drain().any(|e| e.to == PredictionRunState::Disabled),
        "expected PredictionStatusChanged in Messages<PredictionStatusChanged>"
    );

    // 2. ECS-free PredictionDriver parity + clean spawn/teleport placement.
    #[derive(Clone, Default)]
    struct SimpleSim;
    impl PredictedSim for SimpleSim {
        type State = Vec3;
        type Input = f32;
        fn step(&mut self, state: &mut Vec3, _tick: u64, input: &f32, _first_run: bool) {
            state.x += *input;
        }
        fn matches(&self, a: &Vec3, b: &Vec3) -> bool {
            a.distance(*b) <= 0.01
        }
        fn error_m(&self, a: &Vec3, b: &Vec3) -> f32 {
            a.distance(*b)
        }
        fn pose(&self, state: &Vec3) -> (Vec3, Quat) {
            (*state, Quat::IDENTITY)
        }
    }

    let mut drv = PredictionDriver::new(SimpleSim, DriverSettings::default(), Vec3::ZERO);
    drv.start(10, &Vec3::ZERO);
    drv.set_rules_hashes(0x11, 0x22, true);
    assert_eq!(drv.status().state, PredictionRunState::ActiveRulesMismatch);
    drv.predict(&1.0);
    assert_eq!(drv.stats().predicted_ticks, 1);

    // Spawn placement / teleport at 1678 m must NOT count as a correction or snap.
    drv.on_server_teleport(11, &Vec3::new(SPAWN_ORIGIN_X, 0.0, 0.0));
    assert_eq!(drv.stats().corrections, 0);
    assert_eq!(drv.stats().snaps, 0);
    assert_eq!(drv.stats().max_error_m, 0.0);
    assert!((drv.state().x - SPAWN_ORIGIN_X).abs() < 1e-3);

    // Disabling via policy stops predicting non-silently and applies server states directly.
    drv.set_predict_on_rules_mismatch(false);
    assert_eq!(drv.status().state, PredictionRunState::Disabled);
    assert_eq!(drv.status().reason, "rules_hash_mismatch_disabled");
    drv.predict(&5.0);
    assert_eq!(
        drv.stats().predicted_ticks,
        1,
        "no new predicted ticks while disabled"
    );
    let rec = drv.on_server_state(12, &Vec3::new(1690.0, 0.0, 0.0));
    assert_eq!(rec, DriverReconcile::NotStarted);
    assert_eq!(drv.state().x, 1690.0);
}

#[test]
fn part0_far_origin_spawn_placement_not_counted_as_correction() {
    // Reproduces the field match's 1678 m spawn placement on an already-started client:
    // adopting a newly predicted entity placed at SPAWN_ORIGIN_X must be treated as a clean
    // spawn placement (like a teleport), never as a 1678 m misprediction correction or snap.
    let net = LoopbackNet::new();
    let host_addr = addr(19_102);
    let mut host = build_app(NetMode::ListenServer, 0, RuleTuning::default(), true);
    let host_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        label: "host-spawn".into(),
        ..LinkOptions::default()
    };
    host.world_mut()
        .resource_mut::<NetLink>()
        .host::<PlayFeelGame>(Box::new(net.bind(host_addr).expect("bind host")), &host_opts)
        .expect("host start");
    let mut client = build_app(NetMode::Client, 17, RuleTuning::default(), true);
    let copts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        name: "remote-client-spawn".into(),
        label: "client-spawn".into(),
        ..LinkOptions::default()
    };
    client
        .world_mut()
        .resource_mut::<NetLink>()
        .connect::<PlayFeelGame>(
            Box::new(net.bind(addr(0)).expect("bind client")),
            host_addr,
            &copts,
        )
        .expect("client connect");

    let mut client_peer = None;
    let mut late_vehicle: Option<Entity> = None;
    let mut now_us = 0u64;
    for step in 0..240u32 {
        host.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(TICK_US)));
        host.world_mut()
            .resource_mut::<NetLink>()
            .set_manual_time_us(now_us);
        host.update();
        for ev in host.world_mut().resource_mut::<NetLink>().take_events() {
            if let regia_net::link::LinkEvent::Joined { peer, .. } = ev {
                client_peer = Some(peer);
                // First vehicle starts the client's prediction clock at origin.
                spawn_vehicle(host.world_mut(), peer, Vec3::ZERO);
                // Second entity spawns as a non-predicted proxy at origin, then transitions to
                // predicted and moves to 1678 m (like spawning into a map vehicle).
                late_vehicle = Some(
                    host.world_mut()
                        .spawn((
                            Replicated {
                                transform: TransformReplication::Movement,
                                ..Replicated::default()
                            },
                            Transform::from_translation(Vec3::ZERO),
                            NetVelocity(Vec3::ZERO),
                            VehicleState::default(),
                            NetOwner(PeerId::SERVER),
                        ))
                        .id(),
                );
            }
        }
        if step == 90
            && let (Some(peer), Some(veh)) = (client_peer, late_vehicle)
            && let Ok(mut ent) = host.world_mut().get_entity_mut(veh)
        {
            ent.insert((
                Transform::from_translation(Vec3::new(SPAWN_ORIGIN_X, 0.0, 0.0)),
                NetPredicted,
                NetOwner(peer),
            ));
        }

        client.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(TICK_US)));
        client
            .world_mut()
            .resource_mut::<NetLink>()
            .set_manual_time_us(now_us);
        client.update();
        now_us += TICK_US;
    }

    let cp = client.world().resource::<ClientPrediction>();
    assert!(
        cp.spawn_placements() >= 1,
        "initial far-origin spawn/adoption must record spawn_placements: stats={:?}",
        cp.stats
    );
    assert_eq!(
        cp.snaps_over_25cm(),
        0,
        "1678 m spawn placement must not count as > 0.25 m snap: stats={:?}",
        cp.stats
    );
    assert!(
        cp.own_correction_max_m() <= 0.05,
        "1678 m spawn placement must not inflate own_correction_max_m ({}): stats={:?}",
        cp.own_correction_max_m(),
        cp.stats
    );
    assert_eq!(
        cp.stats.snaps, 0,
        "1678 m spawn placement must not count as a reconcile snap: stats={:?}",
        cp.stats
    );
}

// ---- Part A scenarios 1..=5 with shipped-shooter budgets ----------------------------------------

#[test]
fn scenario_1_lan_1ms() {
    let report = run_scenario(&ScenarioConfig {
        name: "scenario_1_lan_1ms",
        port: 19_111,
        rtt_ms: 1,
        jitter_ms: 0,
        loss: 0.0,
        reorder: 0.0,
        reorder_max_ms: 0,
        seed: 101,
        warmup_ms: 2_000,
        measure_ms: 6_000,
        spawn_at_far_origin: true,
        clients: vec![ClientFrameProfile::default(), ClientFrameProfile::default()],
    });

    assert_eq!(report.host_local_seat_lag_max, 0, "host local seat lag on LAN");
    for c in &report.clients {
        assert_eq!(c.prediction_state, "active", "{c:#?}");
        assert!(c.predicted_ticks_total >= 300, "{c:#?}");
        assert!(
            c.input_latency_ticks_max <= 1,
            "LAN input latency must be <= 1 tick: {c:#?}"
        );
        assert_eq!(
            c.own_correction_snaps_over_25cm, 0,
            "LAN must have zero snaps > 0.25 m (including 1678 m spawn): {c:#?}"
        );
        assert!(
            c.own_correction_max_m <= 0.02,
            "LAN max correction must be <= 0.02 m: {c:#?}"
        );
        assert!(
            c.remote_jitter_p95_m <= 0.015,
            "LAN remote jitter p95 must be <= 0.015 m: {c:#?}"
        );
        assert!(
            c.remote_jitter_max_m <= 0.05,
            "LAN remote jitter max must be <= 0.05 m: {c:#?}"
        );
        assert_eq!(
            c.interp_underruns, 0,
            "LAN must have zero interp underruns: {c:#?}"
        );
        assert_eq!(c.dropped_inputs, 0, "LAN must have zero dropped inputs: {c:#?}");
        assert_eq!(
            c.duplicated_inputs, 0,
            "LAN must have zero duplicated/late inputs: {c:#?}"
        );
    }
}

#[test]
fn scenario_2_wan_110ms_10ms_jitter_1pct_loss() {
    let report = run_scenario(&ScenarioConfig {
        name: "scenario_2_wan_110ms",
        port: 19_112,
        rtt_ms: 110,
        jitter_ms: 10,
        loss: 0.01,
        reorder: 0.0,
        reorder_max_ms: 0,
        seed: 202,
        warmup_ms: 3_000,
        measure_ms: 8_000,
        spawn_at_far_origin: true,
        clients: vec![ClientFrameProfile::default(), ClientFrameProfile::default()],
    });

    assert_eq!(report.host_local_seat_lag_max, 0);
    for c in &report.clients {
        assert_eq!(c.prediction_state, "active", "{c:#?}");
        assert!(c.predicted_ticks_total >= 400, "{c:#?}");
        assert!(
            c.input_latency_ticks_max <= 1,
            "scenario 2 own-input latency must be <= 1 tick beyond input_delay: {c:#?}"
        );
        assert_eq!(
            c.own_correction_snaps_over_25cm, 0,
            "scenario 2 must have zero snaps > 0.25 m with no misprediction cause: {c:#?}"
        );
        assert!(
            c.own_correction_max_m <= PLAY_FEEL_SNAP_THRESHOLD_M,
            "scenario 2 own correction max must be <= 0.25 m: {c:#?}"
        );
        assert!(
            c.remote_jitter_p95_m <= 0.025,
            "scenario 2 remote jitter p95 must be invisible at 60 Hz (<= 0.025 m): {c:#?}"
        );
        assert!(
            c.remote_jitter_max_m <= 0.10,
            "scenario 2 remote jitter max must be <= 0.10 m: {c:#?}"
        );
        assert_eq!(
            c.interp_underruns, 0,
            "scenario 2 must have zero interp underruns in steady play: {c:#?}"
        );
        assert_eq!(
            c.dropped_inputs, 0,
            "scenario 2 redundancy must absorb 1% loss with zero dropped inputs: {c:#?}"
        );
    }
}

#[test]
fn scenario_3_wan_110ms_20fps_uneven() {
    let report = run_scenario(&ScenarioConfig {
        name: "scenario_3_wan_110ms_20fps_uneven",
        port: 19_113,
        rtt_ms: 110,
        jitter_ms: 10,
        loss: 0.01,
        reorder: 0.0,
        reorder_max_ms: 0,
        seed: 303,
        warmup_ms: 3_500,
        measure_ms: 8_000,
        spawn_at_far_origin: false,
        clients: vec![
            // Client 0: uneven ~20 fps render loop (mean 50 ms, alternating 35/65/40/60/50 ms).
            ClientFrameProfile {
                frame_pattern_us: vec![35_000, 65_000, 40_000, 60_000, 50_000],
                ..ClientFrameProfile::default()
            },
            // Client 1: healthy 60 fps peer sharing the same listen host.
            ClientFrameProfile::default(),
        ],
    });

    assert_eq!(report.host_local_seat_lag_max, 0);
    let slow = &report.clients[0];
    let fast = &report.clients[1];

    // Healthy peer must stay at full Scenario 2 quality.
    assert_eq!(fast.own_correction_snaps_over_25cm, 0, "fast peer: {fast:#?}");
    assert_eq!(fast.interp_underruns, 0, "fast peer: {fast:#?}");
    assert_eq!(fast.dropped_inputs, 0, "fast peer: {fast:#?}");

    // Slow 20 fps uneven client budgets.
    assert_eq!(slow.prediction_state, "active", "{slow:#?}");
    assert!(
        slow.input_latency_ticks_max <= 4,
        "20 fps uneven client own-input latency must stay within one frame (<= 4 ticks): {slow:#?}"
    );
    assert_eq!(
        slow.own_correction_snaps_over_25cm, 0,
        "20 fps uneven client must have zero snaps > 0.25 m: {slow:#?}"
    );
    assert!(
        slow.remote_jitter_p95_m <= 0.06,
        "20 fps uneven client dt-normalized remote jitter p95 <= 0.06 m: {slow:#?}"
    );
    assert!(
        slow.interp_extrapolation_ms <= 50.0,
        "20 fps uneven client extrapolation time <= 50 ms: {slow:#?}"
    );
    assert!(
        slow.host_remote_seat_lag_max <= 15,
        "20 fps uneven client seat lag must not run away (<= 15 ticks): {slow:#?}"
    );
    assert!(
        slow.dropped_inputs <= 2,
        "20 fps uneven client dropped inputs <= 2: {slow:#?}"
    );
}

#[test]
fn scenario_4_wan_180ms_3pct_loss_1pct_reorder() {
    let report = run_scenario(&ScenarioConfig {
        name: "scenario_4_wan_180ms_loss_reorder",
        port: 19_114,
        rtt_ms: 180,
        jitter_ms: 15,
        loss: 0.03,
        reorder: 0.01,
        reorder_max_ms: 25,
        seed: 404,
        warmup_ms: 4_000,
        measure_ms: 8_000,
        spawn_at_far_origin: false,
        clients: vec![ClientFrameProfile::default(), ClientFrameProfile::default()],
    });

    assert_eq!(report.host_local_seat_lag_max, 0);
    for c in &report.clients {
        assert_eq!(c.prediction_state, "active", "{c:#?}");
        assert!(
            c.input_latency_ticks_max <= 1,
            "scenario 4 own-input latency <= 1 tick: {c:#?}"
        );
        assert_eq!(
            c.own_correction_snaps_over_25cm, 0,
            "scenario 4 zero snaps > 0.25 m: {c:#?}"
        );
        assert!(
            c.remote_jitter_p95_m <= 0.035,
            "scenario 4 remote jitter p95 <= 0.035 m: {c:#?}"
        );
        assert!(
            c.interp_extrapolation_ms <= 100.0,
            "scenario 4 extrapolation <= 100 ms over 8 s: {c:#?}"
        );
        assert_eq!(
            c.dropped_inputs, 0,
            "scenario 4 loss-aware redundancy must absorb 3% loss + 1% reorder: {c:#?}"
        );
    }
}

#[test]
fn scenario_5_stall_400ms_recovery() {
    let report = run_scenario(&ScenarioConfig {
        name: "scenario_5_stall_400ms_recovery",
        port: 19_115,
        rtt_ms: 110,
        jitter_ms: 10,
        loss: 0.01,
        reorder: 0.0,
        reorder_max_ms: 0,
        seed: 505,
        warmup_ms: 3_000,
        measure_ms: 9_000,
        spawn_at_far_origin: false,
        clients: vec![
            // Client 0 suffers a 400 ms blackout at t = 2.0 s into the measured window.
            ClientFrameProfile {
                stall: Some((2_000, 400)),
                ..ClientFrameProfile::default()
            },
            ClientFrameProfile::default(),
        ],
    });

    let stalled = &report.clients[0];
    assert_eq!(stalled.prediction_state, "active", "{stalled:#?}");
    assert!(
        stalled.stall_recovery_ms.is_some_and(|ms| ms <= 1_000.0),
        "scenario 5 must recover within 1000 ms with no rubber-band loop: {stalled:#?}"
    );
    assert_eq!(
        stalled.post_recovery_snaps_over_25cm, 0,
        "scenario 5 must have zero > 0.25 m snaps after 1 s recovery: {stalled:#?}"
    );
    assert_eq!(
        stalled.post_recovery_resyncs, 0,
        "scenario 5 must have zero resyncs after 1 s recovery (no rubber-band loop): {stalled:#?}"
    );
    assert_eq!(
        stalled.post_recovery_interp_underruns, 0,
        "scenario 5 must have zero interp underruns after 1 s recovery: {stalled:#?}"
    );
}
