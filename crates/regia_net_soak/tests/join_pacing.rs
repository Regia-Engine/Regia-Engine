// SPDX-License-Identifier: MPL-2.0
//! Join pacing of [`ExternalReplication`] (ADR-16369) on lossy, delayed links.
//!
//! A static map of 6,000 entities with 40 movers, every entity relevant to every client, sent at
//! 60 Hz. The static props repeat sixteen layouts, so a full snapshot's bit stream repeats and
//! raw deflate shrinks it. Each scenario joins clients at set ticks and records every packet; a
//! client counts as having its first state on the first tick its interpolator holds every entity
//! relevant to it.
//!
//! - The cap: at a rate and packet count that let a send burst well past it (256 KB/s, eight
//!   datagrams per send), the bytes a joining client gets in any sliding second stay at or below
//!   [`DEFAULT_JOIN_CAP_BYTES_PER_S`], for one joiner, two at once and a late joiner beside
//!   clients already in; with pacing off the same run passes the cap, so the bound is real.
//! - Time to first state: at the default rate (where the cap does not bind) pacing reaches the
//!   first state no later than pacing off, whose packets are the encoder's without pacing
//!   (`ext_encode_identity` pins them).
//! - The state: after the movers stop, every client's applied world is the same with deflate on
//!   and off, entity by entity and field by field.
//!
//! Its own test binary, so it builds on the ECS-free `regia_net` core with
//! `--no-default-features`.

use std::collections::{BTreeMap, VecDeque};

use glam::{Quat, Vec3};
use regia_net::external_replication::{
    DEFAULT_JOIN_CAP_BYTES_PER_S, ExternalAck, ExternalClass, ExternalConfig, ExternalInterpolator,
    ExternalJoinStats, ExternalPacket, ExternalReplication, ExternalSource, InterpolatorConfig, JoinPacing,
};
use regia_net::interest::RelevanceShape;
use regia_net::{FieldDef, FieldKind, FieldValue, NetTick, PeerId, SnapshotSchema};

/// Ticks in one second (the cap's sliding window).
const SECOND: u32 = 60;
/// Entities on the map; the first [`MOVERS`] move until [`Scenario::stop`].
const ENTITIES: u32 = 6_000;
const MOVERS: u32 = 40;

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
        FieldDef::new("kind", FieldKind::Enum { variants: 12 }),
        FieldDef::new("hp", FieldKind::I32),
    ])
    .expect("schema")
}

fn config(rate: u32) -> ExternalConfig {
    ExternalConfig {
        tick_hz: 60.0,
        send_every_ticks: 2,
        rate,
        max_packet_bytes: 1200,
        cell_m: 128.0,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::World,
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    }
}

/// One map entity: where it stands (or orbits), its yaw, kind and hit points.
struct Body {
    at: Vec3,
    yaw: f32,
    kind: u32,
    hp: i32,
}

/// The map outside the ECS: buildings and props stand still, a few units move.
struct World {
    bodies: Vec<Body>,
    time_s: f32,
    moving: bool,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let bodies = (0..ENTITIES)
            .map(|key| {
                if key < MOVERS {
                    Body {
                        at: Vec3::new(
                            (rng.unit() * 2.0 - 1.0) * 1500.0,
                            rng.unit() * 20.0,
                            (rng.unit() * 2.0 - 1.0) * 1500.0,
                        ),
                        yaw: rng.below(4) as f32 * std::f32::consts::FRAC_PI_2,
                        kind: rng.below(12),
                        hp: if rng.below(4) == 0 {
                            rng.below(1000) as i32
                        } else {
                            1000
                        },
                    }
                } else {
                    // Sixteen layouts, repeated across the static map. Identical records
                    // repeat in the bit stream, so raw deflate of a full snapshot is smaller.
                    let slot = (key - MOVERS) % 16;
                    let col = slot % 4;
                    let row = slot / 4;
                    Body {
                        at: Vec3::new(col as f32 * 96.0 - 144.0, 0.0, row as f32 * 96.0 - 144.0),
                        yaw: col as f32 * std::f32::consts::FRAC_PI_2,
                        kind: slot % 12,
                        hp: 1000,
                    }
                }
            })
            .collect();
        Self {
            bodies,
            time_s: 0.0,
            moving: true,
        }
    }

    fn state(&self, key: u32) -> Option<(Vec3, f32)> {
        let b = self.bodies.get(key as usize)?;
        if key < MOVERS && self.moving {
            let a = self.time_s * 0.4 + key as f32;
            Some((b.at + Vec3::new(a.cos() * 25.0, 0.0, a.sin() * 25.0), a))
        } else {
            // A stopped mover goes back to its spot: the same last state on every run.
            Some((b.at, b.yaw))
        }
    }

    fn push(&self, rep: &mut ExternalReplication<u32>) {
        for key in 0..ENTITIES {
            if let Some((pos, _)) = self.state(key) {
                rep.upsert(key, pos, 0).expect("upsert");
            }
        }
    }
}

impl ExternalSource<u32> for World {
    fn priority(&self, key: u32, _client: PeerId, _distance: Option<f32>) -> f32 {
        if key < MOVERS { 4.0 } else { 1.0 }
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let (Some(b), Some((pos, yaw))) = (self.bodies.get(key as usize), self.state(key)) else {
            return;
        };
        out.push(FieldValue::Vec3(pos));
        out.push(FieldValue::Quat(Quat::from_rotation_y(yaw)));
        out.push(FieldValue::Enum(b.kind));
        out.push(FieldValue::I32(b.hp));
    }
}

/// One client's link: 3 ticks down, 2 up, 1 % of packets and of acknowledgements lost.
struct Link {
    rng: Rng,
    interp: ExternalInterpolator<u32>,
    down: VecDeque<(u32, Vec<u8>)>,
    up: VecDeque<(u32, ExternalAck)>,
    /// `(tick, wire bytes)` of every send while the client was joining.
    joining_sends: Vec<(u32, u32)>,
    joined_at: u32,
    first_state: Option<u32>,
}

/// Who joins when, and how the run is sent.
struct Scenario {
    /// `(join tick, peer)`.
    joins: &'static [(u32, u32)],
    rate: u32,
    multi: bool,
    /// The tick the movers stop.
    stop: u32,
    ticks: u32,
}

/// What a client saw.
#[derive(Debug)]
struct Seen {
    /// The most bytes of joining sends in one sliding second, from the packets.
    busiest_second: u32,
    /// Ticks from joining to holding every relevant entity.
    first_state_ticks: Option<u32>,
    join: ExternalJoinStats,
    /// Every entity's applied state at the end, by key.
    world: BTreeMap<u32, Vec<FieldValue>>,
}

fn run(s: &Scenario, pacing: JoinPacing) -> BTreeMap<u32, Seen> {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), config(s.rate)).expect("replication");
    rep.set_join_pacing(pacing).expect("pacing");
    let mut world = World::new(0x6a01_9ace);
    let mut links: BTreeMap<PeerId, Link> = BTreeMap::new();
    let mut packets: Vec<ExternalPacket> = Vec::new();
    for tick in 1..=s.ticks {
        world.time_s = tick as f32 / 60.0;
        world.moving = tick < s.stop;
        for &(at, peer) in s.joins {
            if at == tick {
                let peer = PeerId(peer);
                rep.add_client(peer).expect("add client");
                rep.set_multi_datagram(peer, s.multi).expect("multi");
                links.insert(
                    peer,
                    Link {
                        rng: Rng::new(u64::from(peer.0) * 31 + 7),
                        interp: ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
                        down: VecDeque::new(),
                        up: VecDeque::new(),
                        joining_sends: Vec::new(),
                        joined_at: tick,
                        first_state: None,
                    },
                );
            }
        }
        world.push(&mut rep);
        packets.clear();
        rep.send_tick(NetTick(tick), &world, &mut packets).expect("send");
        let mut sent: BTreeMap<PeerId, u32> = BTreeMap::new();
        for p in packets.drain(..) {
            *sent.entry(p.peer).or_default() += p.bytes.len() as u32;
            let Some(link) = links.get_mut(&p.peer) else {
                panic!("a packet for an unknown client");
            };
            if link.rng.below(100) >= 1 {
                link.down.push_back((tick + 3, p.bytes));
            }
        }
        for (peer, bytes) in sent {
            // The window only ends inside a send by timing out, so a client still joining after
            // the send was joining during it.
            if rep.is_joining(peer) == Some(true)
                && let Some(link) = links.get_mut(&peer)
            {
                link.joining_sends.push((tick, bytes));
            }
        }
        for (peer, link) in &mut links {
            while link.down.front().is_some_and(|(at, _)| *at <= tick) {
                if let Some((_, bytes)) = link.down.pop_front() {
                    link.interp.receive(&bytes).expect("a delivered packet decodes");
                }
            }
            link.interp.advance(1.0);
            if let Some(ack) = link.interp.ack()
                && link.rng.below(100) >= 1
            {
                link.up.push_back((tick + 2, ack));
            }
            while link.up.front().is_some_and(|(at, _)| *at <= tick) {
                if let Some((_, ack)) = link.up.pop_front() {
                    rep.ack(*peer, ack).expect("ack");
                }
            }
            // An odd tick sends nothing (`send_every_ticks` is 2), so both sides are empty.
            // That is not the first state: the client must hold every map entity.
            let relevant = rep.relevant(*peer).len();
            if link.first_state.is_none()
                && relevant == ENTITIES as usize
                && link.interp.keys().count() == relevant
            {
                link.first_state = Some(tick - link.joined_at);
            }
        }
    }
    let stats = rep.stats();
    let mut out = BTreeMap::new();
    let mut fields = Vec::new();
    for (peer, link) in links {
        let busiest_second = link
            .joining_sends
            .iter()
            .map(|&(tick, _)| {
                link.joining_sends
                    .iter()
                    .filter(|(at, _)| *at <= tick && tick - *at < SECOND)
                    .map(|(_, bytes)| *bytes)
                    .sum::<u32>()
            })
            .max()
            .unwrap_or(0);
        let join = stats
            .clients
            .iter()
            .find(|c| c.peer == peer.0)
            .expect("client stats")
            .join;
        let mut seen_world = BTreeMap::new();
        for key in link.interp.keys() {
            if link.interp.latest(key, &mut fields).is_some() {
                seen_world.insert(key, fields.clone());
            }
        }
        out.insert(
            peer.0,
            Seen {
                busiest_second,
                first_state_ticks: link.first_state,
                join,
                world: seen_world,
            },
        );
    }
    out
}

const ONE: &[(u32, u32)] = &[(1, 1)];
const TWO: &[(u32, u32)] = &[(1, 1), (1, 2)];
/// Two clients in, then a third joins while they are steady.
const LATE: &[(u32, u32)] = &[(1, 1), (1, 2), (300, 3)];

fn fast(joins: &'static [(u32, u32)]) -> Scenario {
    Scenario {
        joins,
        rate: 256_000,
        multi: true,
        stop: 720,
        ticks: 840,
    }
}

/// The busiest sliding second of every joining client stays at or below the cap: one joiner,
/// two at once, and a late joiner; pacing off passes the cap on the same runs.
#[test]
fn a_joining_client_never_gets_more_than_the_cap_in_any_second() {
    let cap = DEFAULT_JOIN_CAP_BYTES_PER_S;
    for joins in [ONE, TWO, LATE] {
        let s = fast(joins);
        let paced = run(&s, JoinPacing::default());
        let off = run(&s, JoinPacing::OFF);
        for (peer, seen) in &paced {
            assert!(
                seen.busiest_second <= cap,
                "{joins:?} peer {peer}: {} B in one second, cap {cap}",
                seen.busiest_second
            );
            // The replication's own measure is the packets' measure.
            assert_eq!(
                seen.join.busiest_second_bytes, seen.busiest_second,
                "{joins:?} peer {peer}"
            );
            assert!(
                seen.first_state_ticks.is_some(),
                "{joins:?} peer {peer} got its state"
            );
            assert!(!seen.join.joining, "{joins:?} peer {peer}: {:?}", seen.join);
            eprintln!(
                "{joins:?} peer {peer}: busiest {} B/s (off {}), first state {:?} ticks (off {:?}), \
                 deflate {:.3} over {} packets",
                seen.busiest_second,
                off[peer].busiest_second,
                seen.first_state_ticks,
                off[peer].first_state_ticks,
                seen.join.deflate_ratio,
                seen.join.packets
            );
        }
        assert!(
            off.values().any(|seen| seen.busiest_second > cap),
            "{joins:?}: the run bursts past the cap without pacing"
        );
    }
}

/// At the default rate the cap does not bind, so pacing changes only deflate, which puts what
/// it saves into more records sooner: every client's first state comes no later than with
/// pacing off.
#[test]
fn time_to_first_state_is_no_later_than_without_pacing() {
    for joins in [ONE, TWO, LATE] {
        let s = Scenario {
            joins,
            rate: ExternalConfig::default().rate,
            multi: true,
            stop: 900,
            ticks: 1000,
        };
        let paced = run(&s, JoinPacing::default());
        let off = run(&s, JoinPacing::OFF);
        for (peer, seen) in &paced {
            let (on, base) = (seen.first_state_ticks, off[peer].first_state_ticks);
            eprintln!("{joins:?} peer {peer}: first state {on:?} ticks, off {base:?}");
            let (Some(on), Some(base)) = (on, base) else {
                panic!("{joins:?} peer {peer}: no first state ({on:?}, off {base:?})");
            };
            assert!(on <= base, "{joins:?} peer {peer}: {on} ticks, off {base}");
            assert!(
                seen.join.deflated_packets > 0,
                "{joins:?} peer {peer}: {:?}",
                seen.join
            );
        }
    }
}

/// Deflate is transport only: once the movers stop and the links drain, every client's applied
/// world equals the run without deflate, entity by entity and field by field.
#[test]
fn deflate_leaves_every_applied_state_identical() {
    let s = fast(LATE);
    let deflated = run(&s, JoinPacing::default());
    let raw = run(
        &s,
        JoinPacing {
            deflate_level: 0,
            ..JoinPacing::default()
        },
    );
    for (peer, seen) in &deflated {
        assert!(seen.join.deflated_packets > 0, "peer {peer}: {:?}", seen.join);
        assert_eq!(raw[peer].join.deflated_packets, 0);
        assert_eq!(seen.world.len(), ENTITIES as usize, "peer {peer} holds the map");
        assert!(
            seen.world == raw[peer].world,
            "peer {peer}: the applied worlds differ"
        );
    }
}
