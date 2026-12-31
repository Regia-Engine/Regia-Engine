// SPDX-License-Identifier: MPL-2.0
//! Sustained multi-ram soak test for contact-lead drawn pose blending under latency, jitter and
//! packet loss (ADR-17379).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, VecDeque};

use glam::{Quat, Vec3};
use regia_net::PeerId;
use regia_net::external_replication::{
    ContactLeadConfig, ExternalAck, ExternalConfig, ExternalInterpolator, ExternalReplication,
    ExternalSource, InterpolatorConfig, contact_approach_weight,
};
use regia_net::model::NetTick;
use regia_net::predict_driver::max_correction_step_for;
use regia_net::snapshot_delta::{FieldDef, FieldKind, FieldValue, SnapshotSchema};

const TICK_HZ: f64 = 60.0;
const STEP_S: f32 = 1.0 / 60.0;
const STEP_MS: f64 = 1000.0 / TICK_HZ;
const SEND_EVERY: u32 = 3;

const LOCAL_ID: u32 = 1;
const REMOTE_ID: u32 = 2;
const BYSTANDER_ID: u32 = 3;
const POS: usize = 0;
const HEADING: usize = 2;
const HALF_X: f32 = 2.5;
const HALF_Z: f32 = 4.0;

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn unit(&mut self) -> f32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32 / (1u64 << 24) as f32
    }
}

#[derive(Clone, Copy, Default)]
struct Body {
    pos: Vec3,
    vel: Vec3,
    yaw: f32,
}

#[derive(Clone, Copy)]
struct WorldState {
    local: Body,
    remote: Body,
    bystander: Body,
}

fn basis(yaw: f32) -> ((f32, f32), (f32, f32)) {
    let (s, c) = yaw.sin_cos();
    ((c, -s), (s, c))
}

fn obb_mtv(a: (Vec3, f32), b: (Vec3, f32)) -> Option<(f32, (f32, f32))> {
    let (ra, fa) = basis(a.1);
    let (rb, fb) = basis(b.1);
    let dx = b.0.x - a.0.x;
    let dz = b.0.z - a.0.z;
    let mut min_pen = f32::INFINITY;
    let mut axis = (0.0f32, 1.0f32);
    for (ux, uz) in [ra, fa, rb, fb] {
        let pa = HALF_X * (ux * ra.0 + uz * ra.1).abs() + HALF_Z * (ux * fa.0 + uz * fa.1).abs();
        let pb = HALF_X * (ux * rb.0 + uz * rb.1).abs() + HALF_Z * (ux * fb.0 + uz * fb.1).abs();
        let dot = dx * ux + dz * uz;
        let pen = pa + pb - dot.abs();
        if pen <= 0.0 {
            return None;
        }
        if pen < min_pen {
            min_pen = pen;
            let sign = if dot < 0.0 { -1.0 } else { 1.0 };
            axis = (ux * sign, uz * sign);
        }
    }
    Some((min_pen, axis))
}

fn sep_and_close(a: Body, b: Body) -> (f32, f32) {
    let (ra, fa) = basis(a.yaw);
    let (rb, fb) = basis(b.yaw);
    let dx = b.pos.x - a.pos.x;
    let dz = b.pos.z - a.pos.z;
    let mut gap = 0.0_f32;
    for (ux, uz) in [ra, fa, rb, fb] {
        let pa = HALF_X * (ux * ra.0 + uz * ra.1).abs() + HALF_Z * (ux * fa.0 + uz * fa.1).abs();
        let pb = HALF_X * (ux * rb.0 + uz * rb.1).abs() + HALF_Z * (ux * fb.0 + uz * fb.1).abs();
        gap = gap.max((dx * ux + dz * uz).abs() - (pa + pb));
    }
    let dist = dx.hypot(dz);
    let close = if dist > 1e-4 {
        ((a.vel.x - b.vel.x) * dx + (a.vel.z - b.vel.z) * dz) / dist
    } else {
        0.0
    };
    (gap, close)
}

fn step_body(b: &mut Body, throttle: f32) {
    let (_, (fx, fz)) = basis(b.yaw);
    let ax = fx * (throttle * 20.0) - b.vel.x * (20.0 / 22.0);
    let az = fz * (throttle * 20.0) - b.vel.z * (20.0 / 22.0);
    b.vel.x += ax * STEP_S;
    b.vel.z += az * STEP_S;
    b.pos.x += b.vel.x * STEP_S;
    b.pos.z += b.vel.z * STEP_S;
}

/// Steps both vehicles and pushes touching hulls apart. Returns whether they touched this step: the
/// solver leaves no residual overlap, so contact has to be read here and not from the stepped poses.
fn step_world(w: &mut WorldState, local_throttle: f32, remote_throttle: f32) -> bool {
    step_body(&mut w.local, local_throttle);
    step_body(&mut w.remote, remote_throttle);
    step_body(&mut w.bystander, 0.4);
    let mut touched = false;
    for _ in 0..2 {
        if let Some((pen, (nx, nz))) = obb_mtv((w.local.pos, w.local.yaw), (w.remote.pos, w.remote.yaw)) {
            touched = true;
            w.local.pos.x -= nx * (pen * 0.5);
            w.local.pos.z -= nz * (pen * 0.5);
            w.remote.pos.x += nx * (pen * 0.5);
            w.remote.pos.z += nz * (pen * 0.5);
            let vn = (w.remote.vel.x - w.local.vel.x) * nx + (w.remote.vel.z - w.local.vel.z) * nz;
            if vn < 0.0 {
                let imp = -1.15 * vn * 0.5;
                w.local.vel.x -= nx * imp;
                w.local.vel.z -= nz * imp;
                w.remote.vel.x += nx * imp;
                w.remote.vel.z += nz * imp;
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
                min: Vec3::splat(-2048.0),
                max: Vec3::splat(2048.0),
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

fn body_fields(b: Body) -> Vec<FieldValue> {
    vec![
        FieldValue::Vec3(b.pos),
        FieldValue::Quat(Quat::from_rotation_y(b.yaw)),
        FieldValue::F32(regia_net::orient::wrap_angle(b.yaw)),
    ]
}

fn fields_bit_eq(a: &[FieldValue], b: &[FieldValue]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            (FieldValue::F32(u), FieldValue::F32(v)) => u.to_bits() == v.to_bits(),
            (FieldValue::Vec3(u), FieldValue::Vec3(v)) => {
                u.to_array().map(f32::to_bits) == v.to_array().map(f32::to_bits)
            }
            (FieldValue::Quat(u), FieldValue::Quat(v)) => {
                u.to_array().map(f32::to_bits) == v.to_array().map(f32::to_bits)
            }
            (u, v) => u == v,
        })
}

struct Src<'a>(&'a WorldState);
impl ExternalSource<u32> for Src<'_> {
    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let b = match key {
            LOCAL_ID => self.0.local,
            REMOTE_ID => self.0.remote,
            BYSTANDER_ID => self.0.bystander,
            _ => return,
        };
        out.extend(body_fields(b));
    }
}

/// Repeated ram-and-separate cycles at 0, 40, 80 and 150 ms RTT with 2% packet loss and 15 ms
/// arrival jitter: verifies bounded drawn overlap, bounded blend-out step, zero leaked lead
/// entries, and exact bystander bit-identity.
#[test]
fn multi_ram_soak_under_loss_and_jitter_keeps_overlap_and_pop_within_bounds() {
    let cap_m =
        max_correction_step_for(ContactLeadConfig::default().max_correction_speed_mps, STEP_MS).expect("cap");

    for (rtt_ms, overlap_limit_m) in [(0u64, 0.01f32), (40, 0.01), (80, 0.01), (150, 0.21)] {
        let mut rng = Rng::new(0x50A4_0001 ^ rtt_ms);
        let initial = WorldState {
            local: Body {
                pos: Vec3::new(0.0, 0.0, -30.0),
                vel: Vec3::ZERO,
                yaw: 0.0,
            },
            remote: Body {
                pos: Vec3::new(0.0, 0.0, 0.0),
                vel: Vec3::ZERO,
                yaw: 0.0,
            },
            bystander: Body {
                pos: Vec3::new(100.0, 0.0, 0.0),
                vel: Vec3::ZERO,
                yaw: 0.0,
            },
        };
        let mut srv = initial;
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

        let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
        interp.set_angle_fields(&[HEADING]).expect("angle");
        let mut ctrl = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
        ctrl.set_angle_fields(&[HEADING]).expect("angle");

        let one_way = rtt_ms as f64 * 0.5;
        let own_lead = ((rtt_ms as f64 / STEP_MS).ceil() as u32) + 2;
        let mut to_client_pkt: VecDeque<(f64, Vec<u8>)> = VecDeque::new();
        let mut to_client_auth: VecDeque<(f64, u32, WorldState, f32)> = VecDeque::new();
        let mut to_server_ack: VecDeque<(f64, ExternalAck)> = VecDeque::new();
        let mut inputs: BTreeMap<u32, f32> = BTreeMap::new();
        let mut last_auth_tick = 0u32;
        let mut last_auth = initial;
        let mut last_remote_t = 0.0f32;
        let mut packets = Vec::new();
        let mut out = Vec::new();
        let mut bys_a = Vec::new();
        let mut bys_b = Vec::new();
        let mut max_drawn_ov = 0.0_f32;
        let mut contacts = 0u32;

        // Three 270-tick cycles (ram for 180 ticks, reverse/separate for 90 ticks) + 210-tick settle.
        for tick in 0..1080u32 {
            let now = f64::from(tick) * STEP_MS;
            let own_tick = tick + own_lead;
            let local_t = if own_tick < 60 {
                0.0
            } else if own_tick >= 870 {
                -1.0
            } else if (own_tick - 60) % 270 < 180 {
                1.0
            } else {
                -0.6
            };
            inputs.insert(own_tick, local_t);

            let srv_lt = inputs.get(&tick).copied().unwrap_or(0.0);
            let srv_rt = 0.0;
            if step_world(&mut srv, srv_lt, srv_rt) {
                contacts += 1;
            }

            while to_server_ack.front().is_some_and(|(at, _)| *at <= now) {
                if let Some((_, ack)) = to_server_ack.pop_front() {
                    let _ = rep.ack(peer, ack);
                }
            }
            rep.upsert(LOCAL_ID, srv.local.pos, 0).expect("up");
            rep.upsert(REMOTE_ID, srv.remote.pos, 0).expect("up");
            rep.upsert(BYSTANDER_ID, srv.bystander.pos, 0).expect("up");
            packets.clear();
            rep.send_tick(NetTick(tick), &Src(&srv), &mut packets)
                .expect("send");
            for p in packets.drain(..) {
                if rtt_ms > 0 && rng.unit() < 0.02 {
                    continue;
                }
                let jitter = if rtt_ms > 0 {
                    f64::from(rng.unit()) * 15.0
                } else {
                    0.0
                };
                let at = now + one_way + jitter;
                let idx = to_client_pkt.partition_point(|(t, _)| *t <= at);
                to_client_pkt.insert(idx, (at, p.bytes));
            }
            if tick.is_multiple_of(SEND_EVERY) {
                to_client_auth.push_back((now + one_way, tick, srv, srv_rt));
            }

            let mut rx = false;
            while to_client_pkt.front().is_some_and(|(at, _)| *at <= now) {
                if let Some((_, bytes)) = to_client_pkt.pop_front() {
                    let _ = interp.receive(&bytes);
                    let _ = ctrl.receive(&bytes);
                    rx = true;
                }
            }
            if rx && let Some(ack) = interp.ack() {
                to_server_ack.push_back((now + one_way, ack));
            }
            while to_client_auth.front().is_some_and(|(at, ..)| *at <= now) {
                if let Some((_, t, w, rt)) = to_client_auth.pop_front() {
                    last_auth_tick = t;
                    last_auth = w;
                    last_remote_t = rt;
                }
            }

            interp.advance(1.0);
            ctrl.advance(1.0);

            let mut pred = last_auth;
            for t in (last_auth_tick + 1)..=own_tick {
                let lt = inputs.get(&t).copied().unwrap_or(0.0);
                step_world(&mut pred, lt, last_remote_t);
            }

            let own_f = f64::from(own_tick);
            let playback = interp.playback_tick().unwrap_or(own_f);
            let (sep, close) = sep_and_close(pred.local, pred.remote);
            let pred_remote = body_fields(pred.remote);
            let lag_m = interp.lag_offset_m(REMOTE_ID, &pred_remote).unwrap_or(0.0);
            let w = contact_approach_weight(sep, close, lag_m, (own_f - playback).max(0.0), TICK_HZ);
            interp.lead(REMOTE_ID, w);

            if let Some(drawn_tick) = interp.sample_with(REMOTE_ID, own_f, &pred_remote, &mut out) {
                assert!(drawn_tick.is_finite());
                if let (FieldValue::Vec3(rpos), FieldValue::F32(ryaw)) = (out[POS], out[HEADING]) {
                    assert!(rpos.is_finite() && ryaw.is_finite());
                    let ov = obb_mtv((pred.local.pos, pred.local.yaw), (rpos, ryaw)).map_or(0.0, |(p, _)| p);
                    max_drawn_ov = max_drawn_ov.max(ov);
                }
            }

            // Bystander remains bit-identical throughout loss and jitter.
            let pred_bys = body_fields(pred.bystander);
            let t1 = interp.sample_with(BYSTANDER_ID, own_f, &pred_bys, &mut bys_a);
            let t2 = ctrl.sample_view(BYSTANDER_ID, &mut bys_b);
            assert_eq!(t1.map(f64::to_bits), t2.map(f64::to_bits));
            assert!(
                fields_bit_eq(&bys_a, &bys_b),
                "rtt={rtt_ms}ms tick={tick}: unled bystander fields differed: {bys_a:?} vs {bys_b:?}"
            );
        }

        let stats = interp.contact_lead_stats();
        assert!(
            contacts > 20,
            "rtt={rtt_ms}ms: expected repeated contacts, got {contacts}"
        );
        assert!(
            max_drawn_ov <= overlap_limit_m,
            "rtt={rtt_ms}ms: soak drawn overlap {max_drawn_ov:.4} m > {overlap_limit_m:.2} m"
        );
        assert!(
            stats.max_blend_out_step_m <= cap_m + 1e-4,
            "rtt={rtt_ms}ms: soak blend-out pop {:.4} m > {cap_m:.4} m",
            stats.max_blend_out_step_m
        );
        assert!(
            stats.lead_entries >= 2 && stats.lead_exits >= 2,
            "rtt={rtt_ms}ms: expected multiple enter/exit cycles, got entries={} exits={}",
            stats.lead_entries,
            stats.lead_exits
        );
        assert_eq!(
            stats.active_entities, 0,
            "rtt={rtt_ms}ms: active lead entries leaked after final separation"
        );
    }
}
