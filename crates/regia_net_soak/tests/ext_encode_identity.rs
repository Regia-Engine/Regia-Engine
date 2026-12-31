// SPDX-License-Identifier: MPL-2.0
//! Byte identity of [`ExternalReplication`]'s packets across encode modes.
//!
//! One seeded run drives the replication through the public API only: entities that move, spawn
//! and despawn (slots reused), three classes (tiered and refreshed, world-relevant, short-range),
//! clients that join, leave and rejoin under one id, allowances and a declared rate that make the
//! budget bind, and links that lose, delay and reorder packets and acknowledgements. Every packet
//! is recorded as `(tick, peer, seq, bytes)`.
//!
//! - The serial run's trace with join pacing off is pinned by a digest: any change to any
//!   client's bytes on any tick (a different record, order, size or sequence) fails it. Pacing
//!   off sends the packets the replication sent before join pacing existed (ADR-16369).
//! - Every worker count of `send_tick_parallel` must give the serial trace exactly, packet by
//!   packet. The workers drive the whole send tick: the per-client relevance jobs and the ranking
//!   and encode jobs both run on them, so both are covered here. This holds with join pacing off
//!   and with the default pacing. This trace's records are high entropy, so raw deflate declines
//!   (the packet is not smaller) and the join sends the raw bytes. A separate run of identical
//!   records checks that deflate engages and that the parallel send still matches.
//!
//! Its own test binary, so it builds on the ECS-free `regia_net` core with
//! `--no-default-features`.

use std::collections::{BTreeMap, VecDeque};

use glam::{Quat, Vec3};
use regia_net::external_replication::{
    ExternalAck, ExternalBudgetOrder, ExternalClass, ExternalConfig, ExternalInterpolator, ExternalPacket,
    ExternalReplication, ExternalSource, InterpolatorConfig, JoinPacing,
};
use regia_net::interest::{RateTiers, RelevanceShape};
use regia_net::{FieldDef, FieldKind, FieldValue, NetTick, PeerId, SnapshotSchema};

/// Ticks of the run (60 Hz, a send every second tick).
const TICKS: u32 = 420;

/// A deterministic xorshift64* stream.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
    fn below(&mut self, n: u32) -> u32 {
        (self.next() % u64::from(n.max(1))) as u32
    }
}

fn schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-2048.0),
                max: Vec3::splat(2048.0),
                bits: 18,
            },
        ),
        FieldDef::new("rot", FieldKind::QuatSmallestThree { bits: 11 }),
        FieldDef::new(
            "speed",
            FieldKind::Float {
                min: 0.0,
                max: 64.0,
                bits: 10,
            },
        ),
        FieldDef::new("state", FieldKind::Enum { variants: 6 }),
        FieldDef::new("hp", FieldKind::I32),
    ])
    .expect("schema")
}

fn config() -> ExternalConfig {
    ExternalConfig {
        tick_hz: 60.0,
        send_every_ticks: 2,
        rate: 24_000,
        max_packet_bytes: 1200,
        cell_m: 80.0,
        baseline_capacity: 32,
        classes: vec![
            // Tiered, with a forced refresh every 1.5 s.
            ExternalClass {
                relevance: RelevanceShape::Spatial {
                    radius: 450.0,
                    hysteresis: 0.1,
                },
                priority: 1.0,
                rate_tiers: Some(RateTiers::default()),
                max_interval_ticks: Some(90),
            },
            // World-relevant, ranked higher.
            ExternalClass {
                relevance: RelevanceShape::World,
                priority: 2.5,
                rate_tiers: None,
                max_interval_ticks: None,
            },
            // Short range, every send.
            ExternalClass {
                relevance: RelevanceShape::Spatial {
                    radius: 160.0,
                    hysteresis: 0.25,
                },
                priority: 0.7,
                rate_tiers: None,
                max_interval_ticks: None,
            },
        ],
        budget_order: ExternalBudgetOrder::Priority,
    }
}

/// One game entity: orbit center, radius, phase, angular speed, class, state.
#[derive(Clone, Copy)]
struct Body {
    center: Vec3,
    radius: f32,
    phase: f32,
    omega: f32,
    class: u16,
    state: u32,
    hp: i32,
}

/// The game world outside the ECS.
struct World {
    bodies: BTreeMap<u32, Body>,
    next_key: u32,
    time_s: f32,
}

impl World {
    fn spawn(&mut self, rng: &mut Rng) -> u32 {
        let key = self.next_key;
        self.next_key += 1;
        let class = match rng.below(20) {
            0 => 1,
            1..=5 => 2,
            _ => 0,
        };
        self.bodies.insert(
            key,
            Body {
                center: Vec3::new(
                    (rng.unit() * 2.0 - 1.0) * 800.0,
                    rng.unit() * 40.0,
                    (rng.unit() * 2.0 - 1.0) * 800.0,
                ),
                radius: 1.0 + rng.unit() * 30.0,
                phase: rng.unit() * std::f32::consts::TAU,
                // A few stand still: their records stop changing and get deferred.
                omega: if rng.below(8) == 0 {
                    0.0
                } else {
                    0.05 + rng.unit() * 0.6
                },
                class,
                state: rng.below(6),
                hp: rng.below(200) as i32 - 50,
            },
        );
        key
    }

    fn position(&self, b: &Body) -> Vec3 {
        let a = b.phase + self.time_s * b.omega;
        b.center + Vec3::new(a.cos() * b.radius, 0.0, a.sin() * b.radius)
    }
}

impl ExternalSource<u32> for World {
    fn priority(&self, key: u32, client: PeerId, distance: Option<f32>) -> f32 {
        // A per-client term, so every client ranks the same entities differently.
        let bias = ((key ^ client.0.wrapping_mul(2_654_435_761)) % 5) as f32 * 0.25;
        0.5 + bias + distance.map_or(0.0, |d| 1.0 / (1.0 + d * 0.01))
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let Some(b) = self.bodies.get(&key) else {
            return;
        };
        let a = b.phase + self.time_s * b.omega;
        out.push(FieldValue::Vec3(self.position(b)));
        out.push(FieldValue::Quat(
            Quat::from_rotation_y(a) * Quat::from_rotation_x(0.3),
        ));
        out.push(FieldValue::F32((b.omega * b.radius).min(64.0)));
        out.push(FieldValue::Enum(b.state));
        out.push(FieldValue::I32(b.hp));
    }
}

/// One client's link: packets and acknowledgements in flight, by arrival tick.
struct Link {
    rng: Rng,
    interp: ExternalInterpolator<u32>,
    down: VecDeque<(u32, Vec<u8>)>,
    up: VecDeque<(u32, ExternalAck)>,
    viewpoint: Vec3,
}

impl Link {
    fn new(peer: PeerId, seed: u64) -> Self {
        Self {
            rng: Rng::new(seed ^ u64::from(peer.0).wrapping_mul(0x51_7cc1_b727_220a)),
            interp: ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
            down: VecDeque::new(),
            up: VecDeque::new(),
            viewpoint: Vec3::new(
                -600.0 + 300.0 * (peer.0 % 5) as f32,
                0.0,
                -600.0 + 400.0 * (peer.0 % 4) as f32,
            ),
        }
    }
}

/// One recorded packet.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sent {
    tick: u32,
    peer: u32,
    seq: u32,
    bytes: Vec<u8>,
}

/// The seeded run under `pacing`, sent by `send_tick` (`workers` `None`) or by
/// `send_tick_parallel` on that many workers: every packet sent, in send order, and the budget
/// omissions and deflated join packets of the clients still connected at the end.
fn trace(seed: u64, workers: Option<usize>, pacing: JoinPacing) -> (Vec<Sent>, u64, u64) {
    trace_budget(seed, workers, pacing, 0)
}

fn trace_budget(
    seed: u64,
    workers: Option<usize>,
    pacing: JoinPacing,
    encode_budget_ns: u64,
) -> (Vec<Sent>, u64, u64) {
    let mut rng = Rng::new(seed);
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), config()).expect("replication");
    rep.set_join_pacing(pacing).expect("pacing");
    rep.set_encode_budget_ns(encode_budget_ns);
    if let Some(w) = workers {
        rep.set_send_workers(w);
    }
    let mut world = World {
        bodies: BTreeMap::new(),
        next_key: 0,
        time_s: 0.0,
    };
    for _ in 0..520 {
        world.spawn(&mut rng);
    }
    let mut links: BTreeMap<PeerId, Link> = BTreeMap::new();
    let join = |rep: &mut ExternalReplication<u32>, links: &mut BTreeMap<PeerId, Link>, peer: PeerId| {
        rep.add_client(peer).expect("add client");
        links.insert(peer, Link::new(peer, seed));
    };
    for c in 1..=9 {
        join(&mut rep, &mut links, PeerId(c));
    }
    // A declared rate below the project's.
    rep.set_declared_rate(PeerId(3), Some(9_000)).expect("rate");

    let mut out: Vec<Sent> = Vec::new();
    let mut packets: Vec<ExternalPacket> = Vec::new();
    for tick in 1..=TICKS {
        world.time_s = tick as f32 / 60.0;
        // Churn: despawn a few (their slots get reused) and spawn as many.
        if tick % 30 == 0 {
            for _ in 0..12 {
                let keys: Vec<u32> = world.bodies.keys().copied().collect();
                let Some(&key) = keys.get(rng.below(keys.len() as u32) as usize) else {
                    continue;
                };
                world.bodies.remove(&key);
                assert!(rep.remove(key));
            }
            for _ in 0..12 {
                world.spawn(&mut rng);
            }
        }
        // A state change now and then.
        if tick % 7 == 0 {
            let keys: Vec<u32> = world.bodies.keys().copied().collect();
            if let Some(b) = keys
                .get(rng.below(keys.len() as u32) as usize)
                .and_then(|k| world.bodies.get_mut(k))
            {
                b.state = (b.state + 1) % 6;
                b.hp -= 7;
            }
        }
        // Joins, leaves and a rejoin under the same id.
        match tick {
            90 => {
                join(&mut rep, &mut links, PeerId(10));
                join(&mut rep, &mut links, PeerId(11));
            }
            150 => {
                assert!(rep.remove_client(PeerId(2)));
                links.remove(&PeerId(2));
            }
            200 => {
                assert!(rep.remove_client(PeerId(7)));
                links.remove(&PeerId(7));
            }
            260 => join(&mut rep, &mut links, PeerId(2)),
            _ => {}
        }
        for (key, b) in &world.bodies {
            rep.upsert(*key, world.position(b), b.class).expect("upsert");
        }
        for (peer, link) in &mut links {
            // Viewpoints drift; one client has none for a while (world-relevant only).
            link.viewpoint += Vec3::new(1.5, 0.0, -0.8);
            if peer.0 == 5 && (120..180).contains(&tick) {
                rep.set_viewpoints(*peer, &[]).expect("viewpoints");
            } else if peer.0 == 6 {
                let second = -link.viewpoint;
                rep.set_viewpoints(*peer, &[link.viewpoint, second])
                    .expect("viewpoints");
            } else {
                rep.set_viewpoints(*peer, &[link.viewpoint]).expect("viewpoints");
            }
            // The congestion controller's allowance moves; sometimes below a packet header.
            if peer.0 % 3 == 1 {
                let allowance = match (tick / 40) % 4 {
                    0 => None,
                    1 => Some(6_000),
                    2 => Some(4_096),
                    _ => Some(14_000),
                };
                rep.set_allowance(*peer, allowance).expect("allowance");
            }
        }

        packets.clear();
        match workers {
            None => rep.send_tick(NetTick(tick), &world, &mut packets),
            Some(_) => rep.send_tick_parallel(NetTick(tick), &world, &mut packets),
        }
        .expect("send");
        if tick.is_multiple_of(2) {
            let report = rep.encode_jobs();
            assert_eq!(report.jobs as usize, links.len(), "tick {tick}");
            assert_eq!(report.samples.len(), links.len(), "tick {tick}");
            assert!(
                report
                    .samples
                    .iter()
                    .enumerate()
                    .all(|(i, sample)| sample.index == i as u32),
                "tick {tick}: jobs left client order"
            );
            if encode_budget_ns == 0 {
                assert_eq!(report.over_budget, 0, "tick {tick}");
            }
        }
        for p in packets.drain(..) {
            out.push(Sent {
                tick,
                peer: p.peer.0,
                seq: p.seq.0,
                bytes: p.bytes.clone(),
            });
            let Some(link) = links.get_mut(&p.peer) else {
                panic!("a packet for an unknown client");
            };
            // 8 % lost, the rest delayed 0-3 ticks (so some arrive out of order).
            if link.rng.below(100) >= 8 {
                let at = tick + link.rng.below(4);
                link.down.push_back((at, p.bytes));
            }
        }
        for (peer, link) in &mut links {
            let mut due: Vec<Vec<u8>> = Vec::new();
            link.down.retain(|(at, bytes)| {
                if *at <= tick {
                    due.push(bytes.clone());
                    false
                } else {
                    true
                }
            });
            for bytes in due {
                link.interp.receive(&bytes).expect("a delivered packet decodes");
            }
            link.interp.advance(1.0);
            // 5 % of acknowledgements lost, the rest delayed 0-2 ticks.
            if let Some(ack) = link.interp.ack()
                && link.rng.below(100) >= 5
            {
                let at = tick + link.rng.below(3);
                link.up.push_back((at, ack));
            }
            while link.up.front().is_some_and(|(at, _)| *at <= tick) {
                if let Some((_, ack)) = link.up.pop_front() {
                    rep.ack(*peer, ack).expect("ack");
                }
            }
        }
    }
    let peers: Vec<PeerId> = rep.clients().collect();
    let omitted = peers
        .iter()
        .filter_map(|&peer| rep.counters(peer))
        .map(|c| c.omitted)
        .sum();
    let deflated = rep.stats().clients.iter().map(|c| c.join.deflated_packets).sum();
    (out, omitted, deflated)
}

/// FNV-1a 64 over every packet's tick, peer, sequence, length and bytes.
fn digest(trace: &[Sent]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for s in trace {
        eat(&s.tick.to_le_bytes());
        eat(&s.peer.to_le_bytes());
        eat(&s.seq.to_le_bytes());
        eat(&(s.bytes.len() as u64).to_le_bytes());
        eat(&s.bytes);
    }
    h
}

/// The first packet where `got` differs from `want`, named by tick and client.
fn first_difference(want: &[Sent], got: &[Sent]) -> Option<String> {
    for (i, w) in want.iter().enumerate() {
        match got.get(i) {
            Some(g) if g == w => {}
            Some(g) => {
                return Some(format!(
                    "packet {i}: want tick {} peer {} seq {} ({} B), got tick {} peer {} seq {} ({} B)",
                    w.tick,
                    w.peer,
                    w.seq,
                    w.bytes.len(),
                    g.tick,
                    g.peer,
                    g.seq,
                    g.bytes.len()
                ));
            }
            None => return Some(format!("packet {i} (tick {} peer {}) missing", w.tick, w.peer)),
        }
    }
    (got.len() > want.len()).then(|| format!("{} extra packets", got.len() - want.len()))
}

/// The serial run's bytes with join pacing off, pinned: any change to any client's packet on any
/// tick fails here.
#[test]
fn serial_encode_bytes_are_pinned() {
    let (serial, omitted, deflated) = trace(0x00e1_c0de, None, JoinPacing::OFF);
    assert_eq!(deflated, 0);
    // The run exercises what the pin is for: budget omissions, joins and churn.
    assert!(omitted > 0, "the budget left records out");
    let peers: std::collections::BTreeSet<u32> = serial.iter().map(|s| s.peer).collect();
    assert_eq!(
        peers.len(),
        11,
        "every client that ever joined got packets: {peers:?}"
    );
    let bytes: usize = serial.iter().map(|s| s.bytes.len()).sum();
    assert_eq!(
        (serial.len(), bytes, digest(&serial)),
        (PIN_PACKETS, PIN_BYTES, PIN_DIGEST),
        "the serial encode's packets changed"
    );
}

/// Every worker count sends exactly the serial bytes, per client per tick (`0` is the compute
/// pool's thread count), with join pacing off and with the default pacing.
#[test]
fn parallel_encode_matches_serial_byte_for_byte() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    for pacing in [JoinPacing::OFF, JoinPacing::default()] {
        for seed in [0x00e1_c0de_u64, 7, 0x0bad_5eed] {
            let (serial, _, deflated) = trace(seed, None, pacing);
            // High-entropy bodies do not shrink. Deflate level 0 never deflates; level 1
            // declines here and the cap is what can still change the bytes.
            if pacing.deflate_level == 0 {
                assert_eq!(deflated, 0, "seed {seed:#x}, {pacing:?}");
            }
            for threads in [0, 1, 2, 3, 4, 8] {
                let (parallel, _, _) = trace(seed, Some(threads), pacing);
                assert!(
                    first_difference(&serial, &parallel).is_none(),
                    "seed {seed:#x}, {threads} threads, {pacing:?}: {}",
                    first_difference(&serial, &parallel).unwrap_or_default()
                );
            }
        }
    }
}

/// Identical records deflate during the join, and every worker count sends the serial bytes.
#[test]
fn a_redundant_join_deflates_and_matches_parallel() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    let (serial, deflated) = redundant_trace(None);
    assert!(deflated > 0, "the repeated records did not deflate ({deflated})");
    for threads in [0, 1, 2, 3, 8] {
        let (parallel, again) = redundant_trace(Some(threads));
        assert_eq!(again, deflated, "{threads} threads");
        assert!(
            first_difference(&serial, &parallel).is_none(),
            "{threads} threads: {}",
            first_difference(&serial, &parallel).unwrap_or_default()
        );
    }
}

/// One client, eighty copies of one still record, no loss. Returns the packets and how many
/// joining packets deflate shrank.
fn redundant_trace(workers: Option<usize>) -> (Vec<Sent>, u64) {
    let mut settings = config();
    // One send can hold a full packet, so the join snapshot is large enough to shrink.
    settings.rate = 64_000;
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), settings).expect("replication");
    rep.set_join_pacing(JoinPacing::default()).expect("pacing");
    if let Some(workers) = workers {
        rep.set_send_workers(workers);
    }
    let mut world = World {
        bodies: BTreeMap::new(),
        next_key: 0,
        time_s: 0.0,
    };
    let body = Body {
        center: Vec3::ZERO,
        radius: 0.0,
        phase: 0.0,
        omega: 0.0,
        class: 1,
        state: 0,
        hp: 100,
    };
    for _ in 0..80 {
        let key = world.next_key;
        world.next_key += 1;
        world.bodies.insert(key, body);
    }
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("viewpoints");
    let mut interp: ExternalInterpolator<u32> =
        ExternalInterpolator::new(schema(), InterpolatorConfig::default());
    let mut out = Vec::new();
    let mut packets = Vec::new();
    for tick in 1..=40 {
        world.time_s = tick as f32 / 60.0;
        for (key, body) in &world.bodies {
            rep.upsert(*key, world.position(body), body.class)
                .expect("upsert");
        }
        packets.clear();
        match workers {
            None => rep.send_tick(NetTick(tick), &world, &mut packets),
            Some(_) => rep.send_tick_parallel(NetTick(tick), &world, &mut packets),
        }
        .expect("send");
        for packet in packets.drain(..) {
            out.push(Sent {
                tick,
                peer: packet.peer.0,
                seq: packet.seq.0,
                bytes: packet.bytes.clone(),
            });
            interp.receive(&packet.bytes).expect("a delivered packet decodes");
        }
        interp.advance(1.0);
        if let Some(ack) = interp.ack() {
            rep.ack(peer, ack).expect("ack");
        }
    }
    let deflated = rep.stats().clients.iter().map(|c| c.join.deflated_packets).sum();
    (out, deflated)
}

const PIN_PACKETS: usize = 2056;
const PIN_BYTES: usize = 1_144_786;
const PIN_DIGEST: u64 = 2_078_636_567_617_499_197;

/// A positive encode budget still sends the serial bytes (ADR-16441): the budget counts jobs, it
/// does not drop them.
#[test]
fn a_positive_encode_budget_keeps_the_serial_bytes() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    let (serial, _, _) = trace(7, Some(4), JoinPacing::OFF);
    let (budgeted, _, _) = trace_budget(7, Some(4), JoinPacing::OFF, 1);
    assert!(
        first_difference(&serial, &budgeted).is_none(),
        "{}",
        first_difference(&serial, &budgeted).unwrap_or_default()
    );
}
