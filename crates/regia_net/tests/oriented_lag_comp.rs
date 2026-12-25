// SPDX-License-Identifier: MPL-2.0
//! Oriented lag compensation end to end, with no ECS (spec 120 § 8.6, ADR-16168).
//!
//! A server simulates a fast-yawing vehicle (a long box with an offset capsule) and records its
//! pose every tick into a `HitHistory`. It replicates the vehicle through `ExternalReplication`
//! at 20 Hz to one client over a link with 3 % loss and jitter at 100, 150 and 250 ms round trip,
//! with the default interpolation delay (6 ticks) and a tight one (3 ticks).
//! The client's `ExternalInterpolator` shows the vehicle; a shooter fires at random points in and
//! around the shown shapes, and the server rewinds the vehicle to the client's view time and
//! casts the shot. The ground truth is the shot against the pose the shooter saw.
//!
//! Two encodings of orientation run side by side: a full rotation (`QuatSmallestThree`) and a
//! yaw-only heading float in `[-π, π]`. Each is scored two ways:
//!
//! - before: the playback tick is the view time for every target, and the heading blends as a
//!   plain float;
//! - after: each target's view tick comes from `ExternalInterpolator::sample_view` (a held sample
//!   names its own tick), the server bounds it with `bounded_view_time` and rewinds with
//!   `HitHistory::raycast_targets`; the heading is marked an angle field.
//!
//! Run with `--nocapture` for the table of hit rates and false positives.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::VecDeque;

use glam::{Quat, Vec3};
use regia_detsim::history::{
    HitHistory, HitHistorySettings, HitPart, HitRay, HitSample, HitTime, HitVolume, Quaternion, Transform,
    Vec3 as PVec3,
};
use regia_net::PeerId;
use regia_net::external_replication::{
    ExternalConfig, ExternalInterpolator, ExternalPacket, ExternalReplication, ExternalSource,
    InterpolatorConfig, ViewTickLimits, bounded_view_time,
};
use regia_net::model::NetTick;
use regia_net::snapshot_delta::{FieldDef, FieldKind, FieldValue, SnapshotSchema};

const TICK_HZ: f64 = 60.0;
const SEND_EVERY: u32 = 3;
const TICKS: u32 = 60 * 60;
const WARMUP: u32 = 120;
const TARGET: u32 = 7;
const LOSS: f32 = 0.03;
const JITTER_MS: f64 = 25.0;
const SHOOTER: Vec3 = Vec3::new(0.0, 1.5, -30.0);

const POS: usize = 0;
const ROT: usize = 1;
const HEADING: usize = 2;

/// The vehicle's hit parts in its own frame: a long hull box and a turret capsule standing at the
/// rear, so a wrong yaw moves the capsule by metres.
fn parts() -> [HitPart; 2] {
    [
        HitPart::new(
            HitVolume::Box {
                half_extents: PVec3::new(2.4, 0.8, 1.1),
            },
            1,
        ),
        HitPart::new(
            HitVolume::Capsule {
                radius: 0.45,
                half_height: 0.5,
            },
            2,
        )
        .at(Transform::new(PVec3::new(-1.7, 1.4, 0.0), Quaternion::IDENTITY)),
    ]
}

fn schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-512.0),
                max: Vec3::splat(512.0),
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

/// The vehicle at time `s` seconds: it circles a 12 m orbit at 9.6 m/s while spinning at 90 to
/// 450 degrees a second (270 on average).
fn truth(s: f64) -> (Vec3, f32) {
    let orbit = 0.8 * s;
    let p = Vec3::new(12.0 * orbit.cos() as f32, 0.0, 12.0 * orbit.sin() as f32);
    let tau = std::f64::consts::TAU;
    let yaw = tau * (0.75 * s - (0.5 / 1.3) * (1.3 * s).cos());
    (p, yaw as f32)
}

fn pose(p: Vec3, q: Quat) -> Transform {
    let q = q.normalize();
    Transform::new(
        PVec3::new(p.x, p.y, p.z),
        Quaternion::new(PVec3::new(q.x, q.y, q.z), q.w),
    )
}

fn pvec(v: Vec3) -> PVec3 {
    PVec3::new(v.x, v.y, v.z)
}

struct Source {
    tick: u32,
}

impl ExternalSource<u32> for Source {
    fn record(&self, _key: u32, out: &mut Vec<FieldValue>) {
        let (p, yaw) = truth(f64::from(self.tick) / TICK_HZ);
        out.push(FieldValue::Vec3(p));
        out.push(FieldValue::Quat(Quat::from_rotation_y(yaw)));
        out.push(FieldValue::F32(regia_net::orient::wrap_angle(yaw)));
    }
}

/// A deterministic xorshift64* stream.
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
    fn signed(&mut self) -> f32 {
        self.unit() * 2.0 - 1.0
    }
}

/// How the client chooses the view time it sends and how the heading blends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Method {
    Before,
    After,
}

/// Which field carries the orientation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Encoding {
    Rotation,
    Heading,
}

#[derive(Default, Debug, Clone, Copy)]
struct Score {
    on_target: u32,
    hits: u32,
    off_target: u32,
    false_hits: u32,
    held: u32,
    shots: u32,
    decode_errors: u64,
}

impl Score {
    fn hit_rate(&self) -> f64 {
        f64::from(self.hits) / f64::from(self.on_target.max(1))
    }
    fn false_rate(&self) -> f64 {
        f64::from(self.false_hits) / f64::from(self.off_target.max(1))
    }
}

/// One client view: an interpolator fed every packet that arrived.
struct View {
    interp: ExternalInterpolator<u32>,
    method: Method,
}

/// Runs one round trip with the client's interpolation delay `delay_ticks` and returns the
/// scores per (encoding, method).
fn run(rtt_ms: f64, seed: u64, delay_ticks: f64) -> Vec<(Encoding, Method, Score)> {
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
    rep.set_viewpoints(peer, &[SHOOTER]).expect("viewpoint");
    rep.upsert(TARGET, Vec3::ZERO, 0).expect("upsert");

    let mut views: Vec<View> = [Method::Before, Method::After]
        .into_iter()
        .map(|method| {
            let mut interp = ExternalInterpolator::<u32>::new(
                schema(),
                InterpolatorConfig {
                    delay_ticks,
                    ..InterpolatorConfig::default()
                },
            );
            if method == Method::After {
                interp.set_angle_fields(&[HEADING]).expect("heading is a float");
            }
            View { interp, method }
        })
        .collect();

    let mut history = HitHistory::new(HitHistorySettings {
        capacity_ticks: 128,
        ..HitHistorySettings::default()
    })
    .expect("history");
    let mut shown = HitHistory::new(HitHistorySettings {
        capacity_ticks: 2,
        ..HitHistorySettings::default()
    })
    .expect("shown");
    let parts = parts();

    let mut rng = Rng::new(seed);
    let one_way = rtt_ms / 2.0;
    let mut to_client: VecDeque<(f64, Vec<u8>)> = VecDeque::new();
    let mut to_server: VecDeque<(f64, regia_net::external_replication::ExternalAck)> = VecDeque::new();
    let mut packets: Vec<ExternalPacket> = Vec::new();
    let mut scores = vec![
        (Encoding::Rotation, Method::Before, Score::default()),
        (Encoding::Rotation, Method::After, Score::default()),
        (Encoding::Heading, Method::Before, Score::default()),
        (Encoding::Heading, Method::After, Score::default()),
    ];
    let mut fields = Vec::new();

    for tick in 0..TICKS {
        let now_ms = f64::from(tick) * 1000.0 / TICK_HZ;
        // Server: record the true pose, take arrived acks, send.
        let (p, yaw) = truth(f64::from(tick) / TICK_HZ);
        history
            .record(
                u64::from(tick),
                &[HitSample {
                    id: u64::from(TARGET),
                    pose: pose(p, Quat::from_rotation_y(yaw)),
                    parts: &parts,
                }],
            )
            .expect("record");
        while to_server.front().is_some_and(|(at, _)| *at <= now_ms) {
            if let Some((_, ack)) = to_server.pop_front() {
                // A stale ack is refused and ignored, as on a real link.
                let _ = rep.ack(peer, ack);
            }
        }
        rep.upsert(TARGET, p, 0).expect("upsert");
        packets.clear();
        rep.send_tick(NetTick(tick), &Source { tick }, &mut packets)
            .expect("send");
        for packet in packets.drain(..) {
            if rng.unit() < LOSS {
                continue;
            }
            let at = now_ms + one_way + f64::from(rng.unit()) * JITTER_MS;
            let i = to_client.partition_point(|(t, _)| *t <= at);
            to_client.insert(i, (at, packet.bytes));
        }

        // Client: deliver, ack, advance one frame.
        let mut acked = false;
        while to_client.front().is_some_and(|(at, _)| *at <= now_ms) {
            let Some((_, bytes)) = to_client.pop_front() else {
                break;
            };
            for view in &mut views {
                // A packet that fails to decode is counted and dropped; the stream recovers.
                let _ = view.interp.receive(&bytes);
            }
            acked = true;
        }
        if acked
            && let Some(ack) = views[0].interp.ack()
            && rng.unit() >= LOSS
        {
            to_server.push_back((now_ms + one_way + f64::from(rng.unit()) * JITTER_MS, ack));
        }
        for view in &mut views {
            view.interp.advance(1.0);
        }
        if tick + 1 == TICKS {
            for (_, _, score) in &mut scores {
                score.decode_errors = views[0].interp.counters().decode_errors;
            }
        }
        if tick < WARMUP || tick % 2 != 0 {
            continue;
        }

        // Shooter: one aim point per frame, in or around the shown hull or turret.
        let turret = rng.unit() < 0.3;
        let local = if turret {
            Vec3::new(
                -1.7 + rng.signed() * 0.8,
                1.4 + rng.signed() * 1.1,
                rng.signed() * 0.8,
            )
        } else {
            Vec3::new(
                rng.signed() * 2.4 * 1.3,
                rng.signed() * 0.8 * 1.3,
                rng.signed() * 1.1 * 1.3,
            )
        };
        for view in &views {
            let playback = view.interp.playback_tick().expect("playback");
            let view_tick = view.interp.sample_view(TARGET, &mut fields).expect("target held");
            let FieldValue::Vec3(sp) = fields[POS] else {
                panic!("pos")
            };
            let FieldValue::Quat(sq) = fields[ROT] else {
                panic!("rot")
            };
            let FieldValue::F32(sh) = fields[HEADING] else {
                panic!("heading")
            };
            for encoding in [Encoding::Rotation, Encoding::Heading] {
                let q = match encoding {
                    Encoding::Rotation => sq,
                    Encoding::Heading => Quat::from_rotation_y(sh),
                };
                let aim = sp + q * local;
                let Some(ray) = HitRay::new(pvec(SHOOTER), pvec(aim - SHOOTER), 200.0) else {
                    continue;
                };
                shown.clear();
                shown
                    .record(
                        0,
                        &[HitSample {
                            id: u64::from(TARGET),
                            pose: pose(sp, q),
                            parts: &parts,
                        }],
                    )
                    .expect("shown pose");
                let saw = shown
                    .raycast(HitTime::at(0), ray, |_| true)
                    .expect("shown")
                    .is_some();
                let time = match view.method {
                    Method::Before => hit_time(playback),
                    Method::After => {
                        // The server bounds the reported ticks; an honest client is never clamped.
                        let bounded = bounded_view_time(
                            view_tick,
                            playback,
                            u64::from(tick),
                            ViewTickLimits::default(),
                        );
                        assert_eq!(
                            bounded,
                            hit_time(view_tick),
                            "tick {tick}: {view_tick} at {playback}"
                        );
                        bounded
                    }
                };
                let server = match view.method {
                    Method::Before => history.raycast(time, ray, |_| true).expect("rewind"),
                    Method::After => history
                        .raycast_targets(ray, &[(u64::from(TARGET), time)])
                        .expect("rewind"),
                }
                .is_some();
                let score = scores
                    .iter_mut()
                    .find(|(e, m, _)| *e == encoding && *m == view.method)
                    .map(|(_, _, s)| s)
                    .expect("score row");
                score.shots += 1;
                if view_tick != playback {
                    score.held += 1;
                }
                if saw {
                    score.on_target += 1;
                    score.hits += u32::from(server);
                } else {
                    score.off_target += 1;
                    score.false_hits += u32::from(server);
                }
            }
        }
    }
    scores
}

/// A fractional server tick as a history time.
fn hit_time(tick: f64) -> HitTime {
    let whole = tick.floor();
    let frac = (tick - whole) as f32;
    if frac >= 1.0 {
        return HitTime::at(whole as u64 + 1);
    }
    HitTime::new(whole as u64, frac).expect("view time")
}

#[test]
fn rewound_oriented_targets_match_what_the_shooter_saw() {
    let mut table = String::from(
        "rtt_ms delay encoding method shots held on_target hit_rate off_target false_rate decode_errors\n",
    );
    // The default delay (two send intervals) and a tight one (one interval) that holds samples
    // more often.
    for (rtt, seed, delay) in [
        (100.0, 11, 6.0),
        (150.0, 12, 6.0),
        (250.0, 13, 6.0),
        (100.0, 21, 3.0),
        (150.0, 22, 3.0),
        (250.0, 23, 3.0),
    ] {
        let scores = run(rtt, seed, delay);
        for (encoding, method, s) in &scores {
            table.push_str(&format!(
                "{rtt} {delay} {encoding:?} {method:?} {} {} {} {:.4} {} {:.4} {}\n",
                s.shots,
                s.held,
                s.on_target,
                s.hit_rate(),
                s.off_target,
                s.false_rate(),
                s.decode_errors
            ));
        }
        for (encoding, method, s) in &scores {
            assert!(
                s.on_target > 500 && s.off_target > 300,
                "{rtt} {encoding:?} {method:?}: {s:?}"
            );
            if *method == Method::After {
                assert!(
                    s.hit_rate() >= 0.995,
                    "{rtt} ms {encoding:?}: hit rate {s:?}\n{table}"
                );
                assert!(
                    s.false_rate() <= 0.005,
                    "{rtt} ms {encoding:?}: false positives {s:?}\n{table}"
                );
            }
        }
        // The fix never scores worse than the playback-tick, linear-heading path.
        for encoding in [Encoding::Rotation, Encoding::Heading] {
            let get = |m| {
                scores
                    .iter()
                    .find(|(e, mm, _)| *e == encoding && *mm == m)
                    .map(|(_, _, s)| *s)
                    .expect("row")
            };
            let (before, after) = (get(Method::Before), get(Method::After));
            assert!(
                after.hit_rate() >= before.hit_rate(),
                "{rtt} {encoding:?}\n{table}"
            );
            assert!(
                after.false_rate() <= before.false_rate(),
                "{rtt} {encoding:?}\n{table}"
            );
        }
    }
    eprintln!("{table}");
}

/// A target parked since before the oldest tick the server keeps: the server defers it (the
/// client already holds its state), so the client draws its one old sample and `sample_view`
/// names that sample's tick. Rewound as reported, the time is outside the history and the target
/// is skipped; bounded on the server, it is posed inside the window, where it has not moved.
#[test]
fn a_target_parked_longer_than_the_history_is_still_hit() {
    const PARKED: u32 = 8;
    const AT: Vec3 = Vec3::new(4.0, 0.0, 6.0);
    struct Both {
        tick: u32,
    }
    impl ExternalSource<u32> for Both {
        fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
            if key == PARKED {
                out.push(FieldValue::Vec3(AT));
                out.push(FieldValue::Quat(Quat::from_rotation_y(0.5)));
                out.push(FieldValue::F32(0.5));
            } else {
                Source { tick: self.tick }.record(key, out);
            }
        }
    }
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
    rep.set_viewpoints(peer, &[SHOOTER]).expect("viewpoint");
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    let mut history = HitHistory::new(HitHistorySettings {
        capacity_ticks: 64,
        ..HitHistorySettings::default()
    })
    .expect("history");
    let parts = parts();
    let parked = pose(AT, Quat::from_rotation_y(0.5));
    let mut packets = Vec::new();
    let mut fields = Vec::new();
    for tick in 0..400u32 {
        let (p, yaw) = truth(f64::from(tick) / TICK_HZ);
        history
            .record(
                u64::from(tick),
                &[
                    HitSample {
                        id: u64::from(TARGET),
                        pose: pose(p, Quat::from_rotation_y(yaw)),
                        parts: &parts,
                    },
                    HitSample {
                        id: u64::from(PARKED),
                        pose: parked,
                        parts: &parts,
                    },
                ],
            )
            .expect("record");
        rep.upsert(TARGET, p, 0).expect("upsert");
        rep.upsert(PARKED, AT, 0).expect("upsert");
        packets.clear();
        rep.send_tick(NetTick(tick), &Both { tick }, &mut packets)
            .expect("send");
        // A clean link with no delay: every packet arrives and is acknowledged at once.
        for packet in packets.drain(..) {
            interp.receive(&packet.bytes).expect("receive");
            if let Some(ack) = interp.ack() {
                rep.ack(peer, ack).expect("ack");
            }
        }
        interp.advance(1.0);
    }
    let now = 399u64;
    let playback = interp.playback_tick().expect("playback");
    let view = interp
        .sample_view(PARKED, &mut fields)
        .expect("parked target held");
    assert!(
        view + 64.0 < now as f64,
        "the parked target's sample predates the history: view {view}, now {now}"
    );
    let FieldValue::Vec3(sp) = fields[POS] else {
        panic!("pos")
    };
    let ray = HitRay::new(pvec(SHOOTER), pvec(sp - SHOOTER), 200.0).expect("ray");
    let target = u64::from(PARKED);
    let as_reported = history.raycast_targets(ray, &[(target, hit_time(view))]);
    assert!(
        as_reported.is_err(),
        "the reported tick is outside the history: {as_reported:?}"
    );
    let bounded = bounded_view_time(view, playback, now, ViewTickLimits::default());
    let hit = history
        .raycast_targets(ray, &[(target, bounded)])
        .expect("bounded time is in the history")
        .expect("the parked target is hit");
    assert_eq!(hit.id, target);
}
