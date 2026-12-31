// SPDX-License-Identifier: MPL-2.0
//! Drawn contact-lead integration tests (ADR-17379).
//!
//! Two rigid-hull vehicles ram each other across a networked server/client link at 0, 40, 80 and
//! 150 ms RTT. The server simulates both vehicles and replicates them at 20 Hz through
//! [`ExternalReplication`]; the client predicts ahead to cover round-trip latency and draws the
//! local vehicle from its predicted world while drawing remote vehicles through
//! [`ExternalInterpolator`].
//!
//! Proves:
//! - Without contact lead, drawn overlap exceeds 0.5 m (reproducing the play-test fault).
//! - With contact lead (`lead` + `sample_with` + `contact_approach_weight`), drawn overlap stays
//!   `<= 0.01 m` at ping 0, 40 and 80 ms and `<= 0.21 m` at ping 150 ms.
//! - Blending out after separation never exceeds the prediction correction step bound.
//! - Unflagged bystander entities produce bit-identical poses and view ticks.
//! - Lag-compensation ticks equal the exact drawn tick and hit the drawn pose via `HitHistory`.
//! - Simulation digests (server and predicted) are bit-identical with and without contact lead.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, VecDeque};

use glam::{Quat, Vec3};
use regia_detsim::history::{
    HitHistory, HitHistorySettings, HitPart, HitRay, HitSample, HitVolume, Quaternion,
    Transform as HitTransform, Vec3 as PVec3,
};
use regia_net::PeerId;
use regia_net::external_replication::{
    ContactLeadConfig, ExternalAck, ExternalConfig, ExternalInterpolator, ExternalPacket,
    ExternalReplication, ExternalSource, InterpolatorConfig, NetContactLeadStats, ViewTickLimits,
    bounded_view_time_with_lead, contact_approach_weight,
};
use regia_net::model::NetTick;
use regia_net::predict_driver::max_correction_step_for;
use regia_net::snapshot_delta::{FieldDef, FieldKind, FieldValue, SnapshotSchema};

const TICK_HZ: f64 = 60.0;
const STEP_S: f32 = 1.0 / 60.0;
const STEP_MS: f64 = 1000.0 / TICK_HZ;
const SEND_EVERY: u32 = 3; // 20 Hz replication on a 60 Hz sim

const LOCAL_ID: u32 = 1;
const REMOTE_ID: u32 = 2;
const BYSTANDER_ID: u32 = 3;

const POS: usize = 0;
const ROT: usize = 1;
const HEADING: usize = 2;

/// Vehicle half-extents on the XZ plane (5 m wide, 8 m long, 2.2 m tall).
const HALF_X: f32 = 2.5;
const HALF_Z: f32 = 4.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct DriveInput {
    throttle: f32,
    steer: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct BodyState {
    pos: Vec3,
    vel: Vec3,
    yaw: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SimWorld {
    local: BodyState,
    remote: BodyState,
    bystander: BodyState,
}

impl SimWorld {
    fn digest_into(&self, hash: &mut u64) {
        let mut mix = |v: f32| {
            *hash ^= u64::from(v.to_bits());
            *hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        };
        for b in [self.local, self.remote, self.bystander] {
            mix(b.pos.x);
            mix(b.pos.y);
            mix(b.pos.z);
            mix(b.vel.x);
            mix(b.vel.y);
            mix(b.vel.z);
            mix(b.yaw);
        }
    }
}

fn basis_xz(yaw: f32) -> ((f32, f32), (f32, f32)) {
    let (s, c) = yaw.sin_cos();
    let right = (c, -s);
    let front = (s, c);
    (right, front)
}

/// Exact 2D OBB-vs-OBB separating-axis penetration depth and unit normal (from `a` to `b`).
/// Returns `None` when separated.
fn obb_overlap_mtv(a: (Vec3, f32), b: (Vec3, f32)) -> Option<(f32, (f32, f32))> {
    let (ra, fa) = basis_xz(a.1);
    let (rb, fb) = basis_xz(b.1);
    let dx = b.0.x - a.0.x;
    let dz = b.0.z - a.0.z;
    let axes = [ra, fa, rb, fb];
    let mut min_pen = f32::INFINITY;
    let mut best_axis = (0.0f32, 1.0f32);
    for (ux, uz) in axes {
        let proj_a = HALF_X * (ux * ra.0 + uz * ra.1).abs() + HALF_Z * (ux * fa.0 + uz * fa.1).abs();
        let proj_b = HALF_X * (ux * rb.0 + uz * rb.1).abs() + HALF_Z * (ux * fb.0 + uz * fb.1).abs();
        let center_dot = dx * ux + dz * uz;
        let pen = proj_a + proj_b - center_dot.abs();
        if pen <= 0.0 {
            return None;
        }
        if pen < min_pen {
            min_pen = pen;
            let sign = if center_dot < 0.0 { -1.0 } else { 1.0 };
            best_axis = (ux * sign, uz * sign);
        }
    }
    Some((min_pen, best_axis))
}

fn obb_overlap(a: (Vec3, f32), b: (Vec3, f32)) -> f32 {
    obb_overlap_mtv(a, b).map_or(0.0, |(pen, _)| pen)
}

/// Conservative surface separation (0 when overlapping) and closing speed between two bodies.
fn obb_separation_and_closing(a: BodyState, b: BodyState) -> (f32, f32) {
    let (ra, fa) = basis_xz(a.yaw);
    let (rb, fb) = basis_xz(b.yaw);
    let dx = b.pos.x - a.pos.x;
    let dz = b.pos.z - a.pos.z;
    let mut max_gap = 0.0_f32;
    for (ux, uz) in [ra, fa, rb, fb] {
        let proj_a = HALF_X * (ux * ra.0 + uz * ra.1).abs() + HALF_Z * (ux * fa.0 + uz * fa.1).abs();
        let proj_b = HALF_X * (ux * rb.0 + uz * rb.1).abs() + HALF_Z * (ux * fb.0 + uz * fb.1).abs();
        let gap = (dx * ux + dz * uz).abs() - (proj_a + proj_b);
        if gap > max_gap {
            max_gap = gap;
        }
    }
    let dist = dx.hypot(dz);
    let closing = if dist > 1e-4 {
        let nx = dx / dist;
        let nz = dz / dist;
        (a.vel.x - b.vel.x) * nx + (a.vel.z - b.vel.z) * nz
    } else {
        0.0
    };
    (max_gap, closing)
}

fn advance_body(b: &mut BodyState, input: DriveInput) {
    const ACCEL: f32 = 22.0;
    const MAX_SPEED: f32 = 24.0;
    const DRAG: f32 = ACCEL / MAX_SPEED;
    const YAW_RATE: f32 = 1.3;

    b.yaw = regia_net::orient::wrap_angle(b.yaw + input.steer * YAW_RATE * STEP_S);
    let (_, (fx, fz)) = basis_xz(b.yaw);
    let ax = fx * (input.throttle * ACCEL) - b.vel.x * DRAG;
    let az = fz * (input.throttle * ACCEL) - b.vel.z * DRAG;
    b.vel.x += ax * STEP_S;
    b.vel.z += az * STEP_S;
    b.pos.x += b.vel.x * STEP_S;
    b.pos.z += b.vel.z * STEP_S;
}

/// Steps both vehicles and pushes touching hulls apart. Returns whether they touched this step: the
/// solver leaves no residual overlap, so contact has to be read here and not from the stepped poses.
fn step_sim(w: &mut SimWorld, local_in: DriveInput, remote_in: DriveInput) -> bool {
    advance_body(&mut w.local, local_in);
    advance_body(&mut w.remote, remote_in);
    advance_body(
        &mut w.bystander,
        DriveInput {
            throttle: 0.5,
            steer: 0.0,
        },
    );
    let mut touched = false;
    for _ in 0..2 {
        if let Some((pen, (nx, nz))) =
            obb_overlap_mtv((w.local.pos, w.local.yaw), (w.remote.pos, w.remote.yaw))
        {
            touched = true;
            let half = pen * 0.5;
            w.local.pos.x -= nx * half;
            w.local.pos.z -= nz * half;
            w.remote.pos.x += nx * half;
            w.remote.pos.z += nz * half;

            let rvx = w.remote.vel.x - w.local.vel.x;
            let rvz = w.remote.vel.z - w.local.vel.z;
            let vn = rvx * nx + rvz * nz;
            if vn < 0.0 {
                let restitution = 0.15;
                let impulse = -(1.0 + restitution) * vn * 0.5;
                w.local.vel.x -= nx * impulse;
                w.local.vel.z -= nz * impulse;
                w.remote.vel.x += nx * impulse;
                w.remote.vel.z += nz * impulse;
            }
        }
    }
    touched
}

fn schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-1024.0),
                max: Vec3::splat(1024.0),
                bits: 20,
            },
        ),
        FieldDef::new("rot", FieldKind::QuatSmallestThree { bits: 14 }),
        FieldDef::new(
            "heading",
            FieldKind::Float {
                min: -std::f32::consts::PI,
                max: std::f32::consts::PI,
                bits: 16,
            },
        ),
    ])
    .expect("schema")
}

fn body_fields(b: BodyState) -> Vec<FieldValue> {
    vec![
        FieldValue::Vec3(b.pos),
        FieldValue::Quat(Quat::from_rotation_y(b.yaw)),
        FieldValue::F32(regia_net::orient::wrap_angle(b.yaw)),
    ]
}

fn fields_bit_eq(a: &[FieldValue], b: &[FieldValue]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).all(|(x, y)| match (x, y) {
        (FieldValue::F32(u), FieldValue::F32(v)) => u.to_bits() == v.to_bits(),
        (FieldValue::Vec3(u), FieldValue::Vec3(v)) => {
            u.x.to_bits() == v.x.to_bits() && u.y.to_bits() == v.y.to_bits() && u.z.to_bits() == v.z.to_bits()
        }
        (FieldValue::Quat(u), FieldValue::Quat(v)) => {
            u.x.to_bits() == v.x.to_bits()
                && u.y.to_bits() == v.y.to_bits()
                && u.z.to_bits() == v.z.to_bits()
                && u.w.to_bits() == v.w.to_bits()
        }
        (u, v) => u == v,
    })
}

struct SimSource<'a>(&'a SimWorld);

impl ExternalSource<u32> for SimSource<'_> {
    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let body = match key {
            LOCAL_ID => self.0.local,
            REMOTE_ID => self.0.remote,
            BYSTANDER_ID => self.0.bystander,
            _ => return,
        };
        out.extend(body_fields(body));
    }
}

#[derive(Clone, Copy, Debug)]
enum RemoteBehavior {
    Parked,
    HeadOn,
    TurningAgent,
}

#[derive(Clone, Copy, Debug)]
struct RamScenario {
    name: &'static str,
    remote_turn_deg: f32,
    remote_side_offset_m: f32,
    local_throttle: f32,
    remote_behavior: RemoteBehavior,
}

const SCENARIOS: &[RamScenario] = &[
    RamScenario {
        name: "parked_behind",
        remote_turn_deg: 0.0,
        remote_side_offset_m: 0.0,
        local_throttle: 1.0,
        remote_behavior: RemoteBehavior::Parked,
    },
    RamScenario {
        name: "parked_side_on",
        remote_turn_deg: 90.0,
        remote_side_offset_m: 0.0,
        local_throttle: 1.0,
        remote_behavior: RemoteBehavior::Parked,
    },
    RamScenario {
        name: "parked_glancing",
        remote_turn_deg: 0.0,
        remote_side_offset_m: 3.2,
        local_throttle: 1.0,
        remote_behavior: RemoteBehavior::Parked,
    },
    RamScenario {
        name: "head_on",
        remote_turn_deg: 180.0,
        remote_side_offset_m: 0.0,
        local_throttle: 1.0,
        remote_behavior: RemoteBehavior::HeadOn,
    },
    RamScenario {
        name: "remote_rams_local",
        remote_turn_deg: 180.0,
        remote_side_offset_m: 0.0,
        local_throttle: 0.0,
        remote_behavior: RemoteBehavior::HeadOn,
    },
    RamScenario {
        name: "turning_agent",
        remote_turn_deg: 180.0,
        remote_side_offset_m: 0.0,
        local_throttle: 1.0,
        remote_behavior: RemoteBehavior::TurningAgent,
    },
];

fn remote_input_at(behavior: RemoteBehavior, tick: u32) -> DriveInput {
    // At tick 260 both vehicles back away so every scenario separates cleanly and completes
    // blend-out before the run ends.
    if tick >= 260 {
        return match behavior {
            RemoteBehavior::Parked => DriveInput::default(),
            RemoteBehavior::HeadOn | RemoteBehavior::TurningAgent => DriveInput {
                throttle: -0.5,
                steer: 0.0,
            },
        };
    }
    match behavior {
        RemoteBehavior::Parked => DriveInput::default(),
        RemoteBehavior::HeadOn => DriveInput {
            throttle: 1.0,
            steer: 0.0,
        },
        RemoteBehavior::TurningAgent => {
            let phase = (tick / 35) % 4;
            let steer = match phase {
                0 => 0.15,
                1 => -0.15,
                2 => -0.10,
                _ => 0.10,
            };
            DriveInput {
                throttle: 0.85,
                steer,
            }
        }
    }
}

fn local_input_at(scenario: RamScenario, world: &SimWorld, tick: u32) -> DriveInput {
    if tick < 60 {
        return DriveInput::default();
    }
    // Reverse at tick 260 so the vehicles separate cleanly and complete blend-out before tick 480.
    if tick >= 260 {
        return DriveInput {
            throttle: -1.0,
            steer: 0.0,
        };
    }
    let steer = if matches!(scenario.remote_behavior, RemoteBehavior::TurningAgent) {
        let (right, front) = basis_xz(world.local.yaw);
        let dx = world.remote.pos.x - world.local.pos.x;
        let dz = world.remote.pos.z - world.local.pos.z;
        let local_r = dx * right.0 + dz * right.1;
        let local_f = dx * front.0 + dz * front.1;
        (local_r.atan2(local_f) * 1.5).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    DriveInput {
        throttle: scenario.local_throttle,
        steer,
    }
}

#[derive(Debug, Default)]
struct RamResult {
    met: bool,
    server_overlap: f32,
    predicted_overlap: f32,
    baseline_drawn_overlap: f32,
    led_drawn_overlap: f32,
    max_blend_out_pop_m: f32,
    final_lead_weight: f32,
    final_active_entities: u32,
    sim_digest: u64,
    lagcomp_tick_err: f64,
    contact_shots: u32,
    contact_hits_drawn_tick: u32,
    contact_hits_stale_tick: u32,
}

fn hit_pose(pos: Vec3, yaw: f32) -> HitTransform {
    let q = Quat::from_rotation_y(yaw).normalize();
    HitTransform::new(
        PVec3::new(pos.x, pos.y, pos.z),
        Quaternion::new(PVec3::new(q.x, q.y, q.z), q.w),
    )
}

fn hull_parts() -> [HitPart; 1] {
    [HitPart::new(
        HitVolume::Box {
            half_extents: PVec3::new(HALF_X, 1.1, HALF_Z),
        },
        1,
    )]
}

fn run_ram(rtt_ms: u64, scenario: RamScenario, enable_contact_lead: bool) -> RamResult {
    let initial = SimWorld {
        local: BodyState {
            pos: Vec3::new(0.0, 0.0, -35.0),
            vel: Vec3::ZERO,
            yaw: 0.0,
        },
        remote: BodyState {
            pos: Vec3::new(scenario.remote_side_offset_m, 0.0, 10.0),
            vel: Vec3::ZERO,
            yaw: scenario.remote_turn_deg.to_radians(),
        },
        bystander: BodyState {
            pos: Vec3::new(120.0, 0.0, -20.0),
            vel: Vec3::ZERO,
            yaw: 0.0,
        },
    };
    let mut server_world = initial;
    let mut rep = ExternalReplication::<u32>::new(
        schema(),
        ExternalConfig {
            tick_hz: TICK_HZ,
            send_every_ticks: SEND_EVERY,
            ..ExternalConfig::default()
        },
    )
    .expect("replication");
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("viewpoint");
    for (id, body) in [
        (LOCAL_ID, initial.local),
        (REMOTE_ID, initial.remote),
        (BYSTANDER_ID, initial.bystander),
    ] {
        rep.upsert(id, body.pos, 0).expect("upsert");
    }

    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    interp.set_angle_fields(&[HEADING]).expect("angle");
    // Untouched control interpolator fed the exact same packets to verify bystander bit-identity.
    let mut ctrl_interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    ctrl_interp.set_angle_fields(&[HEADING]).expect("angle");

    let mut history = HitHistory::new(HitHistorySettings {
        capacity_ticks: 128,
        ..HitHistorySettings::default()
    })
    .expect("history");
    let parts = hull_parts();

    let one_way_ms = rtt_ms as f64 * 0.5;
    // Client runs `one_way + 2` ticks ahead of the server so its input commands arrive on time
    // for server execution; together with the interpolation buffer (`delay_ticks = 4`) behind
    // `srv_tick - one_way`, the local-vs-remote tick gap spans ~6..=16 ticks across 0..=150 ms RTT.
    let own_lead_ticks = ((one_way_ms / STEP_MS).ceil() as u32) + 2;

    let mut to_client_pkt: VecDeque<(f64, Vec<u8>)> = VecDeque::new();
    let mut to_client_auth: VecDeque<(f64, u32, SimWorld, DriveInput)> = VecDeque::new();
    let mut to_server_ack: VecDeque<(f64, ExternalAck)> = VecDeque::new();
    let mut to_server_in: BTreeMap<u32, DriveInput> = BTreeMap::new();
    // Shots ride on client command `own_tick` and are evaluated when the server executes that tick.
    let mut pending_shots: BTreeMap<u32, (Vec3, Vec3, f64, f64)> = BTreeMap::new();
    let mut client_inputs: BTreeMap<u32, DriveInput> = BTreeMap::new();
    let mut last_auth_tick = 0u32;
    let mut last_auth_world = initial;
    let mut last_remote_in = DriveInput::default();
    let mut packets: Vec<ExternalPacket> = Vec::new();
    let mut fields = Vec::new();
    let mut ctrl_fields = Vec::new();
    let mut bys_fields = Vec::new();
    let mut bys_ctrl_fields = Vec::new();
    let mut res = RamResult {
        sim_digest: 0xcbf2_9ce4_8422_2325,
        ..RamResult::default()
    };

    for srv_tick in 0..480u32 {
        let now_ms = f64::from(srv_tick) * STEP_MS;

        // 1. Client samples local input for `own_tick` ahead of server.
        let own_tick = srv_tick + own_lead_ticks;
        let pred_now = {
            let mut w = last_auth_world;
            for t in (last_auth_tick + 1)..=own_tick {
                let li = client_inputs.get(&t).copied().unwrap_or_default();
                step_sim(&mut w, li, last_remote_in);
            }
            w
        };
        let li = local_input_at(scenario, &pred_now, own_tick);
        client_inputs.insert(own_tick, li);
        to_server_in.insert(own_tick, li);

        // 2. Server steps authoritative world at `srv_tick` and records HitHistory.
        let srv_li = to_server_in.remove(&srv_tick).unwrap_or_default();
        let srv_ri = remote_input_at(scenario.remote_behavior, srv_tick);
        res.met |= step_sim(&mut server_world, srv_li, srv_ri);
        server_world.digest_into(&mut res.sim_digest);
        history
            .record(
                u64::from(srv_tick),
                &[HitSample {
                    id: u64::from(REMOTE_ID),
                    pose: hit_pose(server_world.remote.pos, server_world.remote.yaw),
                    parts: &parts,
                }],
            )
            .expect("record");

        // Evaluate any shot riding on command `srv_tick` against HitHistory.
        let limits = ViewTickLimits::default();
        if let Some((origin, dir, drawn_tick, playback_tick)) = pending_shots.remove(&srv_tick) {
            let ray = HitRay::new(
                PVec3::new(origin.x, origin.y, origin.z),
                PVec3::new(dir.x, dir.y, dir.z),
                200.0,
            )
            .expect("ray");
            let drawn_time =
                bounded_view_time_with_lead(drawn_tick, playback_tick, u64::from(srv_tick), limits, 24.0);
            let stale_time =
                bounded_view_time_with_lead(playback_tick, playback_tick, u64::from(srv_tick), limits, 0.0);
            res.contact_shots += 1;
            if history
                .raycast_targets(ray, &[(u64::from(REMOTE_ID), drawn_time)])
                .ok()
                .flatten()
                .is_some()
            {
                res.contact_hits_drawn_tick += 1;
            }
            if history
                .raycast_targets(ray, &[(u64::from(REMOTE_ID), stale_time)])
                .ok()
                .flatten()
                .is_some()
            {
                res.contact_hits_stale_tick += 1;
            }
        }

        let srv_ov = obb_overlap(
            (server_world.local.pos, server_world.local.yaw),
            (server_world.remote.pos, server_world.remote.yaw),
        );
        res.server_overlap = res.server_overlap.max(srv_ov);

        while to_server_ack.front().is_some_and(|(at, _)| *at <= now_ms) {
            if let Some((_, ack)) = to_server_ack.pop_front() {
                let _ = rep.ack(peer, ack);
            }
        }
        rep.upsert(LOCAL_ID, server_world.local.pos, 0).expect("upsert");
        rep.upsert(REMOTE_ID, server_world.remote.pos, 0).expect("upsert");
        rep.upsert(BYSTANDER_ID, server_world.bystander.pos, 0)
            .expect("upsert");
        packets.clear();
        rep.send_tick(NetTick(srv_tick), &SimSource(&server_world), &mut packets)
            .expect("send");
        for p in packets.drain(..) {
            to_client_pkt.push_back((now_ms + one_way_ms, p.bytes));
        }
        if srv_tick.is_multiple_of(SEND_EVERY) {
            to_client_auth.push_back((now_ms + one_way_ms, srv_tick, server_world, srv_ri));
        }

        // 3. Client receives packets and authoritative snapshots.
        let mut received_any = false;
        while to_client_pkt.front().is_some_and(|(at, _)| *at <= now_ms) {
            if let Some((_, bytes)) = to_client_pkt.pop_front() {
                interp.receive(&bytes).expect("receive");
                ctrl_interp.receive(&bytes).expect("ctrl receive");
                received_any = true;
            }
        }
        if received_any && let Some(ack) = interp.ack() {
            to_server_ack.push_back((now_ms + one_way_ms, ack));
        }
        while to_client_auth.front().is_some_and(|(at, _, _, _)| *at <= now_ms) {
            if let Some((_, t, w, ri)) = to_client_auth.pop_front() {
                last_auth_tick = t;
                last_auth_world = w;
                last_remote_in = ri;
            }
        }

        // 4. Client advances interpolation and predicts `own_tick`.
        interp.advance(1.0);
        ctrl_interp.advance(1.0);
        let mut pred_world = last_auth_world;
        for t in (last_auth_tick + 1)..=own_tick {
            let li = client_inputs.get(&t).copied().unwrap_or_default();
            step_sim(&mut pred_world, li, last_remote_in);
        }
        pred_world.digest_into(&mut res.sim_digest);
        let pred_ov = obb_overlap(
            (pred_world.local.pos, pred_world.local.yaw),
            (pred_world.remote.pos, pred_world.remote.yaw),
        );
        res.predicted_overlap = res.predicted_overlap.max(pred_ov);

        // Baseline (unled) drawn overlap from untouched control interpolator.
        let ctrl_view_tick = ctrl_interp.sample_view(REMOTE_ID, &mut ctrl_fields);
        if ctrl_view_tick.is_some() {
            let (FieldValue::Vec3(rpos), FieldValue::F32(ryaw)) = (ctrl_fields[POS], ctrl_fields[HEADING])
            else {
                panic!("unexpected fields");
            };
            let base_ov = obb_overlap((pred_world.local.pos, pred_world.local.yaw), (rpos, ryaw));
            res.baseline_drawn_overlap = res.baseline_drawn_overlap.max(base_ov);
        }

        // Contact-lead drawn pose for REMOTE_ID.
        let own_tick_f = f64::from(own_tick);
        let playback = interp.playback_tick().unwrap_or(own_tick_f);
        if enable_contact_lead {
            let (sep_m, closing_mps) = obb_separation_and_closing(pred_world.local, pred_world.remote);
            let tick_gap = (own_tick_f - playback).max(0.0);
            let lag_m = interp
                .lag_offset_m(REMOTE_ID, &body_fields(pred_world.remote))
                .unwrap_or(0.0);
            let w = contact_approach_weight(sep_m, closing_mps, lag_m, tick_gap, TICK_HZ);
            interp.lead(REMOTE_ID, w);
        }

        let pred_remote_fields = body_fields(pred_world.remote);
        if let Some(drawn_tick) = interp.sample_with(REMOTE_ID, own_tick_f, &pred_remote_fields, &mut fields)
        {
            let w_eff = interp.lead_weight(REMOTE_ID);
            if let Some(base_t) = ctrl_view_tick {
                let expected_t = if w_eff <= 0.0 {
                    base_t
                } else if w_eff >= 1.0 {
                    own_tick_f
                } else {
                    base_t + (own_tick_f - base_t) * f64::from(w_eff)
                };
                res.lagcomp_tick_err = res.lagcomp_tick_err.max((drawn_tick - expected_t).abs());
            }
            assert_eq!(
                interp.drawn_tick(REMOTE_ID),
                Some(drawn_tick),
                "drawn_tick() must match sample_with() return value"
            );

            let (FieldValue::Vec3(rpos), FieldValue::F32(ryaw)) = (fields[POS], fields[HEADING]) else {
                panic!("unexpected fields");
            };
            let drawn_ov = obb_overlap((pred_world.local.pos, pred_world.local.yaw), (rpos, ryaw));
            res.led_drawn_overlap = res.led_drawn_overlap.max(drawn_ov);

            // Fire a shot from off to the side at the drawn center while in full contact on
            // non-turning scenarios so the server's HitHistory confirms drawn_tick == true pose.
            if enable_contact_lead
                && w_eff >= 0.999
                && !matches!(scenario.remote_behavior, RemoteBehavior::TurningAgent)
                && srv_tick >= 120
                && own_tick < 255
                && srv_tick.is_multiple_of(5)
            {
                let shooter_pos = Vec3::new(rpos.x + 25.0, 0.0, rpos.z);
                let aim_dir = (rpos - shooter_pos).normalize();
                pending_shots.insert(own_tick, (shooter_pos, aim_dir, drawn_tick, playback));
            }
        }

        // Unflagged bystander MUST be bit-identical to the untouched control interpolator.
        let pred_bys_fields = body_fields(pred_world.bystander);
        let bys_t = interp.sample_with(BYSTANDER_ID, own_tick_f, &pred_bys_fields, &mut bys_fields);
        let ctrl_bys_t = ctrl_interp.sample_view(BYSTANDER_ID, &mut bys_ctrl_fields);
        assert_eq!(
            bys_t.map(f64::to_bits),
            ctrl_bys_t.map(f64::to_bits),
            "unled bystander view tick drifted at srv_tick={srv_tick}"
        );
        assert!(
            fields_bit_eq(&bys_fields, &bys_ctrl_fields),
            "unled bystander fields differed at srv_tick={srv_tick}"
        );
    }

    let stats = interp.contact_lead_stats();
    res.max_blend_out_pop_m = stats.max_blend_out_step_m;
    res.final_lead_weight = interp.lead_weight(REMOTE_ID);
    res.final_active_entities = stats.active_entities;
    res
}

#[test]
fn ram_drawn_overlap_meets_budget_across_rtts() {
    let cap_m = max_correction_step_for(ContactLeadConfig::default().max_correction_speed_mps, STEP_MS)
        .expect("correction cap");

    for (rtt_ms, limit_m) in [(0u64, 0.01f32), (40, 0.01), (80, 0.01), (150, 0.21)] {
        let mut worst_baseline = 0.0_f32;
        for &scenario in SCENARIOS {
            let without = run_ram(rtt_ms, scenario, false);
            let with = run_ram(rtt_ms, scenario, true);
            worst_baseline = worst_baseline.max(with.baseline_drawn_overlap);
            eprintln!(
                "rtt={rtt_ms}ms scenario={}: met={} server={:.4}m pred={:.4}m base_drawn={:.4}m led_drawn={:.4}m pop={:.4}m tick_err={:.2e} hits={}/{} (stale={}/{})",
                scenario.name,
                with.met,
                with.server_overlap,
                with.predicted_overlap,
                with.baseline_drawn_overlap,
                with.led_drawn_overlap,
                with.max_blend_out_pop_m,
                with.lagcomp_tick_err,
                with.contact_hits_drawn_tick,
                with.contact_shots,
                with.contact_hits_stale_tick,
                with.contact_shots,
            );
            assert!(with.met, "rtt={rtt_ms}ms {}: hulls never met", scenario.name);
            assert!(
                with.server_overlap <= 0.01,
                "rtt={rtt_ms}ms {}: server overlap {:.4} m > 0.01 m",
                scenario.name,
                with.server_overlap
            );
            assert!(
                with.led_drawn_overlap <= limit_m,
                "rtt={rtt_ms}ms {}: drawn overlap {:.4} m > {limit_m:.2} m",
                scenario.name,
                with.led_drawn_overlap
            );
            assert!(
                with.max_blend_out_pop_m <= cap_m + 1e-4,
                "rtt={rtt_ms}ms {}: blend-out pop {:.4} m exceeded correction bound {:.4} m",
                scenario.name,
                with.max_blend_out_pop_m,
                cap_m
            );
            assert_eq!(
                with.final_lead_weight, 0.0,
                "rtt={rtt_ms}ms {}: contact lead did not finish blending out",
                scenario.name
            );
            assert_eq!(
                with.final_active_entities, 0,
                "rtt={rtt_ms}ms {}: finished contact lead left an active entry",
                scenario.name
            );
            assert!(
                with.lagcomp_tick_err < 1e-9,
                "rtt={rtt_ms}ms {}: lagcomp tick error {:.3e}",
                scenario.name,
                with.lagcomp_tick_err
            );
            assert_eq!(
                without.sim_digest, with.sim_digest,
                "rtt={rtt_ms}ms {}: drawing must not alter simulation digests",
                scenario.name
            );
            if with.contact_shots > 0 {
                assert_eq!(
                    with.contact_hits_drawn_tick, with.contact_shots,
                    "rtt={rtt_ms}ms {}: shots using drawn_tick must hit the drawn target ({}/{})",
                    scenario.name, with.contact_hits_drawn_tick, with.contact_shots
                );
            }
        }
        // Confirm the scenario itself reproduces the severe clipping without contact lead.
        assert!(
            worst_baseline > 0.5,
            "rtt={rtt_ms}ms: baseline drawn overlap {worst_baseline:.3} m too small to exercise fault"
        );
    }
}

#[test]
fn blend_in_slew_empty_pose_blend_out_and_publish_stats() {
    let mut rep = ExternalReplication::<u32>::new(
        schema(),
        ExternalConfig {
            tick_hz: TICK_HZ,
            send_every_ticks: SEND_EVERY,
            ..ExternalConfig::default()
        },
    )
    .expect("rep");
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");

    let mut world = SimWorld {
        local: BodyState {
            pos: Vec3::ZERO,
            vel: Vec3::ZERO,
            yaw: 0.0,
        },
        remote: BodyState {
            pos: Vec3::new(0.0, 0.0, 10.0),
            vel: Vec3::new(0.0, 0.0, 12.0),
            yaw: 0.0,
        },
        bystander: BodyState {
            pos: Vec3::new(50.0, 0.0, 0.0),
            vel: Vec3::ZERO,
            yaw: 0.0,
        },
    };
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    interp.set_angle_fields(&[HEADING]).expect("angle");
    interp
        .set_contact_lead_config(ContactLeadConfig {
            blend_in_ticks: 4.0,
            ..ContactLeadConfig::default()
        })
        .expect("cfg");
    assert_eq!(interp.position_field(), Some(POS));
    assert!(interp.set_position_field(Some(ROT)).is_err());

    let mut packets = Vec::new();
    for t in 0..30u32 {
        world.remote.pos.z = 10.0 + f32::from(t as u16) * 0.2;
        rep.upsert(REMOTE_ID, world.remote.pos, 0).expect("upsert");
        packets.clear();
        rep.send_tick(NetTick(t), &SimSource(&world), &mut packets)
            .expect("send");
        for p in packets.drain(..) {
            interp.receive(&p.bytes).expect("rx");
        }
        if let Some(ack) = interp.ack() {
            let _ = rep.ack(peer, ack);
        }
        interp.advance(1.0);
    }

    // Binary step 0 -> 1 slews smoothly across 4 ticks when blend_in_ticks = 4.0.
    interp.lead(REMOTE_ID, 1.0);
    assert_eq!(interp.lead_weight(REMOTE_ID), 0.0);
    let mut out = Vec::new();
    let pred_body = BodyState {
        pos: Vec3::new(0.0, 0.0, world.remote.pos.z + 2.4),
        vel: world.remote.vel,
        yaw: 0.0,
    };
    let pred_fields = body_fields(pred_body);
    for step in 1..=4u32 {
        interp.advance(1.0);
        let w = interp.lead_weight(REMOTE_ID);
        assert!(
            (w - step as f32 * 0.25).abs() < 1e-5,
            "step {step}: expected {}, got {w}",
            step as f32 * 0.25
        );
        let drawn_t = interp
            .sample_with(REMOTE_ID, 40.0 + f64::from(step), &pred_fields, &mut out)
            .expect("sample");
        assert!(drawn_t.is_finite());
    }

    // Publish stats while active.
    let mut published = NetContactLeadStats::default();
    assert!(interp.publish_contact_lead_stats("world", NetTick(34), &mut published));
    let entry = published.get("world").expect("published");
    assert_eq!(entry.snapshot.stats.active_entities, 1);
    assert_eq!(entry.snapshot.entities.len(), 1);
    assert_eq!(entry.snapshot.entities[0].net_id, REMOTE_ID);

    // Clear lead and pass empty predicted_pose during blend-out: must still decay smoothly without popping.
    interp.clear_lead(REMOTE_ID);
    let cap_m =
        max_correction_step_for(interp.contact_lead_config().max_correction_speed_mps, STEP_MS).expect("cap");
    let mut prev_pos = match out[POS] {
        FieldValue::Vec3(v) => v,
        _ => panic!("pos"),
    };
    let mut steps = 0u32;
    while interp.lead_weight(REMOTE_ID) > 0.0 {
        interp.advance(1.0);
        interp
            .sample_with(REMOTE_ID, 50.0, &[], &mut out)
            .expect("blend-out sample");
        let cur_pos = match out[POS] {
            FieldValue::Vec3(v) => v,
            _ => panic!("pos"),
        };
        let jump = cur_pos.distance(prev_pos);
        assert!(
            jump <= cap_m + 0.25,
            "blend-out step {steps} jumped {jump:.4} m (cap {cap_m:.4} m)"
        );
        prev_pos = cur_pos;
        steps += 1;
        assert!(steps < 180, "blend-out stalled");
    }
    assert_eq!(interp.contact_lead_stats().active_entities, 0);
    assert!(interp.contact_lead_stats().max_blend_out_step_m <= cap_m + 1e-4);

    // Non-finite inputs never poison state.
    interp.lead(REMOTE_ID, f32::NAN);
    assert_eq!(interp.lead_weight(REMOTE_ID), 0.0);
    interp.set_leads([(REMOTE_ID, 1.0)]);
    interp.advance(4.0);
    let bad_pred = vec![
        FieldValue::Vec3(Vec3::NAN),
        FieldValue::Quat(Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0)),
        FieldValue::F32(f32::INFINITY),
    ];
    let t = interp
        .sample_with(REMOTE_ID, f64::NAN, &bad_pred, &mut out)
        .expect("fallback");
    assert!(t.is_finite());
    for v in &out {
        match v {
            FieldValue::F32(x) => assert!(x.is_finite()),
            FieldValue::Vec3(x) => assert!(x.is_finite()),
            FieldValue::Quat(x) => assert!(x.is_finite()),
            _ => {}
        }
    }
    interp.reset_stream();
    assert_eq!(interp.contact_lead_stats().active_entities, 0);
}
