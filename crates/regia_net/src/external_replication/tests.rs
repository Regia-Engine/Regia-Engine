// SPDX-License-Identifier: MPL-2.0
//! Tests of the external replication (spec 120 § 8.6, ADR-8186). They are lib unit tests on
//! purpose: `cargo test -p regia_net --no-default-features --lib external_replication` runs them
//! with no ECS crate in the build (the crate's dev-dependencies hold none either).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;

use glam::{Quat, Vec3};

use super::*;
use crate::conditioner::{ConditionerConfig, NetConditioner};
use crate::snapshot_delta::{EntitySnapshot, FieldDef, FieldKind, SnapshotDecoder};

const POS: usize = 0;
const STATE: usize = 2;

fn schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-4096.0),
                max: Vec3::splat(4096.0),
                bits: 21,
            },
        ),
        FieldDef::new(
            "heading",
            FieldKind::Float {
                min: -std::f32::consts::PI,
                max: std::f32::consts::PI,
                bits: 12,
            },
        ),
        FieldDef::new("state", FieldKind::U8),
    ])
    .expect("schema")
}

/// The bad-wifi profile of the net-soak harness (spec 120 § 15.1): 8 ms + 0-30 ms jitter, 1 %
/// loss, 1 % reorder up to 30 ms, 0.5 % duplicates; one conditioner per direction per client.
fn bad_wifi(seed: u64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        loss: 0.01,
        duplicate: 0.005,
        reorder: 0.01,
        reorder_max_ms: 30,
        delay_ms: 8,
        jitter_ms: 30,
        ..Default::default()
    }
}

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
}

/// A game sim outside the ECS: entities orbiting their own centers.
struct Sim {
    /// key -> (center, orbit radius, phase, state)
    entities: BTreeMap<u32, (Vec3, f32, f32, u8)>,
    time_s: f32,
    /// A key the game ranks above everything else (the priority-function test).
    hot: Option<u32>,
}

impl Sim {
    fn new(seed: u64, count: u32, half_extent: f32) -> Self {
        let mut rng = Rng::new(seed);
        let mut entities = BTreeMap::new();
        for key in 0..count {
            let center = Vec3::new(
                (rng.unit() * 2.0 - 1.0) * half_extent,
                0.0,
                (rng.unit() * 2.0 - 1.0) * half_extent,
            );
            entities.insert(
                key,
                (center, 2.0 + (key % 7) as f32, rng.unit() * 6.0, (key % 5) as u8),
            );
        }
        Self {
            entities,
            time_s: 0.0,
            hot: None,
        }
    }

    fn position(&self, key: u32) -> Vec3 {
        let Some((center, r, phase, _)) = self.entities.get(&key) else {
            return Vec3::ZERO;
        };
        let a = phase + self.time_s * 0.1;
        *center + Vec3::new(a.cos() * r, 0.0, a.sin() * r)
    }

    fn heading(&self, key: u32) -> f32 {
        let phase = self.entities.get(&key).map_or(0.0, |e| e.2);
        let a = phase + self.time_s * 0.1;
        (a.sin()).atan2(a.cos())
    }

    fn push_all(&self, rep: &mut ExternalReplication<u32>) {
        for key in self.entities.keys() {
            rep.upsert(*key, self.position(*key), 0).expect("upsert");
        }
    }
}

impl ExternalSource<u32> for Sim {
    fn priority(&self, key: u32, _client: PeerId, _distance: Option<f32>) -> f32 {
        if self.hot == Some(key) { 1000.0 } else { 1.0 }
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let state = self.entities.get(&key).map_or(0, |e| e.3);
        out.push(FieldValue::Vec3(self.position(key)));
        out.push(FieldValue::F32(self.heading(key)));
        out.push(FieldValue::U8(state));
    }
}

fn now_ms(tick: u32) -> u64 {
    u64::from(tick) * 50 / 3
}

fn addr() -> SocketAddr {
    "127.0.0.1:9".parse().expect("addr")
}

/// The partner game shape of spec 120 § 8.6 (ADR-8186 acceptance): 2,000 entities of a sim outside the ECS,
/// 16 clients, every link on bad-wifi both ways (seeded, virtual time). Checks: every packet within
/// the client's byte budget and the sum within `sends × rate / send_hz` (the carry never adds
/// bytes); far entities at their tier rate (2 Hz: at most one record per 30 ticks), mid ones every
/// third send, near ones nearly every send; after the sim stops, every client converges to exactly
/// the entities relevant to it, at the server's quantized state, interpolated and decoded.
#[test]
fn two_thousand_entities_sixteen_clients_on_bad_wifi_converge_within_budget_and_tiers() {
    const CLIENTS: u32 = 16;
    const MOVE_UNTIL: u32 = 960;
    const END: u32 = 1200;
    const WINDOW: (u32, u32) = (360, 960);
    let config = ExternalConfig {
        tick_hz: 60.0,
        send_every_ticks: 2,
        rate: 32_000,
        max_packet_bytes: 1200,
        cell_m: 100.0,
        baseline_capacity: 64,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius: 800.0,
                hysteresis: 0.1,
            },
            priority: 1.0,
            rate_tiers: Some(RateTiers::default()),
            max_interval_ticks: None,
        }],
        budget_order: ExternalBudgetOrder::Priority,
    };
    let send_hz = 30.0;
    let per_send = f64::from(config.rate) / send_hz;
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config.clone()).expect("new");
    let mut sim = Sim::new(5, 2000, 2000.0);
    sim.push_all(&mut rep);
    let mut clients = Vec::new();
    for c in 0..CLIENTS {
        let peer = PeerId(c + 1);
        rep.add_client(peer).expect("client");
        let vp = Vec3::new(
            -1500.0 + 1000.0 * (c % 4) as f32,
            0.0,
            -1500.0 + 1000.0 * (c / 4) as f32,
        );
        rep.set_viewpoints(peer, &[vp]).expect("viewpoint");
        clients.push((
            peer,
            NetConditioner::new(bad_wifi(100 + u64::from(c))),
            NetConditioner::new(bad_wifi(200 + u64::from(c))),
            ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default()),
            // A tap fed the same delivered packets: which records the client applied.
            SnapshotDecoder::new(schema()),
        ));
    }
    let mut sent_bytes: HashMap<PeerId, (u64, u32)> = HashMap::new();
    let mut max_packet = 0usize;
    // (peer, key) -> (always in the tier during the window, records in the window, sends held)
    let mut window: HashMap<(u32, u32), ([bool; 3], u32, u32)> = HashMap::new();
    let mut packets = Vec::new();
    let mut inbox: HashMap<PeerId, Vec<Vec<u8>>> = HashMap::new();
    let mut next_key = 10_000u32;
    for tick in 1..=END {
        if tick <= MOVE_UNTIL {
            sim.time_s = tick as f32 / 60.0;
            // Churn: a despawn and a spawn every 30 ticks.
            if tick.is_multiple_of(30) {
                let gone = (tick / 30) * 37 % 2000;
                if sim.entities.remove(&gone).is_some() {
                    rep.remove(gone);
                }
                let mut rng = Rng::new(u64::from(tick));
                let center = Vec3::new(rng.unit() * 3000.0 - 1500.0, 0.0, rng.unit() * 3000.0 - 1500.0);
                sim.entities.insert(next_key, (center, 3.0, 0.0, 1));
                next_key += 1;
            }
            sim.push_all(&mut rep);
        }
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        let in_window = (WINDOW.0..WINDOW.1).contains(&tick);
        if tick.is_multiple_of(2) {
            for (peer, ..) in &clients {
                sent_bytes.entry(*peer).or_default().1 += 1;
                if in_window {
                    for key in rep.relevant(*peer) {
                        let tier = rep.tier_of(*peer, key).expect("held");
                        let e = window.entry((peer.0, key)).or_insert(([true; 3], 0, 0));
                        e.2 += 1;
                        for (t, always) in e.0.iter_mut().enumerate() {
                            *always &= t == tier as usize;
                        }
                    }
                }
            }
        }
        for packet in packets.drain(..) {
            let Some((_, down, ..)) = clients.iter_mut().find(|c| c.0 == packet.peer) else {
                panic!("packet for an unknown client");
            };
            let s = sent_bytes.entry(packet.peer).or_default();
            s.0 += packet.bytes.len() as u64;
            max_packet = max_packet.max(packet.bytes.len());
            // What the link passes at once arrives this tick; what it holds arrives on its release tick.
            let passed = down.process(packet.bytes, addr(), now_ms(tick));
            inbox
                .entry(packet.peer)
                .or_default()
                .extend(passed.into_iter().map(|(b, _)| b));
        }
        // Deliver what each link releases now, and the acks back.
        for (peer, down, up, interp, tap) in &mut clients {
            let mut arrived = inbox.remove(peer).unwrap_or_default();
            arrived.extend(down.release_due(now_ms(tick)).into_iter().map(|(b, _)| b));
            for bytes in arrived {
                interp.receive(&bytes).expect("a delivered packet decodes");
                let applied = tap
                    .decode(&bytes)
                    .expect("the tap decodes what the client decodes");
                if in_window {
                    // Updates applied (a late packet applies none). Spawns are not counted: a
                    // spawn is never held back by a tier.
                    for id in &applied.updated {
                        if let Some(e) = window.get_mut(&(peer.0, id.0)) {
                            e.1 += 1;
                        }
                    }
                }
            }
            interp.advance(1.0);
            if let Some(ack) = interp.ack() {
                let mut acks = up.process(ack.to_bytes().to_vec(), addr(), now_ms(tick));
                acks.extend(up.release_due(now_ms(tick)));
                for (bytes, _) in acks {
                    let ack = ExternalAck::from_bytes(&bytes).expect("16 bytes");
                    rep.ack(*peer, ack).expect("ack");
                }
            }
        }
    }

    // Budget held per client: the sum never exceeds sends × per-send rate, a packet never the cap.
    assert!(
        max_packet <= config.max_packet_bytes,
        "a packet of {max_packet} bytes"
    );
    for (peer, (bytes, sends)) in &sent_bytes {
        let allowed = f64::from(*sends) * per_send;
        assert!(
            *bytes as f64 <= allowed,
            "{peer:?} sent {bytes} bytes in {sends} sends, budget {allowed:.0}"
        );
        let c = rep.counters(*peer).expect("counters");
        assert!(
            c.omitted > 0,
            "{peer:?}: the budget never bound (the fill should be budget-limited)"
        );
        assert!(c.tier_held > 0, "{peer:?}: the tiers never held an update back");
    }

    // Tier rates over the 600-tick window (300 sends): far <= one record per 30 ticks (2 Hz),
    // mid <= one per 6 ticks (every third send), near nearly every send.
    let sends_in_window = (WINDOW.1 - WINDOW.0) / 2;
    let mut per_tier: [(u32, u64); 3] = [(0, 0); 3];
    for ((peer, key), (always, count, held)) in &window {
        for (t, a) in always.iter().enumerate() {
            // Only entities the client held, in this one tier, at every send of the window.
            if !*a || *held != sends_in_window {
                continue;
            }
            let bound = match t {
                0 => sends_in_window + 1,
                1 => sends_in_window / 3 + 1,
                _ => (WINDOW.1 - WINDOW.0) / 30 + 1,
            };
            assert!(
                *count <= bound,
                "client {peer} key {key} in tier {t} the whole window: {count} records, bound {bound}"
            );
            per_tier[t].0 += 1;
            per_tier[t].1 += u64::from(*count);
        }
    }
    let mean = |t: usize| per_tier[t].1 as f64 / f64::from(per_tier[t].0.max(1));
    assert!(per_tier[2].0 > 100, "far entities observed: {}", per_tier[2].0);
    assert!(
        per_tier[1].0 > 100 && per_tier[0].0 > 10,
        "tiers observed: {per_tier:?}"
    );
    let far_expected = f64::from((WINDOW.1 - WINDOW.0) / 30);
    assert!(
        mean(2) >= 0.9 * far_expected,
        "far entities averaged {:.1} records in the window, their tier rate gives {far_expected}",
        mean(2)
    );
    assert!(
        mean(1) >= 0.9 * f64::from(sends_in_window / 3),
        "mid mean {:.1}",
        mean(1)
    );
    assert!(
        mean(0) >= 0.9 * f64::from(sends_in_window),
        "near mean {:.1}",
        mean(0)
    );

    // Convergence: every client holds exactly its relevant set at the server's quantized state.
    let schema = schema();
    for (peer, _, _, interp, _) in &clients {
        let keys = rep.relevant(*peer);
        assert!(keys.len() > 50, "{peer:?} holds {} entities", keys.len());
        let mut expected = WorldSnapshot::new(
            keys.iter()
                .map(|k| {
                    let mut f = Vec::new();
                    sim.record(*k, &mut f);
                    EntitySnapshot::new(k.net_id(), f)
                })
                .collect(),
        );
        expected = schema.quantize_snapshot(&expected).expect("quantize");
        expected.entities.sort_by_key(|e| e.id);
        let held: Vec<u32> = interp.keys().collect();
        assert_eq!(
            held, keys,
            "{peer:?}: the client's entity set differs from its relevant set"
        );
        let mut latest = Vec::new();
        for e in &expected.entities {
            let key = u32::from_net_id(e.id).expect("key");
            assert!(
                interp.latest(key, &mut latest).is_some(),
                "{peer:?}: no state for {key}"
            );
            assert_eq!(
                latest,
                e.fields,
                "{peer:?}: entity {key} differs from the server's (tier {:?})",
                rep.tier_of(*peer, key)
            );
        }
        let mut out = Vec::new();
        for e in &expected.entities {
            let key = u32::from_net_id(e.id).expect("key");
            assert!(interp.sample(key, &mut out), "{peer:?}: no track for {key}");
            assert_eq!(out, e.fields, "{peer:?}: interpolated {key} has not settled");
        }
    }
    // After the sim stopped, nothing is re-sent: the last second carries no updates.
    for (peer, ..) in &clients {
        let c = rep.counters(*peer).expect("counters");
        assert!(
            c.last_bytes < 40,
            "{peer:?}: a still world still costs {} bytes per packet",
            c.last_bytes
        );
    }
}

fn one_class(radius: f32, hysteresis: f32) -> ExternalConfig {
    ExternalConfig {
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial { radius, hysteresis },
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    }
}

/// Runs `ticks` lossless ticks from `from`, acking every packet at once.
fn run_clean(
    rep: &mut ExternalReplication<u32>,
    sim: &Sim,
    clients: &mut [(PeerId, ExternalInterpolator<u32>)],
    from: u32,
    ticks: u32,
) {
    let mut packets = Vec::new();
    for tick in from..from + ticks {
        packets.clear();
        rep.send_tick(NetTick(tick), sim, &mut packets).expect("send");
        for p in &packets {
            if let Some((_, interp)) = clients.iter_mut().find(|c| c.0 == p.peer) {
                interp.receive(&p.bytes).expect("decode");
                interp.advance(1.0);
                if let Some(ack) = interp.ack() {
                    rep.ack(p.peer, ack).expect("ack");
                }
            }
        }
    }
}

/// The relevance rule is the ECS path's: enter at the radius, leave beyond `radius × (1 + h)`;
/// a client that loses an entity gets a remove record.
#[test]
fn hysteresis_keeps_an_entity_until_the_widened_radius() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(100.0, 0.2)).expect("new");
    let mut sim = Sim::new(1, 0, 0.0);
    sim.entities.insert(7, (Vec3::new(150.0, 0.0, 0.0), 0.0, 0.0, 0));
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    let at = |sim: &mut Sim, rep: &mut ExternalReplication<u32>, x: f32| {
        sim.entities.insert(7, (Vec3::new(x, 0.0, 0.0), 0.0, 0.0, 0));
        rep.upsert(7, Vec3::new(x, 0.0, 0.0), 0).expect("upsert");
    };
    at(&mut sim, &mut rep, 150.0);
    run_clean(&mut rep, &sim, &mut clients, 1, 3);
    assert!(rep.relevant(peer).is_empty(), "outside the radius");
    at(&mut sim, &mut rep, 99.0);
    run_clean(&mut rep, &sim, &mut clients, 4, 3);
    assert_eq!(rep.relevant(peer), vec![7]);
    assert_eq!(clients[0].1.keys().collect::<Vec<_>>(), vec![7]);
    at(&mut sim, &mut rep, 115.0);
    run_clean(&mut rep, &sim, &mut clients, 7, 3);
    assert_eq!(rep.relevant(peer), vec![7], "held inside radius × 1.2");
    at(&mut sim, &mut rep, 121.0);
    run_clean(&mut rep, &sim, &mut clients, 10, 3);
    assert!(rep.relevant(peer).is_empty(), "dropped beyond radius × 1.2");
    assert_eq!(clients[0].1.keys().count(), 0, "the client got the remove");
    assert!(clients[0].1.current().is_some_and(|w| w.is_empty()));
}

/// The budget is `min(project rate, declared rate, allowance)`, floored at `MIN_CLIENT_RATE`.
#[test]
fn the_allowance_and_the_declared_rate_lower_the_budget() {
    let mut config = one_class(5000.0, 0.1);
    config.rate = 20_000;
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    // About 55 KB of spawn records: more than any of the four budgets moves in 2 s.
    let sim = Sim::new(3, 5000, 1000.0);
    sim.push_all(&mut rep);
    for peer in [PeerId(1), PeerId(2), PeerId(3), PeerId(4)] {
        rep.add_client(peer).expect("client");
        rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    }
    rep.set_declared_rate(PeerId(2), Some(9_000)).expect("rate");
    rep.set_allowance(PeerId(3), Some(6_000)).expect("allowance");
    rep.set_allowance(PeerId(4), Some(10)).expect("allowance");
    let mut clients: Vec<_> = (1..=4)
        .map(|p| {
            (
                PeerId(p),
                ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
            )
        })
        .collect();
    run_clean(&mut rep, &sim, &mut clients, 1, 120);
    let bytes = |p: u32| rep.counters(PeerId(p)).expect("counters").bytes as f64;
    // 120 ticks at 60 Hz = 2 s: each client moves at most 2 s of its rate, and at least 75 % of it.
    for (p, rate) in [
        (1, 20_000.0),
        (2, 9_000.0),
        (3, 6_000.0),
        (4, f64::from(MIN_CLIENT_RATE)),
    ] {
        assert!(
            bytes(p) <= 2.0 * rate && bytes(p) > 1.5 * rate,
            "client {p}: {} bytes in 2 s at {rate} B/s",
            bytes(p)
        );
    }
    let stats = rep.stats();
    let rates: Vec<u32> = stats.clients.iter().map(|c| c.rate).collect();
    assert_eq!(rates, vec![20_000, 9_000, 6_000, MIN_CLIENT_RATE]);
}

/// Under a tight budget the game's priority function decides what goes first.
#[test]
fn the_game_priority_orders_packing_under_a_tight_budget() {
    let mut config = one_class(5000.0, 0.1);
    config.rate = MIN_CLIENT_RATE;
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    let mut sim = Sim::new(9, 1000, 500.0);
    sim.hot = Some(777);
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    let mut packets = Vec::new();
    rep.send_tick(NetTick(1), &sim, &mut packets).expect("send");
    assert_eq!(packets.len(), 1);
    let got = interp.receive(&packets[0].bytes).expect("decode");
    assert!(
        got.added > 0 && got.added < 1000,
        "budget-limited first packet: {got:?}"
    );
    assert!(
        interp.keys().any(|k| k == 777),
        "the game's hot entity went in the first packet"
    );
}

/// A removed key reaches the client as a remove; its slot is reused by a new key without
/// inheriting any per-client state.
#[test]
fn a_removed_entity_is_removed_on_the_client_and_its_slot_reused_cleanly() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let mut sim = Sim::new(4, 10, 50.0);
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    run_clean(&mut rep, &sim, &mut clients, 1, 4);
    assert_eq!(clients[0].1.keys().count(), 10);
    assert!(rep.remove(3));
    assert!(!rep.remove(3), "already gone");
    sim.entities.remove(&3);
    sim.entities
        .insert(500, (Vec3::new(10.0, 0.0, 10.0), 1.0, 0.0, 4));
    sim.push_all(&mut rep);
    assert_eq!(rep.entity_count(), 10);
    run_clean(&mut rep, &sim, &mut clients, 5, 4);
    let keys: Vec<u32> = clients[0].1.keys().collect();
    assert!(!keys.contains(&3) && keys.contains(&500), "{keys:?}");
    let mut out = Vec::new();
    assert!(clients[0].1.sample(500, &mut out));
    assert_eq!(out[STATE], FieldValue::U8(4));
}

/// An entity added in a packet whose acknowledgment has not reached the server, then removed,
/// gets no remove record: the next delta is against the older baseline, which never held it. The
/// codec's shown world drops it, and the interpolator drops its track on that complete packet.
#[test]
fn an_entity_removed_before_its_add_is_acked_leaves_the_interpolator() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let mut sim = Sim::new(4, 10, 50.0);
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    run_clean(&mut rep, &sim, &mut clients, 1, 4);
    assert_eq!(clients[0].1.keys().count(), 10);

    // Tick 5 adds entity 500; the packet arrives, its acknowledgment does not.
    sim.entities
        .insert(500, (Vec3::new(10.0, 0.0, 10.0), 1.0, 0.0, 4));
    sim.push_all(&mut rep);
    let mut packets = Vec::new();
    rep.send_tick(NetTick(5), &sim, &mut packets).expect("send");
    let interp = &mut clients[0].1;
    for p in &packets {
        let got = interp.receive(&p.bytes).expect("decode");
        assert_eq!(got.added, 1, "{got:?}");
    }
    assert!(interp.keys().any(|k| k == 500));

    // Entity 500 is removed before that acknowledgment arrives.
    assert!(rep.remove(500));
    sim.entities.remove(&500);
    packets.clear();
    rep.send_tick(NetTick(6), &sim, &mut packets).expect("send");
    assert_eq!(packets.len(), 1);
    for p in &packets {
        let got = interp.receive(&p.bytes).expect("decode");
        assert_eq!(got.removed, 1, "{got:?}");
    }
    assert!(
        interp
            .current()
            .is_some_and(|w| w.entities.iter().all(|e| e.id != NetId(500))),
        "the codec's shown world lacks it"
    );
    let keys: Vec<u32> = interp.keys().collect();
    assert_eq!(keys.len(), 10, "{keys:?}");
    assert!(!keys.contains(&500), "the interpolator still tracks it: {keys:?}");
}

/// A world-relevant class reaches a client that has no viewpoint; a spatial one does not.
#[test]
fn world_relevant_entities_reach_a_client_without_a_viewpoint() {
    let config = ExternalConfig {
        classes: vec![
            ExternalClass::default(),
            ExternalClass {
                relevance: RelevanceShape::World,
                ..ExternalClass::default()
            },
        ],
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    let sim = Sim::new(2, 4, 10.0);
    rep.upsert(0, sim.position(0), 0).expect("spatial");
    rep.upsert(1, sim.position(1), 1).expect("world");
    assert_eq!(
        rep.upsert(2, Vec3::ZERO, 2),
        Err(ExternalError::UnknownClass { class: 2, count: 2 })
    );
    assert_eq!(
        rep.upsert(2, Vec3::NAN, 0).map_err(|e| e.code()),
        Err("bad_position")
    );
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    run_clean(&mut rep, &sim, &mut clients, 1, 2);
    assert_eq!(rep.relevant(peer), vec![1]);
    // Moving it to the spatial class makes it leave.
    rep.upsert(1, sim.position(1), 0).expect("reclass");
    run_clean(&mut rep, &sim, &mut clients, 3, 2);
    assert!(rep.relevant(peer).is_empty());
    assert_eq!(
        rep.stats().band_radii_m,
        vec![300.0],
        "the spatial class's band in the shared grid"
    );
}

/// A forced refresh (`max_interval_ticks`) overrides the rate tier: a far entity still gets a
/// record every `max_interval_ticks`.
#[test]
fn a_forced_refresh_overrides_the_tier() {
    let config = ExternalConfig {
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius: 2000.0,
                hysteresis: 0.1,
            },
            rate_tiers: Some(RateTiers {
                far_hz: 0.5,
                ..RateTiers::default()
            }),
            max_interval_ticks: Some(20),
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    let mut sim = Sim::new(1, 0, 0.0);
    sim.entities.insert(1, (Vec3::new(1000.0, 0.0, 0.0), 5.0, 0.0, 0));
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut tap = SnapshotDecoder::new(schema());
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    let mut packets = Vec::new();
    let mut records = 0;
    for tick in 1..=240u32 {
        sim.time_s = tick as f32 / 6.0;
        sim.push_all(&mut rep);
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        for p in &packets {
            let d = tap.decode(&p.bytes).expect("decode");
            records += d.updated.len() + d.added.len();
            interp.receive(&p.bytes).expect("decode");
            if let Some(ack) = interp.ack() {
                rep.ack(peer, ack).expect("ack");
            }
        }
    }
    assert_eq!(rep.tier_of(peer, 1), Some(RateTier::Far));
    // 0.5 Hz alone gives 2 records in 4 s; the 20-tick refresh gives 12.
    assert!((11..=13).contains(&records), "{records} records in 240 ticks");
}

/// Old or unknown acks are ignored and counted; an unknown client is an error with a code.
#[test]
fn stale_and_unknown_acks_are_ignored() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let sim = Sim::new(4, 10, 50.0);
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    assert_eq!(
        rep.add_client(peer).map_err(|e| e.code()),
        Err("duplicate_client")
    );
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut packets = Vec::new();
    for tick in 1..=3 {
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
    }
    let ack = |s: u32| ExternalAck {
        baseline: Seq(s),
        applied: Seq(s),
        applied_bits: 0,
    };
    rep.ack(peer, ack(2)).expect("ack");
    rep.ack(peer, ack(1)).expect("older");
    rep.ack(peer, ack(999)).expect("never sent");
    let c = rep.counters(peer).expect("counters");
    assert_eq!((c.acks, c.stale_acks), (1, 2));
    assert_eq!(rep.stats().clients[0].ack, Some(2));
    assert_eq!(
        rep.ack(PeerId(9), ack(1)).map_err(|e| e.code()),
        Err("unknown_client")
    );
    let bytes = ack(7).to_bytes();
    assert_eq!(ExternalAck::from_bytes(&bytes), Some(ack(7)));
    assert_eq!(ExternalAck::from_bytes(&bytes[..15]), None);
    assert!(rep.remove_client(peer));
    assert_eq!(rep.clients().count(), 0);
}

/// Settings out of range are refused with `invalid_config`.
#[test]
fn bad_settings_are_refused() {
    for config in [
        ExternalConfig {
            send_every_ticks: 0,
            ..ExternalConfig::default()
        },
        ExternalConfig {
            rate: 10,
            ..ExternalConfig::default()
        },
        one_class(-1.0, 0.1),
        ExternalConfig {
            classes: vec![ExternalClass {
                rate_tiers: Some(RateTiers {
                    mid_every: 0,
                    ..RateTiers::default()
                }),
                ..ExternalClass::default()
            }],
            ..ExternalConfig::default()
        },
    ] {
        let err = ExternalReplication::<u32>::new(schema(), config).expect_err("refused");
        assert_eq!(err.code(), "invalid_config", "{err}");
    }
}

/// The interpolator blends floats, vectors and rotations between the two samples around
/// playback, steps the other fields, never moves playback backward and holds after the last
/// sample.
#[test]
fn the_interpolator_blends_between_samples_and_never_goes_back() {
    let rot_schema = SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-100.0),
                max: Vec3::splat(100.0),
                bits: 24,
            },
        ),
        FieldDef::new("rot", FieldKind::QuatSmallestThree { bits: 14 }),
        FieldDef::new("state", FieldKind::U8),
    ])
    .expect("schema");
    let mut enc = SnapshotEncoder::new(rot_schema.clone());
    let mut interp = ExternalInterpolator::<u32>::new(
        rot_schema,
        InterpolatorConfig {
            delay_ticks: 10.0,
            ..InterpolatorConfig::default()
        },
    );
    let world = |x: f32, angle: f32, state: u8| {
        WorldSnapshot::new(vec![EntitySnapshot::new(
            NetId(5),
            vec![
                FieldValue::Vec3(Vec3::new(x, 0.0, 0.0)),
                FieldValue::Quat(Quat::from_rotation_y(angle)),
                FieldValue::U8(state),
            ],
        )])
    };
    let p1 = enc
        .encode(NetTick(100), &world(0.0, 0.0, 1), None, 4096)
        .expect("p1");
    interp.receive(&p1).expect("p1");
    let p2 = enc
        .encode(
            NetTick(110),
            &world(10.0, 1.0, 2),
            interp.ack().map(|a| a.baseline),
            4096,
        )
        .expect("p2");
    interp.receive(&p2).expect("p2");
    // First advance: playback = newest - delay = 100.
    interp.advance(1.0);
    assert_eq!(interp.playback_tick(), Some(100.0));
    for _ in 0..5 {
        interp.advance(1.0);
    }
    let t = interp.playback_tick().expect("playback");
    assert!(t > 100.0 && t < 110.0, "{t}");
    let mut out = Vec::new();
    assert!(interp.sample(5, &mut out));
    let s = ((t - 100.0) / 10.0) as f32;
    let FieldValue::Vec3(p) = out[POS] else {
        panic!("vec3")
    };
    assert!((p.x - 10.0 * s).abs() < 0.01, "{p} at {s}");
    let FieldValue::Quat(q) = out[1] else {
        panic!("quat")
    };
    assert!(q.angle_between(Quat::from_rotation_y(s)) < 0.01, "{q:?} at {s}");
    assert_eq!(
        out[STATE],
        FieldValue::U8(1),
        "a step field takes the older sample"
    );
    // A late packet (older tick) changes nothing.
    let before = interp.playback_tick();
    let late = interp.receive(&p1).expect("duplicate decodes");
    assert!(late.late);
    interp.advance(0.0);
    assert!(interp.playback_tick() >= before);
    // Far past the newest sample, playback holds at newest + max_ahead and shows the last state.
    for _ in 0..100 {
        interp.advance(1.0);
    }
    assert!(interp.playback_tick().expect("t") <= 112.0);
    assert!(interp.sample(5, &mut out));
    assert_eq!(out[STATE], FieldValue::U8(2));
    assert!(!interp.sample(6, &mut out) && out.is_empty());
    assert_eq!(
        interp.receive(&[1, 2, 3]).map_err(|e| e.code()),
        Err("decode_failed")
    );
    assert_eq!(interp.counters().decode_errors, 1);
}

/// The receipt window: applied, in flight (too recent to judge) and lost packets, across a
/// shift of more than one word and the 64-packet bitfield of an ack.
#[test]
fn receipts_tell_applied_in_flight_and_lost_packets() {
    let mut r = Receipts::default();
    assert_eq!(r.delivery(Seq(1)), Delivery::InFlight);
    r.take(&ExternalAck {
        baseline: Seq(10),
        applied: Seq(10),
        applied_bits: 0b1011, // 9, 8 and 6 applied; 7 missing
    });
    assert_eq!(r.delivery(Seq(10)), Delivery::Applied);
    assert_eq!(r.delivery(Seq(9)), Delivery::Applied);
    assert_eq!(r.delivery(Seq(7)), Delivery::Lost);
    assert_eq!(r.delivery(Seq(6)), Delivery::Applied);
    assert_eq!(r.delivery(Seq(11)), Delivery::InFlight);
    r.set(12);
    assert_eq!(
        r.delivery(Seq(11)),
        Delivery::InFlight,
        "one behind the newest: maybe reordered"
    );
    r.set(150);
    assert_eq!(
        r.delivery(Seq(12)),
        Delivery::Applied,
        "kept across a two-word shift"
    );
    assert_eq!(r.delivery(Seq(7)), Delivery::Lost);
    r.set(11);
    assert_eq!(
        r.delivery(Seq(11)),
        Delivery::Applied,
        "a late receipt still counts"
    );
    r.set(150 + 300);
    assert_eq!(r.delivery(Seq(12)), Delivery::Lost, "out of the window");
    // Wrap-around of the sequence space.
    let mut w = Receipts::default();
    w.set(u32::MAX - 1);
    w.set(2);
    assert_eq!(w.delivery(Seq(u32::MAX - 1)), Delivery::Applied);
    assert_eq!(w.delivery(Seq(u32::MAX)), Delivery::Lost);
}

/// A record whose packet is lost is sent again once the client's ack shows the gap; a still
/// entity whose state the client applied costs nothing afterwards.
#[test]
fn a_lost_record_is_sent_again_and_a_still_entity_costs_nothing() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let mut sim = Sim::new(1, 0, 0.0);
    sim.entities.insert(1, (Vec3::new(10.0, 0.0, 0.0), 4.0, 0.0, 0));
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    let mut packets = Vec::new();
    let mut lost = 0;
    for tick in 1..=60u32 {
        // Moves until tick 20, then stands still.
        if tick <= 20 {
            sim.time_s = tick as f32;
        }
        sim.push_all(&mut rep);
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        for p in &packets {
            // The packet with the last change is lost.
            if tick == 20 {
                lost += 1;
                continue;
            }
            interp.receive(&p.bytes).expect("decode");
            if let Some(ack) = interp.ack() {
                rep.ack(peer, ack).expect("ack");
            }
        }
    }
    assert_eq!(lost, 1);
    let mut want = Vec::new();
    sim.record(1, &mut want);
    let want = WorldSnapshot::new(vec![EntitySnapshot::new(NetId(1), want)]);
    let want = schema().quantize_snapshot(&want).expect("quantize");
    let mut got = Vec::new();
    assert!(interp.latest(1, &mut got).is_some());
    assert_eq!(got, want.entities[0].fields, "the lost change was sent again");
    let c = rep.counters(peer).expect("counters");
    assert!(
        c.last_bytes < 20,
        "a still, applied entity costs {} bytes per packet",
        c.last_bytes
    );
}

/// A seeded run for the stats tests: `count` entities of [`Sim`] on a 1,500 m square, `clients`
/// clients on bad-wifi both ways (seeded, virtual time), `ticks` ticks at 60 Hz with a send every
/// second tick and a budget that binds (the 4,096 B/s floor: about 136 bytes per send).
fn seeded_stats_run(seed: u64, count: u32, clients: u32, ticks: u32) -> ExternalReplication<u32> {
    let config = ExternalConfig {
        send_every_ticks: 2,
        rate: MIN_CLIENT_RATE,
        cell_m: 100.0,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius: 600.0,
                hysteresis: 0.1,
            },
            rate_tiers: Some(RateTiers::default()),
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    let mut sim = Sim::new(seed, count, 1500.0);
    sim.push_all(&mut rep);
    let mut links = Vec::new();
    for c in 0..clients {
        let peer = PeerId(c + 1);
        rep.add_client(peer).expect("client");
        let vp = Vec3::new(
            -900.0 + 600.0 * (c % 4) as f32,
            0.0,
            -900.0 + 600.0 * (c / 4) as f32,
        );
        rep.set_viewpoints(peer, &[vp]).expect("viewpoint");
        links.push((
            peer,
            NetConditioner::new(bad_wifi(seed ^ (100 + u64::from(c)))),
            NetConditioner::new(bad_wifi(seed ^ (200 + u64::from(c)))),
            ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default()),
        ));
    }
    let mut packets = Vec::new();
    let mut inbox: HashMap<PeerId, Vec<Vec<u8>>> = HashMap::new();
    for tick in 1..=ticks {
        sim.time_s = tick as f32 / 60.0;
        sim.push_all(&mut rep);
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        for packet in packets.drain(..) {
            let Some((_, down, ..)) = links.iter_mut().find(|l| l.0 == packet.peer) else {
                panic!("packet for an unknown client");
            };
            let passed = down.process(packet.bytes, addr(), now_ms(tick));
            inbox
                .entry(packet.peer)
                .or_default()
                .extend(passed.into_iter().map(|(b, _)| b));
        }
        for (peer, down, up, interp) in &mut links {
            let mut arrived = inbox.remove(peer).unwrap_or_default();
            arrived.extend(down.release_due(now_ms(tick)).into_iter().map(|(b, _)| b));
            for bytes in arrived {
                interp.receive(&bytes).expect("a delivered packet decodes");
            }
            interp.advance(1.0);
            if let Some(ack) = interp.ack() {
                let mut acks = up.process(ack.to_bytes().to_vec(), addr(), now_ms(tick));
                acks.extend(up.release_due(now_ms(tick)));
                for (bytes, _) in acks {
                    let ack = ExternalAck::from_bytes(&bytes).expect("16 bytes");
                    rep.ack(*peer, ack).expect("ack");
                }
            }
        }
    }
    rep
}

/// `NetExternalStats` (KI-NT-012): after a seeded run, the published entry holds exactly what
/// `ExternalReplication::stats()` returns, with the tick and the publish count; a later publish
/// replaces it; at most `MAX_LABELS` labels are kept (an existing one still refreshes) and a
/// removed label is gone.
#[test]
fn net_external_stats_holds_what_stats_returns_after_a_seeded_run() {
    let mut rep = seeded_stats_run(0x5eed, 300, 6, 240);
    let want = rep.stats();
    // The run did something worth reading: packets, acks, records, a binding budget.
    assert_eq!(want.clients.len(), 6);
    assert_eq!(want.entities, 300);
    for c in &want.clients {
        assert!(
            c.counters.packets > 0 && c.counters.acks > 0 && c.counters.records > 0,
            "{c:?}"
        );
        assert!(c.ack.is_some(), "{c:?}");
    }
    assert!(
        want.clients.iter().any(|c| c.counters.omitted > 0),
        "the budget never bound"
    );

    let mut published = NetExternalStats::default();
    assert!(published.is_empty());
    assert!(rep.publish_stats("world", NetTick(240), &mut published));
    let entry = published.get("world").expect("published");
    assert_eq!(entry.tick, 240);
    assert_eq!(entry.publishes, 1);
    assert_eq!(entry.stats, want, "the resource holds stats() as it was");

    // A later publish replaces the snapshot and counts.
    rep.remove(0);
    rep.remove_client(PeerId(6));
    let later = rep.stats();
    assert_ne!(later, want);
    assert!(rep.publish_stats("world", NetTick(300), &mut published));
    let entry = published.get("world").expect("published");
    assert_eq!((entry.tick, entry.publishes), (300, 2));
    assert_eq!(entry.stats, later);
    assert_eq!(entry.stats.entities, 299);
    assert_eq!(entry.stats.clients.len(), 5);

    // The label cap: new labels past it are refused, existing ones still refresh.
    for i in 1..NetExternalStats::MAX_LABELS {
        assert!(published.publish(&format!("extra-{i:02}"), NetTick(1), later.clone()));
    }
    assert_eq!(published.len(), NetExternalStats::MAX_LABELS);
    assert!(!published.publish("one-too-many", NetTick(1), later.clone()));
    assert!(published.get("one-too-many").is_none());
    assert!(published.publish("world", NetTick(301), later.clone()));
    assert_eq!(published.get("world").map(|e| e.publishes), Some(3));
    assert!(published.remove("extra-01"));
    assert!(!published.remove("extra-01"));
    assert!(published.publish("one-too-many", NetTick(2), later));
    let labels: Vec<&str> = published.entries().keys().map(String::as_str).collect();
    assert_eq!(labels.first().copied(), Some("extra-02"), "{labels:?}");
    assert!(labels.contains(&"one-too-many") && labels.contains(&"world"));
}

/// The same seed gives the same stats (the agent test compares against a rerun).
#[test]
fn a_seeded_stats_run_is_deterministic() {
    let a = seeded_stats_run(7, 120, 3, 120).stats();
    let b = seeded_stats_run(7, 120, 3, 120).stats();
    assert_eq!(a, b);
    let c = seeded_stats_run(8, 120, 3, 120).stats();
    assert_ne!(a, c, "another seed changes the run");
}

/// One call into a source, in the order the replication made it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Call {
    Priority(u32, PeerId, Option<u32>),
    Record(u32),
}

/// A source that is not `Sync` (it logs into a `RefCell`): the send tick must call it from the
/// calling thread only, in the same order for the serial send and any worker count.
struct Logged<'a> {
    sim: &'a Sim,
    log: std::cell::RefCell<Vec<Call>>,
    /// A key whose record is one field short (the bad-record test).
    short: Option<u32>,
}

impl<'a> Logged<'a> {
    fn new(sim: &'a Sim) -> Self {
        Self {
            sim,
            log: std::cell::RefCell::new(Vec::new()),
            short: None,
        }
    }

    fn priority(&self, key: u32, client: PeerId, distance: Option<f32>) -> f32 {
        self.log
            .borrow_mut()
            .push(Call::Priority(key, client, distance.map(f32::to_bits)));
        self.sim.priority(key, client, distance)
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        self.log.borrow_mut().push(Call::Record(key));
        self.sim.record(key, out);
        if self.short == Some(key) {
            out.pop();
        }
    }
}

impl ExternalSource<u32> for Logged<'_> {
    fn priority(&self, key: u32, client: PeerId, distance: Option<f32>) -> f32 {
        Logged::priority(self, key, client, distance)
    }
    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        Logged::record(self, key, out);
    }
}

/// A key type where two keys share one wire id (a game bug the send tick must report).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Twin(u32);

/// The key that maps onto key 0's wire id.
const TWIN: u32 = 9_000;

impl ExternalKey for Twin {
    fn net_id(self) -> NetId {
        NetId(if self.0 == TWIN { 0 } else { self.0 })
    }
    fn from_net_id(id: NetId) -> Option<Self> {
        Some(Self(id.0))
    }
}

impl ExternalSource<Twin> for Logged<'_> {
    fn priority(&self, key: Twin, client: PeerId, distance: Option<f32>) -> f32 {
        Logged::priority(self, key.0, client, distance)
    }
    fn record(&self, key: Twin, out: &mut Vec<FieldValue>) {
        Logged::record(self, key.0, out);
    }
}

/// What one threaded run gives: the source calls, every tick's packets and result, the counters.
type Trace = (
    Vec<Call>,
    Vec<(Vec<ExternalPacket>, Result<(), ExternalError>)>,
    Vec<Option<ExternalClientCounters>>,
);

/// Seven clients over 300 orbiting entities (some world-relevant, some removed and re-added), run
/// for `ticks` lossless ticks, sent by [`ExternalReplication::send_tick`] (`workers` `None`) or by
/// [`ExternalReplication::send_tick_parallel`] on that many workers. `twin` adds a second key on key 0's
/// wire id at tick 6; `short` makes one key's record a field short. The twin and the short key sit
/// where clients 3, 4 and 5 see them, so clients 1 and 2 are sent before the failing one.
fn threaded_trace(workers: Option<usize>, ticks: u32, twin: bool, short: Option<u32>) -> Trace {
    let config = ExternalConfig {
        classes: vec![
            ExternalClass {
                relevance: RelevanceShape::Spatial {
                    radius: 70.0,
                    hysteresis: 0.15,
                },
                ..ExternalClass::default()
            },
            ExternalClass {
                relevance: RelevanceShape::World,
                ..ExternalClass::default()
            },
        ],
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<Twin> = ExternalReplication::new(schema(), config).expect("new");
    if let Some(w) = workers {
        rep.set_send_workers(w);
    }
    let mut sim = Sim::new(0x5eed, 300, 150.0);
    sim.hot = Some(17);
    let peers: Vec<PeerId> = (1..=7).map(PeerId).collect();
    for (i, peer) in peers.iter().enumerate() {
        rep.add_client(*peer).expect("client");
        let x = (i as f32 - 3.0) * 40.0;
        rep.set_viewpoints(*peer, &[Vec3::new(x, 0.0, 0.0), Vec3::new(-x, 0.0, 30.0)])
            .expect("vp");
    }
    let mut log = Vec::new();
    let mut runs = Vec::new();
    let mut acks: Vec<(PeerId, ExternalInterpolator<Twin>)> = peers
        .iter()
        .map(|p| {
            (
                *p,
                ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
            )
        })
        .collect();
    for tick in 1..=ticks {
        sim.time_s = tick as f32 * 0.5;
        for key in sim.entities.keys() {
            let class = u16::from(key % 23 == 0);
            if short == Some(*key) {
                // Between the viewpoints of clients 3, 4 and 5 (the first failing client is 3).
                rep.upsert(Twin(*key), Vec3::ZERO, 0).expect("short");
            } else if key % 31 == tick % 31 {
                rep.remove(Twin(*key));
            } else {
                rep.upsert(Twin(*key), sim.position(*key), class).expect("upsert");
            }
        }
        if twin && tick == 6 {
            rep.upsert(Twin(TWIN), Vec3::ZERO, 0).expect("twin");
        }
        let mut source = Logged::new(&sim);
        source.short = short;
        let mut packets = Vec::new();
        let result = match workers {
            None => rep.send_tick(NetTick(tick), &source, &mut packets),
            Some(_) => rep.send_tick_parallel(NetTick(tick), &source, &mut packets),
        };
        log.append(&mut source.log.into_inner());
        for p in &packets {
            if let Some((_, interp)) = acks.iter_mut().find(|c| c.0 == p.peer)
                && interp.receive(&p.bytes).is_ok()
            {
                interp.advance(1.0);
                if let Some(ack) = interp.ack() {
                    rep.ack(p.peer, ack).expect("ack");
                }
            }
        }
        runs.push((packets, result));
    }
    let counters = peers.iter().map(|p| rep.counters(*p)).collect();
    (log, runs, counters)
}

/// The relevance and the encode run on worker threads, but the source is called on the calling
/// thread only (a source that is not `Sync` compiles and works) and in the serial order: the same
/// calls, the same packets and the same counters as the serial send for 0 (the pool's count), 1,
/// 2, 3 and 8 workers.
#[test]
fn threads_keep_the_source_call_order_and_the_bytes() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    let serial = threaded_trace(None, 40, false, None);
    assert!(serial.0.len() > 1000, "{} source calls", serial.0.len());
    assert!(serial.1.iter().all(|(_, r)| r.is_ok()));
    assert!(serial.1.iter().all(|(p, _)| p.len() == 7));
    for threads in [0, 1, 2, 3, 8] {
        let run = threaded_trace(Some(threads), 40, false, None);
        assert!(run.0 == serial.0, "{threads} threads: the source calls differ");
        assert!(run.1 == serial.1, "{threads} threads: the packets differ");
        assert_eq!(run.2, serial.2, "{threads} threads: the counters differ");
    }
}

/// A send tick that fails stops where the serial one stops: the same error for the same client,
/// the same packets for the clients before it, the same source calls and the same later ticks.
#[test]
fn a_failing_send_tick_stops_at_the_same_client_for_any_thread_count() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    let twin = threaded_trace(None, 10, true, None);
    let (packets, result) = &twin.1[5];
    let Err(ExternalError::Encode { peer, error }) = result else {
        panic!("tick 6 must fail: {result:?}");
    };
    assert_eq!(*error, SnapshotError::DuplicateEntity(NetId(0)));
    assert_eq!(*peer, PeerId(3));
    let sent: Vec<PeerId> = packets.iter().map(|p| p.peer).collect();
    assert_eq!(
        sent,
        [PeerId(1), PeerId(2)],
        "only the clients before the failing one"
    );
    for threads in [0, 1, 2, 3, 8] {
        let run = threaded_trace(Some(threads), 10, true, None);
        assert!(run.0 == twin.0, "{threads} threads: the source calls differ");
        assert!(run.1 == twin.1, "{threads} threads: the ticks differ");
        assert_eq!(run.2, twin.2, "{threads} threads: the counters differ");
    }
    let short = threaded_trace(None, 6, false, Some(40));
    for (packets, result) in &short.1 {
        let Err(ExternalError::Encode { peer, error }) = result else {
            panic!("a short record must fail: {result:?}");
        };
        assert_eq!(*peer, PeerId(3));
        assert!(
            matches!(
                error,
                SnapshotError::FieldCountMismatch {
                    entity: NetId(40),
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(packets.len(), 2);
    }
    for threads in [1, 2, 3, 8] {
        let run = threaded_trace(Some(threads), 6, false, Some(40));
        assert!(run.0 == short.0, "{threads} threads: the source calls differ");
        assert!(run.1 == short.1, "{threads} threads: the ticks differ");
        assert_eq!(run.2, short.2, "{threads} threads: the counters differ");
    }
}

/// How [`parity_run`] sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendMode {
    Serial,
    Parallel(usize),
}

/// Everything a send changes that a test can read: the packets of every send in order, the
/// final stats, and each client's relevant set with its rate tiers.
type ParityTrace = (
    Vec<ExternalPacket>,
    ExternalStats,
    Vec<Vec<(u32, Option<RateTier>)>>,
);

/// A seeded run over the paths a send takes: spatial relevance with hysteresis and rate tiers, a
/// world class, a binding budget with carry, a game priority that moves, entities removed and
/// re-added, a client joining and one leaving, moving viewpoints and acks over bad-wifi links.
fn parity_run(seed: u64, mode: SendMode) -> ParityTrace {
    parity_run_with(seed, mode, false, ExternalBudgetOrder::Priority)
}

/// [`parity_run`], with `multi` every other client taking several small packets per send.
fn parity_run_with(seed: u64, mode: SendMode, multi: bool, budget_order: ExternalBudgetOrder) -> ParityTrace {
    const COUNT: u32 = 360;
    const CLIENTS: u32 = 9;
    const TICKS: u32 = 240;
    let config = ExternalConfig {
        send_every_ticks: 3,
        rate: if multi { 24_000 } else { 6000 },
        max_packet_bytes: if multi { 400 } else { 4096 },
        cell_m: 100.0,
        classes: vec![
            ExternalClass {
                relevance: RelevanceShape::Spatial {
                    radius: 700.0,
                    hysteresis: 0.1,
                },
                rate_tiers: Some(RateTiers::default()),
                ..ExternalClass::default()
            },
            ExternalClass {
                relevance: RelevanceShape::World,
                max_interval_ticks: Some(30),
                ..ExternalClass::default()
            },
        ],
        budget_order,
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    if let SendMode::Parallel(workers) = mode {
        rep.set_send_workers(workers);
    }
    let mut sim = Sim::new(seed, COUNT, 1500.0);
    let push = |rep: &mut ExternalReplication<u32>, sim: &Sim| {
        for key in sim.entities.keys() {
            rep.upsert(*key, sim.position(*key), u16::from(key % 17 == 0))
                .expect("upsert");
        }
    };
    push(&mut rep, &sim);
    let mut links = Vec::new();
    let link = |c: u32| {
        (
            PeerId(c + 1),
            NetConditioner::new(bad_wifi(seed ^ (100 + u64::from(c)))),
            NetConditioner::new(bad_wifi(seed ^ (200 + u64::from(c)))),
            ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default()),
        )
    };
    for c in 0..CLIENTS - 1 {
        rep.add_client(PeerId(c + 1)).expect("client");
        if multi && c % 2 == 0 {
            rep.set_multi_datagram(PeerId(c + 1), true).expect("client");
        }
        links.push(link(c));
    }
    let mut packets = Vec::new();
    let mut all = Vec::new();
    let mut inbox: HashMap<PeerId, Vec<Vec<u8>>> = HashMap::new();
    for tick in 1..=TICKS {
        sim.time_s = tick as f32 / 60.0;
        sim.hot = Some((tick / 20) % COUNT);
        match tick {
            60 => {
                rep.add_client(PeerId(CLIENTS)).expect("late client");
                links.push(link(CLIENTS - 1));
            }
            90 => {
                rep.remove_client(PeerId(3));
                links.retain(|l| l.0 != PeerId(3));
            }
            100 => {
                for key in (0..COUNT).step_by(11) {
                    sim.entities.remove(&key);
                    rep.remove(key);
                }
            }
            150 => {
                let mut rng = Rng::new(seed ^ 0xadd);
                for key in (0..COUNT).step_by(11) {
                    let center = Vec3::new(rng.unit() * 1000.0 - 500.0, 0.0, rng.unit() * 1000.0 - 500.0);
                    sim.entities.insert(key, (center, 3.0, 0.5, 1));
                }
            }
            _ => {}
        }
        push(&mut rep, &sim);
        for (peer, ..) in &links {
            let c = peer.0 as f32;
            let a = sim.time_s * 0.05 + c;
            let vp = Vec3::new(
                -700.0 + 350.0 * (c % 5.0),
                0.0,
                -700.0 + 350.0 * (c / 5.0).floor(),
            ) + Vec3::new(a.cos(), 0.0, a.sin()) * 200.0;
            rep.set_viewpoints(*peer, &[vp]).expect("viewpoint");
            // Only the deferral order reads these two.
            rep.set_owned(*peer, &[peer.0, peer.0 + 40]).expect("owned");
            rep.set_facing(*peer, Some(Vec3::new(-a.sin(), 0.0, a.cos())))
                .expect("facing");
        }
        packets.clear();
        match mode {
            SendMode::Serial => rep.send_tick(NetTick(tick), &sim, &mut packets),
            SendMode::Parallel(_) => rep.send_tick_parallel(NetTick(tick), &sim, &mut packets),
        }
        .expect("send");
        all.extend(packets.iter().cloned());
        for packet in packets.drain(..) {
            let Some((_, down, ..)) = links.iter_mut().find(|l| l.0 == packet.peer) else {
                panic!("packet for an unknown client");
            };
            let passed = down.process(packet.bytes, addr(), now_ms(tick));
            inbox
                .entry(packet.peer)
                .or_default()
                .extend(passed.into_iter().map(|(b, _)| b));
        }
        for (peer, down, up, interp) in &mut links {
            let mut arrived = inbox.remove(peer).unwrap_or_default();
            arrived.extend(down.release_due(now_ms(tick)).into_iter().map(|(b, _)| b));
            for bytes in arrived {
                interp.receive(&bytes).expect("a delivered packet decodes");
            }
            interp.advance(1.0);
            if let Some(ack) = interp.ack() {
                let mut acks = up.process(ack.to_bytes().to_vec(), addr(), now_ms(tick));
                acks.extend(up.release_due(now_ms(tick)));
                for (bytes, _) in acks {
                    let ack = ExternalAck::from_bytes(&bytes).expect("16 bytes");
                    rep.ack(*peer, ack).expect("ack");
                }
            }
        }
    }
    let relevant = rep
        .clients()
        .collect::<Vec<_>>()
        .into_iter()
        .map(|peer| {
            rep.relevant(peer)
                .into_iter()
                .map(|key| (key, rep.tier_of(peer, key)))
                .collect()
        })
        .collect();
    (all, rep.stats(), relevant)
}

/// The parallel send is the serial send: for 1, 2, 4 and 8 workers the same packets (peer,
/// sequence and every byte, in the same order), counters, stats, relevant sets and rate tiers
/// over a seeded run, and a rerun of the same worker count agrees with itself.
#[test]
fn parallel_send_matches_the_serial_send_for_every_worker_count() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    let (packets, stats, relevant) = parity_run(0x9a7a11e1, SendMode::Serial);
    // The run exercises what it should: many packets, a binding budget, deltas and full packets.
    assert!(packets.len() > 500, "{}", packets.len());
    assert!(
        stats.clients.iter().any(|c| c.counters.omitted > 0),
        "the budget never bound"
    );
    assert!(stats.clients.iter().all(|c| c.counters.acks > 0), "{stats:?}");
    assert!(relevant.iter().all(|r| !r.is_empty()));
    for workers in [1, 2, 4, 8] {
        let parallel = parity_run(0x9a7a11e1, SendMode::Parallel(workers));
        assert_eq!(parallel.0.len(), packets.len(), "{workers} workers: packet count");
        for (i, (a, b)) in packets.iter().zip(&parallel.0).enumerate() {
            assert_eq!(a, b, "{workers} workers: packet {i} differs");
        }
        assert_eq!(parallel.1, stats, "{workers} workers: stats");
        assert_eq!(parallel.2, relevant, "{workers} workers: relevant sets and tiers");
        assert_eq!(
            parity_run(0x9a7a11e1, SendMode::Parallel(workers)),
            parallel,
            "{workers} workers: a rerun"
        );
    }
}

/// The parallel send matches the serial send when some clients take several packets per send
/// (ADR-16291) in the mixed parity run: the same packets in the same order, merged baselines and
/// counters.
#[test]
fn parity_run_with_several_packets_per_send_matches_the_serial_send() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    let serial = parity_run_with(0x9a7a11e1, SendMode::Serial, true, ExternalBudgetOrder::Priority);
    let sum = |f: fn(&ExternalClientCounters) -> u64| -> u64 {
        serial.1.clients.iter().map(|c| f(&c.counters)).sum()
    };
    assert!(sum(|c| c.multi_sends) > 0, "no send carried several packets");
    assert!(sum(|c| c.merged_baselines) > 0, "no baseline was merged");
    for workers in [1, 8] {
        let parallel = parity_run_with(
            0x9a7a11e1,
            SendMode::Parallel(workers),
            true,
            ExternalBudgetOrder::Priority,
        );
        assert_eq!(
            parallel.0.len(),
            serial.0.len(),
            "{workers} workers: packet count"
        );
        assert!(
            parallel == serial,
            "{workers} workers: packets, stats or relevant sets differ"
        );
    }
}

/// The same under the deferral order: one packet per send and several, the parallel send's packets,
/// counters and relevant sets equal the serial send's.
#[test]
fn parallel_send_matches_the_serial_send_under_the_deferral_order() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    let order = ExternalBudgetOrder::Deferral(DeferralOrder {
        max_stale_ticks: 60,
        ..DeferralOrder::default()
    });
    for multi in [false, true] {
        let serial = parity_run_with(0x9a7a11e1, SendMode::Serial, multi, order);
        for tier in 0..5 {
            let sent: u64 = serial.1.clients.iter().map(|c| c.counters.defer_sent[tier]).sum();
            assert!(
                sent > 0,
                "several packets {multi}: no record sent in deferral tier {tier}"
            );
        }
        for workers in [1, 8] {
            let parallel = parity_run_with(0x9a7a11e1, SendMode::Parallel(workers), multi, order);
            assert!(
                parallel == serial,
                "several packets {multi}, {workers} workers: packets, stats or relevant sets differ"
            );
        }
    }
}

/// A source whose record for one key does not match the schema (two fields instead of three).
struct BadRecord<'a> {
    sim: &'a Sim,
    bad: u32,
}

impl ExternalSource<u32> for BadRecord<'_> {
    fn priority(&self, key: u32, client: PeerId, distance: Option<f32>) -> f32 {
        self.sim.priority(key, client, distance)
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        self.sim.record(key, out);
        if key == self.bad {
            out.pop();
        }
    }
}

/// Error parity: when one record does not match the schema, the parallel send returns the same
/// error for the same client as the serial send, the clients before it get the same packets, and
/// the clients after it are left exactly as the serial send leaves them (untouched), for every
/// worker count; the next good send agrees too.
#[test]
fn parallel_send_fails_like_the_serial_send() {
    let config = ExternalConfig {
        send_every_ticks: 1,
        rate: 6000,
        cell_m: 100.0,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius: 300.0,
                hysteresis: 0.0,
            },
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    };
    let sim = Sim::new(5, 200, 1000.0);
    // The bad entity sits near clients 3 and 4 only.
    let bad = 7;
    let at = sim.position(bad);
    let build = |workers: Option<usize>| {
        let mut rep: ExternalReplication<u32> =
            ExternalReplication::new(schema(), config.clone()).expect("new");
        if let Some(w) = workers {
            rep.set_send_workers(w);
        }
        sim.push_all(&mut rep);
        for c in 1..=6u32 {
            rep.add_client(PeerId(c)).expect("client");
            let vp = if c == 3 || c == 4 {
                at + Vec3::new(10.0 * c as f32, 0.0, 0.0)
            } else {
                at + Vec3::new(5000.0, 0.0, 400.0 * c as f32)
            };
            rep.set_viewpoints(PeerId(c), &[vp]).expect("viewpoint");
        }
        rep
    };
    let source = BadRecord { sim: &sim, bad };
    let mut serial = build(None);
    let mut serial_out = Vec::new();
    let serial_err = serial.send_tick(NetTick(1), &source, &mut serial_out);
    let Err(ExternalError::Encode { peer, .. }) = &serial_err else {
        panic!("the serial send should fail: {serial_err:?}");
    };
    assert_eq!(*peer, PeerId(3));
    assert_eq!(serial_out.len(), 2, "clients 1 and 2 were sent");
    assert_eq!(serial.counters(PeerId(4)).map(|c| c.packets), Some(0));
    let serial_failed = serial.stats();
    let mut serial_next = Vec::new();
    serial
        .send_tick(NetTick(2), &sim, &mut serial_next)
        .expect("good send");
    for workers in [1, 2, 4, 8] {
        let mut parallel = build(Some(workers));
        let mut out = Vec::new();
        let err = parallel.send_tick_parallel(NetTick(1), &source, &mut out);
        assert_eq!(err, serial_err, "{workers} workers: error");
        assert_eq!(
            out, serial_out,
            "{workers} workers: packets before the failing client"
        );
        assert_eq!(
            parallel.stats(),
            serial_failed,
            "{workers} workers: state after the failure"
        );
        let mut next = Vec::new();
        parallel
            .send_tick_parallel(NetTick(2), &sim, &mut next)
            .expect("good send");
        assert_eq!(next, serial_next, "{workers} workers: the next send");
        assert_eq!(parallel.stats(), serial.stats(), "{workers} workers: stats after");
    }
}

/// A client that is unknown, or that left, cannot be charged: the call fails and nobody's budget
/// moves. A client added again under the same id starts with no debt. A zero charge does nothing.
#[test]
fn charging_an_unknown_or_departed_client_fails_and_a_returning_client_has_no_debt() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let sim = Sim::new(4, 40, 100.0);
    sim.push_all(&mut rep);
    for peer in [PeerId(1), PeerId(2)] {
        rep.add_client(peer).expect("client");
        rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    }
    assert_eq!(
        rep.charge_bytes(PeerId(9), 500),
        Err(ExternalError::UnknownClient(PeerId(9)))
    );
    rep.charge_bytes(PeerId(1), 0).expect("zero charge");
    for peer in [PeerId(1), PeerId(2)] {
        let c = rep.counters(peer).expect("counters");
        assert_eq!((c.charged_bytes, c.charge_clamped_bytes), (0, 0), "{peer:?}");
    }
    rep.charge_bytes(PeerId(2), 1_000_000).expect("charge");
    assert!(rep.remove_client(PeerId(2)));
    assert_eq!(
        rep.charge_bytes(PeerId(2), 500),
        Err(ExternalError::UnknownClient(PeerId(2)))
    );
    rep.add_client(PeerId(2)).expect("again");
    rep.set_viewpoints(PeerId(2), &[Vec3::ZERO]).expect("vp");
    let mut packets = Vec::new();
    rep.send_tick(NetTick(1), &sim, &mut packets).expect("send");
    let c = rep.counters(PeerId(2)).expect("counters");
    assert_eq!((c.packets, c.budget_skips, c.charged_bytes), (1, 0, 0));
    assert!(packets.iter().any(|p| p.peer == PeerId(2)));
}

/// A charge larger than the whole budget is clamped at `MAX_CHARGE_DEBT_SENDS` sends of budget:
/// the client gets no state packet for exactly that many sends, keeps every entity relevant to it
/// meanwhile (deferred, not culled), and then gets every one of them.
#[test]
fn a_charge_past_the_budget_is_clamped_and_defers_without_culling() {
    let mut config = one_class(5000.0, 0.1);
    config.rate = 6_000; // 100 bytes per send at 60 Hz
    let per_send = 100.0;
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    let sim = Sim::new(6, 50, 200.0);
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    run_clean(&mut rep, &sim, &mut clients, 1, 3);
    let held = rep.relevant(peer);
    assert_eq!(held.len(), 50);
    let before = rep.counters(peer).expect("counters");
    rep.charge_bytes(peer, 100_000).expect("charge");
    let c = rep.counters(peer).expect("counters");
    assert_eq!(c.charged_bytes, 100_000);
    // At most one send of saved budget offsets the charge; the rest past four sends is dropped.
    let clamped = c.charge_clamped_bytes as f64;
    let taken = 100_000.0 - clamped;
    assert!(
        taken >= f64::from(MAX_CHARGE_DEBT_SENDS) * per_send - 1.0
            && taken <= f64::from(MAX_CHARGE_DEBT_SENDS + 1) * per_send + 1.0,
        "taken {taken}"
    );
    let mut packets = Vec::new();
    for tick in 4..4 + MAX_CHARGE_DEBT_SENDS {
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        assert!(packets.is_empty(), "no state packet while in debt (tick {tick})");
        assert_eq!(rep.relevant(peer), held, "deferred, not culled (tick {tick})");
    }
    let c = rep.counters(peer).expect("counters");
    assert_eq!(
        c.budget_skips - before.budget_skips,
        u64::from(MAX_CHARGE_DEBT_SENDS)
    );
    assert_eq!(c.packets, before.packets);
    run_clean(&mut rep, &sim, &mut clients, 4 + MAX_CHARGE_DEBT_SENDS, 200);
    let c = rep.counters(peer).expect("counters");
    assert_eq!(
        c.budget_skips - before.budget_skips,
        u64::from(MAX_CHARGE_DEBT_SENDS)
    );
    assert!(c.packets > before.packets);
    assert_eq!(
        clients[0].1.keys().count(),
        50,
        "every entity arrives once the debt is paid"
    );
}

/// Charges below the clamp come off the client's rate: a client charged 50 bytes a send moves
/// that much less state than an uncharged one, and state plus charges stay within the rate.
#[test]
fn charged_bytes_come_off_the_state_bytes_and_the_rate_holds() {
    let mut config = one_class(5000.0, 0.1);
    config.rate = 12_000; // 200 bytes per send at 60 Hz
    let per_send = 200.0;
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    // Far more spawn records than 2 s of either budget moves.
    let sim = Sim::new(3, 5000, 1000.0);
    sim.push_all(&mut rep);
    for peer in [PeerId(1), PeerId(2)] {
        rep.add_client(peer).expect("client");
        rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    }
    let mut clients: Vec<_> = (1..=2)
        .map(|p| {
            (
                PeerId(p),
                ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
            )
        })
        .collect();
    for tick in 1..=120 {
        rep.charge_bytes(PeerId(1), 50).expect("charge");
        run_clean(&mut rep, &sim, &mut clients, tick, 1);
    }
    let charged = rep.counters(PeerId(1)).expect("counters");
    let free = rep.counters(PeerId(2)).expect("counters");
    assert_eq!((charged.charged_bytes, charged.charge_clamped_bytes), (6_000, 0));
    assert_eq!(charged.budget_skips, 0);
    let total = charged.bytes as f64 + charged.charged_bytes as f64;
    assert!(
        total <= 2.0 * 12_000.0 + per_send,
        "state + charges {total} over 2 s of rate"
    );
    let gap = free.bytes as f64 - charged.bytes as f64;
    assert!(
        (gap - 6_000.0).abs() <= 3.0 * per_send,
        "the uncharged client moved {gap} more state bytes"
    );
}

/// `relevant_clients` names exactly the clients that hold a new entity at that point after the
/// next send: seeded clients with zero, one or two viewpoints, spatial classes of two radii and a
/// world class, points anywhere and on grid-cell edges and at exactly the class radius.
#[test]
fn relevant_clients_matches_the_next_send() {
    let spatial = |radius, hysteresis| ExternalClass {
        relevance: RelevanceShape::Spatial { radius, hysteresis },
        ..ExternalClass::default()
    };
    let config = ExternalConfig {
        cell_m: 64.0,
        rate: 1 << 30,
        max_packet_bytes: 1200,
        classes: vec![
            spatial(100.0, 0.2),
            spatial(250.0, 0.1),
            ExternalClass {
                relevance: RelevanceShape::World,
                ..ExternalClass::default()
            },
        ],
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    let mut rng = Rng::new(41);
    let mut vps: Vec<Vec3> = Vec::new();
    for c in 0..12u32 {
        let peer = PeerId(c + 1);
        rep.add_client(peer).expect("client");
        let here: Vec<Vec3> = (0..c % 3)
            .map(|_| {
                Vec3::new(
                    rng.unit() * 800.0 - 400.0,
                    rng.unit() * 20.0,
                    rng.unit() * 800.0 - 400.0,
                )
            })
            .collect();
        vps.extend(&here);
        rep.set_viewpoints(peer, &here).expect("vp");
    }
    // Background entities so the grid has occupied cells and bands of both radii.
    let mut sim = Sim::new(9, 0, 0.0);
    for key in 0..200u32 {
        let p = Vec3::new(rng.unit() * 1000.0 - 500.0, 0.0, rng.unit() * 1000.0 - 500.0);
        sim.entities.insert(key, (p, 0.0, 0.0, 0));
        rep.upsert(key, p, (key % 2) as u16).expect("upsert");
    }
    let mut packets = Vec::new();
    let mut out = Vec::new();
    let (mut some, mut none) = (0, 0);
    for trial in 0..600u32 {
        let class = (trial % 3) as u16;
        let point = match trial % 4 {
            // On a grid-cell edge.
            0 => Vec3::new(
                64.0 * ((rng.unit() * 16.0) as i32 - 8) as f32,
                0.0,
                rng.unit() * 900.0 - 450.0,
            ),
            // At exactly the class radius from a viewpoint.
            1 if !vps.is_empty() => {
                let vp = vps[(rng.next() % vps.len() as u64) as usize];
                vp + Vec3::new(if class == 0 { 100.0 } else { 250.0 }, 0.0, 0.0)
            }
            _ => Vec3::new(
                rng.unit() * 1000.0 - 500.0,
                rng.unit() * 10.0,
                rng.unit() * 1000.0 - 500.0,
            ),
        };
        rep.relevant_clients(point, class, &mut out)
            .expect("relevant_clients");
        let key = 10_000 + trial;
        sim.entities.insert(key, (point, 0.0, 0.0, 0));
        rep.upsert(key, point, class).expect("upsert");
        packets.clear();
        rep.send_tick(NetTick(trial + 1), &sim, &mut packets)
            .expect("send");
        let got: Vec<PeerId> = (1..=12)
            .map(PeerId)
            .filter(|p| rep.tier_of(*p, key).is_some())
            .collect();
        assert_eq!(out, got, "trial {trial}: point {point} class {class}");
        if out.is_empty() {
            none += 1
        } else {
            some += 1
        }
        rep.remove(key);
        sim.entities.remove(&key);
    }
    assert!(
        some > 100 && none > 100,
        "the table covers both outcomes: {some} {none}"
    );
}

/// A point has no history, so it gets the entry radius; an entity a client already holds keeps
/// the widened one. Bad input is refused and leaves `out` empty.
#[test]
fn relevant_clients_uses_the_entry_radius_and_refuses_bad_input() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(100.0, 0.2)).expect("new");
    let mut sim = Sim::new(1, 0, 0.0);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut out = Vec::new();
    rep.relevant_clients(Vec3::new(99.0, 0.0, 0.0), 0, &mut out)
        .expect("ok");
    assert_eq!(out, vec![peer]);
    rep.relevant_clients(Vec3::new(110.0, 0.0, 0.0), 0, &mut out)
        .expect("ok");
    assert!(out.is_empty(), "beyond the entry radius");
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    sim.entities.insert(7, (Vec3::new(99.0, 0.0, 0.0), 0.0, 0.0, 0));
    rep.upsert(7, Vec3::new(99.0, 0.0, 0.0), 0).expect("upsert");
    run_clean(&mut rep, &sim, &mut clients, 1, 2);
    sim.entities.insert(7, (Vec3::new(110.0, 0.0, 0.0), 0.0, 0.0, 0));
    rep.upsert(7, Vec3::new(110.0, 0.0, 0.0), 0).expect("upsert");
    run_clean(&mut rep, &sim, &mut clients, 3, 2);
    assert_eq!(
        rep.relevant(peer),
        vec![7],
        "a held entity keeps the widened radius"
    );
    rep.relevant_clients(Vec3::new(110.0, 0.0, 0.0), 0, &mut out)
        .expect("ok");
    assert!(out.is_empty(), "a point does not");

    out.push(peer);
    assert_eq!(
        rep.relevant_clients(Vec3::ZERO, 1, &mut out),
        Err(ExternalError::UnknownClass { class: 1, count: 1 })
    );
    assert!(out.is_empty());
    out.push(peer);
    assert_eq!(
        rep.relevant_clients(Vec3::new(f32::NAN, 0.0, 0.0), 0, &mut out),
        Err(ExternalError::BadPosition)
    );
    assert!(out.is_empty());
}

// ---- Multi-datagram sends (ADR-16291) ---------------------------------------------------

/// A config whose per-send budget (48,000 B/s at 30 sends/s: 1,600 bytes) is larger than one
/// packet (600 bytes), so a join needs several packets per send to use it.
fn multi_config(radius: f32, tiers: bool) -> ExternalConfig {
    ExternalConfig {
        send_every_ticks: 2,
        rate: 48_000,
        max_packet_bytes: 600,
        cell_m: 100.0,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius,
                hysteresis: 0.1,
            },
            rate_tiers: tiers.then(RateTiers::default),
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    }
}

/// Whether the client holds exactly its relevant set at the server's quantized state.
fn converged(
    rep: &ExternalReplication<u32>,
    sim: &Sim,
    peer: PeerId,
    interp: &ExternalInterpolator<u32>,
) -> bool {
    let keys = rep.relevant(peer);
    if interp.keys().collect::<Vec<_>>() != keys {
        return false;
    }
    let schema = schema();
    let mut want = Vec::new();
    let mut got = Vec::new();
    keys.iter().all(|&k| {
        want.clear();
        sim.record(k, &mut want);
        let quantized = schema
            .quantize_snapshot(&WorldSnapshot::new(vec![EntitySnapshot::new(
                k.net_id(),
                want.clone(),
            )]))
            .expect("quantize");
        interp.latest(k, &mut got).is_some() && quantized.entities.first().is_some_and(|e| e.fields == got)
    })
}

/// One client with the multi-datagram capability on and one with it off, same world: the multi
/// client's sends carry several packets, each within `max_packet_bytes`, all within the send's
/// budget, and it joins a 3,000-entity world in well under half the sends. Every entity's add goes
/// exactly once on a lossless link: the merged baseline keeps the other packets' adds from being
/// sent again.
#[test]
fn multi_datagram_sends_fill_the_budget_and_join_sooner() {
    let sim = Sim::new(3, 3000, 1000.0);
    let per_send = 48_000.0 / 30.0;
    let mut joined = [None, None];
    for (i, multi) in [false, true].into_iter().enumerate() {
        let mut rep: ExternalReplication<u32> =
            ExternalReplication::new(schema(), multi_config(5000.0, false)).expect("new");
        sim.push_all(&mut rep);
        let peer = PeerId(1);
        rep.add_client(peer).expect("client");
        rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
        rep.set_multi_datagram(peer, multi).expect("multi");
        let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
        let mut packets = Vec::new();
        let mut sends = 0u32;
        for tick in 1..=400u32 {
            packets.clear();
            rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
            if packets.is_empty() {
                continue;
            }
            sends += 1;
            let sum: usize = packets.iter().map(|p| p.bytes.len()).sum();
            assert!(packets.iter().all(|p| p.bytes.len() <= 600), "tick {tick}");
            assert!(
                sum as f64 <= 2.0 * per_send,
                "tick {tick}: {sum} bytes in one send"
            );
            assert!(multi || packets.len() == 1);
            for p in &packets {
                interp.receive(&p.bytes).expect("decode");
            }
            interp.advance(1.0);
            if let Some(ack) = interp.ack() {
                rep.ack(peer, ack).expect("ack");
            }
            if joined[i].is_none() && interp.keys().count() == 3000 {
                joined[i] = Some(sends);
            }
        }
        let c = rep.counters(peer).expect("counters");
        assert!(
            c.bytes as f64 <= f64::from(sends + 1) * per_send,
            "{} bytes",
            c.bytes
        );
        assert_eq!(c.records, 3000, "multi {multi}: every add once");
        assert!(converged(&rep, &sim, peer, &interp), "multi {multi}");
        if multi {
            assert!(c.multi_sends > 0 && c.merged_baselines > 0, "{c:?}");
        } else {
            assert_eq!((c.multi_sends, c.merged_baselines), (0, 0));
        }
    }
    let [Some(single), Some(multi)] = joined else {
        panic!("a client never joined: {joined:?}");
    };
    assert!(
        2 * multi < single,
        "joined after {multi} multi sends vs {single} single sends"
    );
}

/// A send whose records fit one packet is byte-identical with the capability on or off.
#[test]
fn a_send_that_fits_one_packet_is_unchanged_with_multi_datagram_on() {
    let mut sim = Sim::new(7, 20, 200.0);
    let mut reps: Vec<ExternalReplication<u32>> = [false, true]
        .into_iter()
        .map(|multi| {
            let mut rep = ExternalReplication::new(schema(), multi_config(5000.0, true)).expect("new");
            sim.push_all(&mut rep);
            rep.add_client(PeerId(1)).expect("client");
            rep.set_viewpoints(PeerId(1), &[Vec3::ZERO]).expect("vp");
            rep.set_multi_datagram(PeerId(1), multi).expect("multi");
            rep
        })
        .collect();
    let mut interps: Vec<ExternalInterpolator<u32>> = (0..2)
        .map(|_| ExternalInterpolator::new(schema(), InterpolatorConfig::default()))
        .collect();
    for tick in 1..=240u32 {
        sim.time_s = tick as f32 / 6.0;
        let mut sent = Vec::new();
        for (rep, interp) in reps.iter_mut().zip(&mut interps) {
            sim.push_all(rep);
            let mut packets = Vec::new();
            rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
            for p in &packets {
                interp.receive(&p.bytes).expect("decode");
            }
            if let Some(ack) = interp.ack() {
                rep.ack(PeerId(1), ack).expect("ack");
            }
            sent.push(packets.into_iter().map(|p| p.bytes).collect::<Vec<_>>());
        }
        assert_eq!(sent[0], sent[1], "tick {tick}");
    }
    let c = reps[1].counters(PeerId(1)).expect("counters");
    assert_eq!((c.multi_sends, c.merged_baselines), (0, 0));
}

/// Losing one of a send's packets costs only its records: the other packets are merged into the
/// next baseline, the lost records go again once, and nothing else is re-sent.
#[test]
fn a_lost_datagram_resends_only_its_records() {
    let sim = Sim::new(11, 3000, 1000.0);
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), multi_config(5000.0, false)).expect("new");
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    rep.set_multi_datagram(peer, true).expect("multi");
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    // Fed every packet, the dropped one too: how many records the dropped one carried.
    let mut tap = SnapshotDecoder::new(schema());
    let mut packets = Vec::new();
    let mut dropped = None;
    for tick in 1..=400u32 {
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        for (i, p) in packets.iter().enumerate() {
            let d = tap.decode(&p.bytes).expect("tap decode");
            if dropped.is_none() && tick > 10 && packets.len() >= 3 && i == 1 {
                dropped = Some(d.added.len() + d.updated.len() + d.removed.len());
                continue;
            }
            interp.receive(&p.bytes).expect("decode");
        }
        interp.advance(1.0);
        if let Some(ack) = interp.ack() {
            rep.ack(peer, ack).expect("ack");
        }
    }
    let dropped = dropped.expect("a send of three or more packets");
    assert!(dropped > 0);
    assert!(converged(&rep, &sim, peer, &interp), "the client converged");
    let c = rep.counters(peer).expect("counters");
    assert_eq!(
        c.records,
        3000 + dropped as u64,
        "only the lost packet's {dropped} records went twice"
    );
}

/// 900 ticks of a moving world on bad-wifi both ways with the capability on: the sequence runs
/// many times around the baseline rings and the 64-packet ack window, no delivered packet fails
/// to decode, the bytes stay within the rate, and after the world stops the client converges.
#[test]
fn multi_datagram_on_bad_wifi_wraps_the_rings_and_converges() {
    const MOVE_UNTIL: u32 = 900;
    const END: u32 = 1200;
    let mut sim = Sim::new(13, 3000, 1000.0);
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), multi_config(700.0, true)).expect("new");
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    rep.set_multi_datagram(peer, true).expect("multi");
    let mut down = NetConditioner::new(bad_wifi(31));
    let mut up = NetConditioner::new(bad_wifi(32));
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    let mut packets = Vec::new();
    let mut sends = 0u32;
    for tick in 1..=END {
        if tick <= MOVE_UNTIL {
            sim.time_s = tick as f32 / 6.0;
            sim.push_all(&mut rep);
        }
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        sends += u32::from(!packets.is_empty());
        let mut arrived: Vec<Vec<u8>> = Vec::new();
        for p in packets.drain(..) {
            arrived.extend(
                down.process(p.bytes, addr(), now_ms(tick))
                    .into_iter()
                    .map(|(b, _)| b),
            );
        }
        arrived.extend(down.release_due(now_ms(tick)).into_iter().map(|(b, _)| b));
        for bytes in arrived {
            interp.receive(&bytes).expect("a delivered packet decodes");
        }
        interp.advance(1.0);
        if let Some(ack) = interp.ack() {
            let mut acks = up.process(ack.to_bytes().to_vec(), addr(), now_ms(tick));
            acks.extend(up.release_due(now_ms(tick)));
            for (bytes, _) in acks {
                rep.ack(peer, ExternalAck::from_bytes(&bytes).expect("16 bytes"))
                    .expect("ack");
            }
        }
    }
    let c = rep.counters(peer).expect("counters");
    assert!(c.packets > 4 * 64, "{} packets", c.packets);
    assert!(c.multi_sends > 20 && c.merged_baselines > 20, "{c:?}");
    assert!(
        c.bytes as f64 <= f64::from(sends + 1) * 1600.0,
        "{} bytes",
        c.bytes
    );
    assert!(rep.relevant(peer).len() > 100);
    assert!(
        converged(&rep, &sim, peer, &interp),
        "the client converged after the world stopped"
    );
}

/// One run of four clients (three with the multi-datagram capability on, one off) over a moving
/// world on bad-wifi links, sent serially (`None`) or by the parallel send on `workers` workers:
/// every send's packets (peer, sequence, bytes) and the final stats.
fn multi_parity_run(workers: Option<usize>) -> (Vec<Vec<ExternalPacket>>, ExternalStats) {
    let mut sim = Sim::new(17, 2000, 1000.0);
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), multi_config(700.0, true)).expect("new");
    if let Some(w) = workers {
        rep.set_send_workers(w);
    }
    sim.push_all(&mut rep);
    let peers = [PeerId(1), PeerId(2), PeerId(3), PeerId(4)];
    let mut links = Vec::new();
    for (i, peer) in peers.iter().enumerate() {
        rep.add_client(*peer).expect("client");
        let x = (i as f32 - 1.5) * 200.0;
        rep.set_viewpoints(*peer, &[Vec3::new(x, 0.0, 0.0)]).expect("vp");
        rep.set_multi_datagram(*peer, i != 2).expect("multi");
        links.push((
            NetConditioner::new(bad_wifi(40 + 2 * i as u64)),
            NetConditioner::new(bad_wifi(41 + 2 * i as u64)),
            ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default()),
        ));
    }
    let mut sends = Vec::new();
    for tick in 1..=240u32 {
        sim.time_s = tick as f32 / 6.0;
        sim.push_all(&mut rep);
        let mut packets = Vec::new();
        match workers {
            None => rep.send_tick(NetTick(tick), &sim, &mut packets),
            Some(_) => rep.send_tick_parallel(NetTick(tick), &sim, &mut packets),
        }
        .expect("send");
        for (peer, (down, up, interp)) in peers.iter().zip(&mut links) {
            let mut arrived: Vec<Vec<u8>> = Vec::new();
            for p in packets.iter().filter(|p| p.peer == *peer) {
                arrived.extend(
                    down.process(p.bytes.clone(), addr(), now_ms(tick))
                        .into_iter()
                        .map(|(b, _)| b),
                );
            }
            arrived.extend(down.release_due(now_ms(tick)).into_iter().map(|(b, _)| b));
            for bytes in arrived {
                interp.receive(&bytes).expect("a delivered packet decodes");
            }
            interp.advance(1.0);
            if let Some(ack) = interp.ack() {
                let mut acks = up.process(ack.to_bytes().to_vec(), addr(), now_ms(tick));
                acks.extend(up.release_due(now_ms(tick)));
                for (bytes, _) in acks {
                    rep.ack(*peer, ExternalAck::from_bytes(&bytes).expect("16 bytes"))
                        .expect("ack");
                }
            }
        }
        sends.push(packets);
    }
    (sends, rep.stats())
}

/// With several packets per send (ADR-16291) the parallel send still equals the serial one: the
/// same packets (peer, sequence, bytes, in order) on every send and the same counters, merged
/// baselines included, for 0 (the pool's count), 1, 2, 3 and 8 workers.
#[test]
fn parallel_send_matches_the_serial_send_with_several_packets_per_send() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..Default::default()
    });
    let (serial, stats) = multi_parity_run(None);
    assert!(
        stats
            .clients
            .iter()
            .filter(|c| c.peer != 3)
            .all(|c| c.counters.multi_sends > 0 && c.counters.merged_baselines > 0),
        "{stats:?}"
    );
    let single = stats.clients.iter().find(|c| c.peer == 3).expect("peer 3");
    assert_eq!(
        (single.counters.multi_sends, single.counters.merged_baselines),
        (0, 0)
    );
    for workers in [0, 1, 2, 3, 8] {
        let (run, run_stats) = multi_parity_run(Some(workers));
        assert_eq!(run.len(), serial.len());
        for (tick, (a, b)) in serial.iter().zip(&run).enumerate() {
            assert!(a == b, "{workers} workers: send {tick} differs");
        }
        assert_eq!(run_stats, stats, "{workers} workers: stats");
    }
}

/// A schema with a full rotation and a yaw-only heading, for the orientation tests.
fn orient_schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-100.0),
                max: Vec3::splat(100.0),
                bits: 24,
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

/// Feeds one entity's yaw samples at `ticks` (yaw in radians at each) through an encoder into a
/// fresh interpolator with a 10-tick delay.
fn yaw_track(ticks: &[(u32, f32)]) -> ExternalInterpolator<u32> {
    let schema = orient_schema();
    let mut enc = SnapshotEncoder::new(schema.clone());
    let mut interp = ExternalInterpolator::<u32>::new(
        schema,
        InterpolatorConfig {
            delay_ticks: 10.0,
            ..InterpolatorConfig::default()
        },
    );
    for &(tick, yaw) in ticks {
        let world = WorldSnapshot::new(vec![EntitySnapshot::new(
            NetId(5),
            vec![
                FieldValue::Vec3(Vec3::ZERO),
                FieldValue::Quat(Quat::from_rotation_y(yaw)),
                FieldValue::F32(crate::orient::wrap_angle(yaw)),
            ],
        )]);
        let packet = enc
            .encode(NetTick(tick), &world, interp.ack().map(|a| a.baseline), 4096)
            .expect("encode");
        interp.receive(&packet).expect("receive");
    }
    interp
}

fn shown(interp: &ExternalInterpolator<u32>) -> (Quat, f32, f64) {
    let mut out = Vec::new();
    let view = interp.sample_view(5, &mut out).expect("held");
    let (FieldValue::Quat(q), FieldValue::F32(h)) = (out[1], out[2]) else {
        panic!("fields {out:?}")
    };
    (q, h, view)
}

/// A heading crossing ±π between two samples: linear by default (the long way, through 0°), the
/// short way once the field is marked an angle. The rotation field always takes the short arc.
#[test]
fn an_angle_field_blends_across_the_seam_and_the_rotation_stays_unit() {
    let mut interp = yaw_track(&[(100, 170f32.to_radians()), (110, 190f32.to_radians())]);
    for _ in 0..6 {
        interp.advance(1.0);
    }
    let t = interp.playback_tick().expect("playback");
    let s = ((t - 100.0) / 10.0) as f32;
    let want = (170.0 + 20.0 * s).to_radians();
    let (q, linear, view) = shown(&interp);
    assert_eq!(view, t, "blending between samples shows the playback tick");
    assert!((q.length() - 1.0).abs() < 1e-6, "{q:?}");
    assert!(
        q.angle_between(Quat::from_rotation_y(want)) < 2e-3,
        "{q:?} vs {want}"
    );
    // Linear: 170° toward -170° passes through 0° on the way.
    assert!(linear.abs() < 2.0, "the default float blend is linear: {linear}");
    interp.set_angle_fields(&[2]).expect("float field");
    assert_eq!(interp.angle_fields(), vec![2]);
    let (_, heading, _) = shown(&interp);
    let err = crate::orient::wrap_angle(heading - want).abs();
    assert!(err < 1e-3, "{heading} vs {want}");
    // The quaternion and the position are not floats: refused, and the earlier set stays.
    let err = interp.set_angle_fields(&[1]).map_err(|e| e.code());
    assert_eq!(err, Err("invalid_config"));
    assert_eq!(
        interp.set_angle_fields(&[9]).map_err(|e| e.code()),
        Err("invalid_config")
    );
    assert_eq!(interp.angle_fields(), vec![2]);
    interp.set_angle_fields(&[]).expect("clear");
    assert!(interp.angle_fields().is_empty());
}

/// A lost run of packets: the blend spans the gap on the short arc, and once playback passes the
/// newest sample the shown rotation holds it exactly (no drift at the `max_ahead_ticks` cap) and
/// the view tick names that sample's tick, not the playback tick.
#[test]
fn a_loss_gap_blends_on_the_short_arc_and_a_held_sample_reports_its_tick() {
    // Samples every 3 ticks turning 9° per tick; ticks 109..118 lost. The last arc is 90°.
    let mut ticks: Vec<(u32, f32)> = (0..4)
        .map(|i| (100 + 3 * i, (27.0 * i as f32).to_radians()))
        .collect();
    ticks.push((118, (27.0 * 3.0 + 90.0f32).to_radians()));
    let mut interp = yaw_track(&ticks);
    interp.set_angle_fields(&[2]).expect("float field");
    // Playback starts at 108; run it into the gap.
    interp.advance(1.0);
    for _ in 0..5 {
        interp.advance(1.0);
        let t = interp.playback_tick().expect("playback");
        if t <= 109.0 {
            continue;
        }
        let s = ((t - 109.0) / 9.0) as f32;
        let want = (81.0 + 90.0 * s).to_radians();
        let (q, heading, view) = shown(&interp);
        assert_eq!(view, t);
        assert!((q.length() - 1.0).abs() < 1e-6);
        // A normalized blend over a 90° arc runs up to 0.92° off a constant rate, never off the
        // yaw circle and never the long way.
        let off = q.angle_between(Quat::from_rotation_y(want));
        assert!(off < 1.2f32.to_radians(), "{off} at {t}");
        assert!((crate::orient::wrap_angle(heading - want)).abs() < 1e-3);
    }
    let newest = Quat::from_rotation_y((27.0 * 3.0 + 90.0f32).to_radians());
    for _ in 0..60 {
        interp.advance(1.0);
        let (q, _, view) = shown(&interp);
        let t = interp.playback_tick().expect("playback");
        if t >= 118.0 {
            assert_eq!(view, 118.0, "a held sample names its own tick");
            assert!(q.angle_between(newest) < 1e-3, "held rotation drifted: {q:?}");
        }
    }
    assert!(interp.playback_tick().expect("t") <= 120.0);
    // Before the first sample the view is the first sample's tick.
    let mut fresh = yaw_track(&[(200, 0.0)]);
    fresh.advance(0.0);
    assert_eq!(fresh.playback_tick(), Some(190.0));
    let (_, _, view) = shown(&fresh);
    assert_eq!(view, 200.0);
}

#[test]
fn bounded_view_time_keeps_honest_ticks_and_clamps_forged_ones() {
    let limits = ViewTickLimits {
        max_rewind_ticks: 30.0,
        max_hold_ticks: 6.0,
    };
    let at = |t: regia_detsim::history::HitTime| f64::from(t.frac) + t.tick as f64;
    // An honest shot: playback 10 ticks behind, one target held 3 ticks back, one blending.
    assert_eq!(at(bounded_view_time(87.0, 90.25, 100, limits)), 87.0);
    assert_eq!(at(bounded_view_time(90.25, 90.25, 100, limits)), 90.25);
    // A target shown before its first sample leads playback.
    assert_eq!(at(bounded_view_time(93.0, 90.25, 100, limits)), 93.0);
    // A forged view tick per target is held within the hold allowance of the shot's playback.
    assert_eq!(at(bounded_view_time(40.0, 90.25, 100, limits)), 84.25);
    assert_eq!(at(bounded_view_time(99.0, 90.25, 100, limits)), 96.25);
    // A forged playback tick is held inside the rewind window, and the view with it.
    assert_eq!(at(bounded_view_time(10.0, 10.0, 100, limits)), 70.0);
    assert_eq!(at(bounded_view_time(120.0, 120.0, 100, limits)), 100.0);
    // Non-finite input falls back to the playback tick, then to now.
    assert_eq!(at(bounded_view_time(f64::NAN, 95.5, 100, limits)), 95.5);
    assert_eq!(at(bounded_view_time(f64::NAN, f64::INFINITY, 100, limits)), 100.0);
    // Never below tick 0, and a zero, negative or non-finite limit means no slack.
    assert_eq!(at(bounded_view_time(-5.0, -5.0, 3, limits)), 0.0);
    let none = ViewTickLimits {
        max_rewind_ticks: f64::NAN,
        max_hold_ticks: -1.0,
    };
    assert_eq!(at(bounded_view_time(50.0, 60.0, 100, none)), 100.0);
    // A fraction that rounds up to 1.0 in f32 lands on the next tick.
    let t = bounded_view_time(99.999_999_99, 99.999_999_99, 100, limits);
    assert!(t.frac < 1.0);
    assert!((at(t) - 100.0).abs() < 1e-6, "{t:?}");
}

mod deferral;

// ---- Join pacing (ADR-16369) ------------------------------------------------------------

/// Out-of-range join settings are refused by name and leave the current ones in place.
#[test]
fn join_pacing_refuses_out_of_range_settings() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    assert_eq!(rep.join_pacing(), JoinPacing::default());
    assert_eq!(rep.join_pacing().cap_bytes_per_s, DEFAULT_JOIN_CAP_BYTES_PER_S);
    let bad = [
        (
            JoinPacing {
                cap_bytes_per_s: MIN_CLIENT_RATE - 1,
                ..JoinPacing::default()
            },
            "join.cap_bytes_per_s",
        ),
        (
            JoinPacing {
                deflate_level: MAX_DEFLATE_LEVEL + 1,
                ..JoinPacing::default()
            },
            "join.deflate_level",
        ),
        (
            JoinPacing {
                max_window_s: 0.0,
                ..JoinPacing::default()
            },
            "join.max_window_s",
        ),
        (
            JoinPacing {
                max_window_s: f64::NAN,
                ..JoinPacing::default()
            },
            "join.max_window_s",
        ),
        (
            JoinPacing {
                max_window_s: f64::INFINITY,
                ..JoinPacing::default()
            },
            "join.max_window_s",
        ),
    ];
    for (pacing, name) in bad {
        match rep.set_join_pacing(pacing) {
            Err(ExternalError::InvalidConfig { field, .. }) => assert_eq!(field, name),
            other => panic!("{pacing:?}: {other:?}"),
        }
        assert_eq!(rep.join_pacing(), JoinPacing::default(), "unchanged");
    }
    rep.set_join_pacing(JoinPacing::OFF).expect("off");
    assert_eq!(rep.join_pacing(), JoinPacing::OFF);
    let min = JoinPacing {
        cap_bytes_per_s: MIN_CLIENT_RATE,
        deflate_level: MAX_DEFLATE_LEVEL,
        max_window_s: 0.5,
    };
    rep.set_join_pacing(min).expect("bounds are valid");
    assert_eq!(rep.join_pacing(), min);
    assert_eq!(rep.is_joining(PeerId(4)), None, "unknown client");
}

/// A client joins from `add_client` until it acknowledges a packet that carried all of its
/// relevant state; the stats then hold the ticks that took and what deflate saved.
#[test]
fn the_join_window_ends_when_the_first_full_state_is_acknowledged() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(5000.0, 0.1)).expect("new");
    let sim = Sim::new(3, 400, 300.0);
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    assert_eq!(rep.is_joining(peer), Some(true));
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    // 400 records do not fit one packet: the window stays open over the first sends.
    run_clean(&mut rep, &sim, &mut clients, 1, 2);
    assert_eq!(rep.is_joining(peer), Some(true));
    let mut ticks = 2;
    while rep.is_joining(peer) == Some(true) && ticks < 600 {
        run_clean(&mut rep, &sim, &mut clients, ticks + 1, 1);
        ticks += 1;
    }
    assert_eq!(rep.is_joining(peer), Some(false), "the window ended");
    assert_eq!(
        clients[0].1.keys().count(),
        rep.relevant(peer).len(),
        "the client holds its whole relevant set"
    );
    let stats = rep.stats();
    let join = stats.clients[0].join;
    assert!(!join.joining);
    // Sends start at tick 1; the last complete packet went out on or before the last tick run.
    let first_state = join.first_state_ticks.expect("first state ticks");
    assert!(first_state >= 1 && first_state < ticks, "{join:?}");
    assert!(join.packets >= 2, "{join:?}");
    assert!(join.wire_bytes <= join.raw_bytes, "{join:?}");
    assert!(join.deflated_packets <= join.packets, "{join:?}");
    let ratio = join.raw_bytes as f64 / join.wire_bytes as f64;
    assert!((f64::from(join.deflate_ratio) - ratio).abs() < 1e-3, "{join:?}");
    assert_eq!(
        join.packets, stats.clients[0].counters.packets,
        "every packet so far was a joining one"
    );
    // After the window: no more join tallies, and the stats keep the join's numbers.
    run_clean(&mut rep, &sim, &mut clients, ticks + 1, 20);
    let after = rep.stats().clients[0].join;
    assert_eq!(after, join);
}

/// A client whose relevant state never fits a send leaves its join window at `max_window_s`,
/// with no first-state ticks.
#[test]
fn the_join_window_times_out_at_its_longest() {
    let mut config = one_class(5000.0, 0.1);
    config.rate = 8_000;
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    rep.set_join_pacing(JoinPacing {
        max_window_s: 0.25,
        ..JoinPacing::default()
    })
    .expect("pacing");
    let sim = Sim::new(5, 3000, 400.0);
    sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    // 0.25 s at 60 Hz: 15 ticks from the first send (tick 1).
    run_clean(&mut rep, &sim, &mut clients, 1, 15);
    assert_eq!(rep.is_joining(peer), Some(true));
    run_clean(&mut rep, &sim, &mut clients, 16, 1);
    assert_eq!(rep.is_joining(peer), Some(false));
    assert!(
        clients[0].1.keys().count() < rep.relevant(peer).len(),
        "not converged"
    );
    let join = rep.stats().clients[0].join;
    assert_eq!(join.first_state_ticks, None, "{join:?}");
    assert_eq!(
        join.packets, 15,
        "the timed-out send is not a joining one: {join:?}"
    );
}

/// One recorded datagram: peer id, sequence, bytes.
type RecordedDatagram = (u32, u32, Vec<u8>);
/// Datagrams of one send tick.
type RecordedSend = Vec<RecordedDatagram>;

/// The packets of every send under `late`, as `(peer, seq, bytes)`: 200 moving entities, peers
/// 1-4 join at tick 1 with several packets per send, peer 5 at tick 200; at tick 150 the join
/// settings switch from off to `late` (peers 1-4 are past their windows by then).
fn steady_run(late: JoinPacing) -> (Vec<RecordedSend>, ExternalStats) {
    let mut config = multi_config(5000.0, false);
    config.rate = 256_000;
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    rep.set_join_pacing(JoinPacing::OFF).expect("off");
    let mut sim = Sim::new(9, 200, 300.0);
    let mut clients: Vec<(PeerId, ExternalInterpolator<u32>)> = Vec::new();
    let join = |rep: &mut ExternalReplication<u32>,
                clients: &mut Vec<(PeerId, ExternalInterpolator<u32>)>,
                peer: PeerId| {
        rep.add_client(peer).expect("client");
        rep.set_multi_datagram(peer, true).expect("multi");
        rep.set_viewpoints(peer, &[Vec3::splat(peer.0 as f32)])
            .expect("vp");
        clients.push((
            peer,
            ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
        ));
    };
    for p in 1..=4 {
        join(&mut rep, &mut clients, PeerId(p));
    }
    let mut sends = Vec::new();
    let mut packets = Vec::new();
    for tick in 1..=320u32 {
        sim.time_s = tick as f32 / 60.0;
        sim.push_all(&mut rep);
        if tick == 150 {
            for p in 1..=4 {
                assert_eq!(
                    rep.is_joining(PeerId(p)),
                    Some(false),
                    "peer {p} joined by tick 150"
                );
            }
            rep.set_join_pacing(late).expect("late pacing");
        }
        if tick == 200 {
            join(&mut rep, &mut clients, PeerId(5));
        }
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        sends.push(
            packets
                .iter()
                .map(|p| (p.peer.0, p.seq.0, p.bytes.clone()))
                .collect::<Vec<_>>(),
        );
        for p in &packets {
            if let Some((_, interp)) = clients.iter_mut().find(|c| c.0 == p.peer) {
                interp.receive(&p.bytes).expect("decode");
            }
        }
        for (peer, interp) in &mut clients {
            interp.advance(1.0);
            if let Some(ack) = interp.ack() {
                rep.ack(*peer, ack).expect("ack");
            }
        }
    }
    (sends, rep.stats())
}

/// Join pacing never touches a client past its join window: with the default pacing switched on
/// after peers 1-4 joined, their packets equal the run that keeps it off, byte for byte, through
/// peer 5's paced join; peer 5's own packets differ (deflated, capped).
#[test]
fn join_pacing_leaves_clients_past_their_window_byte_identical() {
    let (off, off_stats) = steady_run(JoinPacing::OFF);
    let (on, on_stats) = steady_run(JoinPacing::default());
    assert_eq!(off.len(), on.len());
    let steady = |send: &[RecordedDatagram]| -> Vec<RecordedDatagram> {
        send.iter().filter(|p| p.0 != 5).cloned().collect()
    };
    for (tick, (a, b)) in off.iter().zip(&on).enumerate() {
        assert!(steady(a) == steady(b), "send {} differs for peers 1-4", tick + 1);
    }
    let fifth = |stats: &ExternalStats| -> ExternalJoinStats {
        stats.clients.iter().find(|c| c.peer == 5).expect("peer 5").join
    };
    let (off5, on5) = (fifth(&off_stats), fifth(&on_stats));
    assert_eq!(off5.deflated_packets, 0, "{off5:?}");
    assert!(on5.deflated_packets > 0, "{on5:?}");
    assert!(on5.wire_bytes < on5.raw_bytes, "{on5:?}");
    assert!(
        on5.busiest_second_bytes <= DEFAULT_JOIN_CAP_BYTES_PER_S,
        "{on5:?}"
    );
    assert!(!on5.joining && on5.first_state_ticks.is_some(), "{on5:?}");
    let peer5_bytes = |sends: &[RecordedSend]| -> Vec<Vec<u8>> {
        sends
            .iter()
            .flatten()
            .filter(|p| p.0 == 5)
            .map(|p| p.2.clone())
            .collect()
    };
    assert!(peer5_bytes(&off) != peer5_bytes(&on));
}

/// A record source whose fields the test sets directly.
struct Fixed {
    pos: Vec3,
    heading: f32,
    state: u8,
}

/// Two entities with independent records, so one can move while the other stays put.
struct Pair {
    near: Fixed,
    far: Fixed,
}

impl ExternalSource<u32> for Pair {
    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let src = if key == 1 { &self.near } else { &self.far };
        src.record(key, out);
    }
}

impl ExternalSource<u32> for Fixed {
    fn record(&self, _key: u32, out: &mut Vec<FieldValue>) {
        out.push(FieldValue::Vec3(self.pos));
        out.push(FieldValue::F32(self.heading));
        out.push(FieldValue::U8(self.state));
    }
}

fn ack_packet(rep: &mut ExternalReplication<u32>, peer: PeerId, bytes: &[u8], dec: &mut SnapshotDecoder) {
    let decoded = dec.decode(bytes).expect("decode");
    rep.ack(
        peer,
        ExternalAck {
            baseline: decoded.seq,
            applied: decoded.seq,
            applied_bits: 0,
        },
    )
    .expect("ack");
}

fn packets_of(profile: bool) -> Vec<Vec<u8>> {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    if profile {
        rep.set_byte_profile(Some(64)).expect("profile");
    }
    let mut sim = Sim::new(3, 8, 40.0);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("view");
    let mut dec = SnapshotDecoder::new(schema());
    let mut out = Vec::new();
    let mut packets = Vec::new();
    for tick in 1..=40u32 {
        sim.time_s = tick as f32 * 0.05;
        sim.push_all(&mut rep);
        packets.clear();
        rep.send_tick(NetTick(tick), &sim, &mut packets).expect("send");
        for packet in &packets {
            if profile {
                let account = rep.last_packet_account(peer).expect("account");
                let field_bits: u64 = account.field_bits.iter().sum();
                assert_eq!(
                    field_bits + account.record_header_bits,
                    account.pre_entropy_bits,
                    "field bits plus the measured header are the record bits"
                );
                let est: u64 = account.field_est_bytes.iter().map(|n| u64::from(*n)).sum();
                assert_eq!(
                    est + u64::from(account.header_bytes),
                    u64::from(account.packet_bytes)
                );
                assert_eq!(account.packet_bytes as usize, packet.bytes.len());
            }
            ack_packet(&mut rep, peer, &packet.bytes, &mut dec);
            out.push(packet.bytes.clone());
        }
    }
    if profile {
        let view = rep.byte_profile(peer, ExternalByteBy::Field, None).expect("view");
        let counters = rep.counters(peer).expect("counters");
        let est: u64 = view.rows.iter().map(|row| row.est_bytes).sum();
        assert_eq!(est + view.header_bytes, view.packet_bytes);
        assert_eq!(
            view.lifetime_field_est_bytes + view.lifetime_header_bytes,
            counters.bytes
        );
        assert_eq!(view.lifetime_packet_bytes, counters.bytes);
        assert!(view.packet_bytes > 0);
    }
    out
}

/// Profiling does not change the packet bytes, and the bit account adds up.
#[test]
fn byte_profile_keeps_packets_identical_and_the_bit_sum_closes() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(200.0, 0.0)).expect("new");
    assert_eq!(rep.byte_profile_window(), None);
    assert_eq!(
        rep.byte_profile(PeerId(1), ExternalByteBy::Field, None)
            .map(|_| ()),
        Err(ExternalProfileError::ProfileOff)
    );
    assert_eq!(
        rep.set_byte_profile(Some(0)).map_err(|e| e.code()),
        Err("invalid_config")
    );
    assert_eq!(
        rep.set_byte_profile(Some(MAX_BYTE_PROFILE_WINDOW + 1))
            .map_err(|e| e.code()),
        Err("invalid_config")
    );
    assert_eq!(packets_of(false), packets_of(true));
}

/// The field that changes every tick holds at least 90% of the field bits.
#[test]
fn a_field_that_changes_every_tick_ranks_first() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(400.0, 0.0)).expect("new");
    rep.set_byte_profile(Some(DEFAULT_BYTE_PROFILE_WINDOW))
        .expect("profile");
    let peer = PeerId(7);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("view");
    let mut source = Fixed {
        pos: Vec3::ZERO,
        heading: 0.2,
        state: 3,
    };
    let mut dec = SnapshotDecoder::new(schema());
    let mut packets = Vec::new();
    for tick in 1..=24u32 {
        source.pos.x = tick as f32 * 100.0;
        rep.upsert(1, source.pos, 0).expect("upsert");
        packets.clear();
        rep.send_tick(NetTick(tick), &source, &mut packets).expect("send");
        for packet in &packets {
            ack_packet(&mut rep, peer, &packet.bytes, &mut dec);
        }
    }
    let view = rep.byte_profile(peer, ExternalByteBy::Field, None).expect("view");
    let pos = view.rows.iter().find(|row| row.key == "pos").expect("pos");
    let best = view.rows.iter().map(|row| row.bits).max().expect("bits");
    assert_eq!(pos.bits, best);
    assert!(pos.share >= 0.90, "pos share {} bits {:?}", pos.share, view.rows);
}

/// Add, update and remove counts match the decoder. Far and forced are extra rows on top.
#[test]
fn record_kinds_match_the_decoder_through_relevance_and_visibility_churn() {
    let config = ExternalConfig {
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius: 2000.0,
                hysteresis: 0.1,
            },
            rate_tiers: Some(RateTiers::default()),
            max_interval_ticks: Some(1),
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    rep.set_byte_profile(Some(120)).expect("profile");
    let peer = PeerId(3);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("view");
    let mut world = Pair {
        near: Fixed {
            pos: Vec3::new(10.0, 0.0, 0.0),
            heading: 0.4,
            state: 1,
        },
        far: Fixed {
            pos: Vec3::new(1000.0, 0.0, 0.0),
            heading: 1.0,
            state: 2,
        },
    };
    let mut dec = SnapshotDecoder::new(schema());
    let mut packets = Vec::new();
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut removed = 0usize;
    let mut tick = 1u32;
    let mut step = |rep: &mut ExternalReplication<u32>, world: &Pair| {
        packets.clear();
        rep.send_tick(NetTick(tick), world, &mut packets).expect("send");
        tick += 1;
        for packet in &packets {
            let decoded = dec.decode(&packet.bytes).expect("decode");
            added += decoded.added.len();
            updated += decoded.updated.len();
            removed += decoded.removed.len();
            rep.ack(
                peer,
                ExternalAck {
                    baseline: decoded.seq,
                    applied: decoded.seq,
                    applied_bits: 0,
                },
            )
            .expect("ack");
        }
    };
    rep.upsert(1, world.near.pos, 0).expect("near");
    rep.upsert(2, world.far.pos, 0).expect("far");
    step(&mut rep, &world);
    assert_eq!(rep.tier_of(peer, 2), Some(RateTier::Far));
    for n in 0..6u32 {
        world.near.pos.x = 10.0 + (n as f32) * 20.0;
        rep.upsert(1, world.near.pos, 0).expect("move near");
        // The far entity's record does not change, so the refresh is a forced update.
        step(&mut rep, &world);
    }
    rep.remove(1);
    step(&mut rep, &world);
    // Outside the widened radius: the client drops it.
    world.far.pos = Vec3::new(3500.0, 0.0, 0.0);
    rep.upsert(2, world.far.pos, 0).expect("leave");
    step(&mut rep, &world);
    let kinds = rep.byte_profile(peer, ExternalByteBy::Kind, None).expect("kinds");
    let count = |name: &str| {
        kinds
            .rows
            .iter()
            .find(|row| row.key == name)
            .map(|row| row.records)
            .unwrap_or(0)
    };
    assert_eq!(count("add"), added as u64, "{kinds:?}");
    assert_eq!(count("update"), updated as u64, "{kinds:?}");
    assert_eq!(count("remove"), removed as u64, "{kinds:?}");
    assert!(count("far") > 0, "{kinds:?}");
    assert!(count("forced") > 0, "{kinds:?}");
    assert!(added > 0 && updated > 0 && removed > 0);
    let classes = rep
        .byte_profile(peer, ExternalByteBy::Class, None)
        .expect("classes");
    assert!(classes.rows.iter().any(|row| row.key == "0" && row.records > 0));
}

/// A sub-window is the newest ticks, and publishing is what the agent reads.
#[test]
fn the_published_profile_follows_the_live_window() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(300.0, 0.0)).expect("new");
    rep.set_byte_profile(Some(8)).expect("on");
    // The same window does not wipe the rings.
    rep.set_byte_profile(Some(8)).expect("same");
    let peer = PeerId(4);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("view");
    let mut source = Fixed {
        pos: Vec3::ZERO,
        heading: 0.0,
        state: 1,
    };
    let mut dec = SnapshotDecoder::new(schema());
    let mut packets = Vec::new();
    for tick in 1..=5u32 {
        source.pos.x = tick as f32 * 50.0;
        rep.upsert(1, source.pos, 0).expect("upsert");
        packets.clear();
        rep.send_tick(NetTick(tick), &source, &mut packets).expect("send");
        for packet in &packets {
            ack_packet(&mut rep, peer, &packet.bytes, &mut dec);
        }
    }
    let full = rep.byte_profile(peer, ExternalByteBy::Field, None).expect("full");
    let one = rep
        .byte_profile(peer, ExternalByteBy::Field, Some(1))
        .expect("one");
    assert!(full.packet_bytes > one.packet_bytes);
    assert_eq!(
        rep.byte_profile(peer, ExternalByteBy::Field, Some(9)).map(|_| ()),
        Err(ExternalProfileError::WindowOutOfRange)
    );
    let mut published = NetExternalStats::default();
    assert!(rep.publish_stats("sim", NetTick(5), &mut published));
    let queried = published
        .query_byte_profile(Some("sim"), Some(peer), ExternalByteBy::Field, None)
        .expect("query");
    assert_eq!(queried.len(), 1);
    assert_eq!(queried[0].1.packet_bytes, full.packet_bytes);
    let lines = published.byte_profile_overlay_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("ext sim p4:"), "{lines:?}");
    assert_eq!(
        published
            .query_byte_profile(Some("missing"), None, ExternalByteBy::Field, None)
            .map(|_| ()),
        Err(ExternalProfileError::LabelUnknown)
    );
    assert_eq!(
        published
            .query_byte_profile(Some("sim"), Some(PeerId(99)), ExternalByteBy::Kind, None)
            .map(|_| ()),
        Err(ExternalProfileError::PeerUnknown)
    );
    rep.set_byte_profile(None).expect("off");
    assert!(rep.publish_stats("sim", NetTick(6), &mut published));
    assert_eq!(
        published
            .query_byte_profile(Some("sim"), None, ExternalByteBy::Field, None)
            .map(|_| ()),
        Err(ExternalProfileError::ProfileOff)
    );
    assert!(published.byte_profile_overlay_lines().is_empty());
}

/// Removing a label removes its byte profile and its pending profile request with it: the label
/// answers `LabelUnknown`, the overlay loses its line, and a later run under the same name does not
/// inherit either.
#[test]
fn a_removed_label_takes_its_byte_profile_with_it() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(300.0, 0.0)).expect("new");
    rep.set_byte_profile(Some(8)).expect("on");
    let peer = PeerId(4);
    rep.add_client(peer).expect("client");
    let mut published = NetExternalStats::default();
    assert!(rep.publish_stats("sim", NetTick(1), &mut published));
    published.request_byte_profile("sim", Some(4));
    assert!(published.remove("sim"));
    assert_eq!(
        published
            .query_byte_profile(Some("sim"), None, ExternalByteBy::Field, None)
            .map(|_| ()),
        Err(ExternalProfileError::LabelUnknown)
    );
    assert_eq!(
        published
            .query_byte_profile(None, None, ExternalByteBy::Field, None)
            .map(|rows| rows.len()),
        NetExternalStats::default()
            .query_byte_profile(None, None, ExternalByteBy::Field, None)
            .map(|rows| rows.len()),
        "as if nothing had been published"
    );
    assert!(published.byte_profile_overlay_lines().is_empty());
    assert_eq!(published.take_byte_profile_request("sim"), None);
}

// Visibility (spec 72 § 5.1 on the external path, ADR-16135).

/// Every record a packet carries, as `(kind, id)` (0 add, 1 update, 2 remove), read straight off
/// the wire with the schema's field widths. It does not use the decoder, so late, repeated and
/// reordered packets are read in full too.
fn wire_records(schema: &SnapshotSchema, packet: &[u8]) -> Vec<(u64, NetId)> {
    let inflated;
    let body = if packet.get(1) == Some(&crate::snapshot_delta::DEFLATED_PACKET_VERSION) {
        inflated = crate::snapshot_delta::inflate_body(packet).expect("valid deflated packet");
        inflated.as_slice()
    } else {
        packet
            .get(crate::snapshot_delta::OUTER_HEADER_BYTES..)
            .expect("outer header")
    };
    let mut r = crate::bits::BitReader::new(body);
    let skip = |r: &mut crate::bits::BitReader<'_>, mut bits: u32| {
        while bits > 0 {
            let n = bits.min(32);
            r.read_bits(n).expect("field bits");
            bits -= n;
        }
    };
    r.read_bits(32).expect("schema hash");
    r.read_bits(8).expect("flags");
    for _ in 0..3 {
        r.read_varint().expect("seq, tick, baseline");
    }
    let count = r.read_varint().expect("count");
    let widths: Vec<u32> = schema
        .fields()
        .iter()
        .map(|f| f.kind.wire_bits().expect("fixed-width schema"))
        .collect();
    let mut out = Vec::new();
    for _ in 0..count {
        let kind = r.read_bits(2).expect("kind");
        let id = NetId(u32::try_from(r.read_varint().expect("id")).expect("u32 id"));
        match kind {
            0 => {
                for w in &widths {
                    skip(&mut r, *w);
                }
            }
            1 => {
                let mask: Vec<bool> = widths.iter().map(|_| r.read_bool().expect("mask")).collect();
                for (w, changed) in widths.iter().zip(mask) {
                    if changed {
                        skip(&mut r, *w);
                    }
                }
            }
            2 => {}
            other => panic!("reserved record kind {other}"),
        }
        out.push((kind, id));
    }
    assert!(r.remaining_bits() < 8, "the walk read the whole packet");
    out
}

/// A [`Sim`] plus the game's visibility predicate: `hide` holds the `(client, key)` pairs the
/// game hides. `record_calls` counts [`ExternalSource::record`] calls per key.
struct Fog {
    sim: Sim,
    hide: BTreeSet<(PeerId, u32)>,
    record_calls: std::cell::RefCell<BTreeMap<u32, u32>>,
}

impl Fog {
    fn new(sim: Sim) -> Self {
        Self {
            sim,
            hide: BTreeSet::new(),
            record_calls: std::cell::RefCell::new(BTreeMap::new()),
        }
    }
}

impl ExternalSource<u32> for Fog {
    fn priority(&self, key: u32, client: PeerId, distance: Option<f32>) -> f32 {
        self.sim.priority(key, client, distance)
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        *self.record_calls.borrow_mut().entry(key).or_default() += 1;
        self.sim.record(key, out);
    }

    fn visible(&self, key: u32, client: PeerId) -> bool {
        !self.hide.contains(&(client, key))
    }
}

/// One client link of the lossy runs: down and up conditioners and the client.
struct Link {
    peer: PeerId,
    down: NetConditioner,
    up: NetConditioner,
    interp: ExternalInterpolator<u32>,
}

impl Link {
    fn new(peer: PeerId, down: ConditionerConfig, up: ConditionerConfig) -> Self {
        Self {
            peer,
            down: NetConditioner::new(down),
            up: NetConditioner::new(up),
            interp: ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
        }
    }
}

/// One lossy tick: sends, passes each packet through `inspect` (the wire, before the link) and
/// the client's down link, delivers what arrives, and returns the acks over the up link.
fn lossy_tick(
    rep: &mut ExternalReplication<u32>,
    source: &impl ExternalSource<u32>,
    links: &mut [Link],
    tick: u32,
    mut inspect: impl FnMut(&ExternalPacket),
) {
    let mut packets = Vec::new();
    rep.send_tick(NetTick(tick), source, &mut packets).expect("send");
    let mut inbox: HashMap<PeerId, Vec<Vec<u8>>> = HashMap::new();
    for packet in packets {
        inspect(&packet);
        let Some(link) = links.iter_mut().find(|l| l.peer == packet.peer) else {
            panic!("packet for an unknown client");
        };
        let passed = link.down.process(packet.bytes, addr(), now_ms(tick));
        inbox
            .entry(packet.peer)
            .or_default()
            .extend(passed.into_iter().map(|(b, _)| b));
    }
    for link in links.iter_mut() {
        let mut arrived = inbox.remove(&link.peer).unwrap_or_default();
        arrived.extend(link.down.release_due(now_ms(tick)).into_iter().map(|(b, _)| b));
        for bytes in arrived {
            link.interp.receive(&bytes).expect("a delivered packet decodes");
        }
        link.interp.advance(1.0);
        if let Some(ack) = link.interp.ack() {
            let mut acks = link.up.process(ack.to_bytes().to_vec(), addr(), now_ms(tick));
            acks.extend(link.up.release_due(now_ms(tick)));
            for (bytes, _) in acks {
                let ack = ExternalAck::from_bytes(&bytes).expect("16 bytes");
                rep.ack(link.peer, ack).expect("ack");
            }
        }
    }
}

/// The client holds exactly `want` (sorted), each at the server's quantized record.
fn assert_client_matches(link: &Link, source: &impl ExternalSource<u32>, want: &[u32]) {
    let keys: Vec<u32> = link.interp.keys().collect();
    assert_eq!(keys, want, "client {:?} holds", link.peer);
    let mut got = Vec::new();
    for key in want {
        let mut rec = Vec::new();
        source.record(*key, &mut rec);
        let world = WorldSnapshot::new(vec![EntitySnapshot::new(NetId(*key), rec)]);
        let world = schema().quantize_snapshot(&world).expect("quantize");
        assert!(
            link.interp.latest(*key, &mut got).is_some(),
            "client {:?} key {key}",
            link.peer
        );
        assert_eq!(got, world.entities[0].fields, "client {:?} key {key}", link.peer);
    }
}

/// The capture test: over 600 ticks of a moving sim on bad-wifi links, an entity hidden from a
/// client by each of the three filters (the masks, the deny or allow list, the game's predicate)
/// never appears in any packet to that client: no add, update or remove names its id, so none of
/// its field bits are on the wire. A client the rule allows gets it, and every client converges to
/// exactly what it may see.
#[test]
fn a_hidden_entity_never_appears_on_the_wire_to_that_client_over_600_ticks() {
    const TICKS: u32 = 600;
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let mut fog = Fog::new(Sim::new(0x51de, 40, 60.0));
    fog.sim.push_all(&mut rep);
    let peers: Vec<PeerId> = (1..=4).map(PeerId).collect();
    let mut links = Vec::new();
    for (i, peer) in peers.iter().enumerate() {
        rep.add_client(*peer).expect("client");
        rep.set_viewpoints(*peer, &[Vec3::ZERO]).expect("vp");
        let i = i as u64;
        links.push(Link::new(*peer, bad_wifi(0x100 + i), bad_wifi(0x200 + i)));
    }
    // Entity 7: hidden from client 1 by the masks, from client 2 by the deny list, from client 3
    // by the game's predicate. Entity 8: an allow list naming only client 4.
    rep.set_client_mask(PeerId(1), 0b01).expect("mask");
    assert!(rep.set_entity_mask(7, 0b10));
    assert!(rep.set_entity_visibility(
        7,
        Some(ExternalVisibility {
            allow: Vec::new(),
            deny: vec![PeerId(2)],
        })
    ));
    fog.hide.insert((PeerId(3), 7));
    assert!(rep.set_entity_visibility(
        8,
        Some(ExternalVisibility {
            allow: vec![PeerId(4)],
            deny: Vec::new(),
        })
    ));
    let secret = [NetId(7), NetId(8)];
    let mut leaked: Vec<(PeerId, u64, NetId)> = Vec::new();
    let mut seen_by_4 = BTreeSet::new();
    let mut packets_to_hidden = 0u32;
    for tick in 1..=TICKS + 240 {
        // The sim moves for 600 ticks, then stands still so the lossy links settle.
        if tick <= TICKS {
            fog.sim.time_s = tick as f32 / 60.0;
            fog.sim.push_all(&mut rep);
        }
        lossy_tick(&mut rep, &fog, &mut links, tick, |p| {
            for (kind, id) in wire_records(rep_schema(), &p.bytes) {
                if !secret.contains(&id) {
                    continue;
                }
                if p.peer == PeerId(4) {
                    seen_by_4.insert(id);
                } else {
                    leaked.push((p.peer, kind, id));
                }
            }
            if p.peer != PeerId(4) {
                packets_to_hidden += 1;
            }
        });
        for peer in &peers[..3] {
            let held = rep.relevant(*peer);
            assert!(
                !held.contains(&7) && !held.contains(&8),
                "tick {tick} {peer:?}: {held:?}"
            );
        }
    }
    assert!(leaked.is_empty(), "records of hidden entities: {leaked:?}");
    assert!(
        packets_to_hidden > 3 * TICKS,
        "{packets_to_hidden} packets walked"
    );
    assert_eq!(
        seen_by_4,
        secret.into_iter().collect(),
        "the allowed client gets both"
    );
    let all: Vec<u32> = (0..40).collect();
    let visible: Vec<u32> = all.iter().copied().filter(|k| *k != 7 && *k != 8).collect();
    for link in &links[..3] {
        assert_client_matches(link, &fog, &visible);
        let c = rep.counters(link.peer).expect("counters");
        assert_eq!((c.relevant, c.hidden), (38, 2), "{:?}", link.peer);
    }
    assert_client_matches(&links[3], &fog, &all);
    let c = rep.counters(PeerId(4)).expect("counters");
    assert_eq!((c.relevant, c.hidden), (40, 0));
    // The same rule for the game's own channels.
    for peer in &peers[..3] {
        assert!(!rep.is_visible(*peer, 7, &fog) && !rep.is_visible(*peer, 8, &fog));
        assert!(rep.is_visible(*peer, 9, &fog));
    }
    assert!(rep.is_visible(PeerId(4), 7, &fog) && rep.is_visible(PeerId(4), 8, &fog));
    assert!(!rep.is_visible(PeerId(9), 9, &fog), "unknown client: not visible");
    assert!(!rep.is_visible(PeerId(4), 999, &fog), "unknown key: not visible");
}

/// A client that joins after an entity is already hidden gets a full snapshot as its first packet
/// and, for as long as the entity stays hidden, never receives its id in any record (add, update
/// or remove): the snapshot path applies the same filter as the delta path. `pack_client` builds
/// the world from the filtered candidates, so the encoder's first (full) packet for the joiner is
/// already free of the hidden entity.
#[test]
fn a_late_joiner_never_sees_an_entity_hidden_before_it_joined() {
    const HIDE_TICKS: u32 = 500;
    const LATE_TICKS: u32 = 640;
    const LATE_MOVE: u32 = 400;
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let mut fog = Fog::new(Sim::new(0xA1B2, 30, 50.0));
    fog.sim.push_all(&mut rep);
    let early = Link::new(PeerId(1), bad_wifi(0x11), bad_wifi(0x12));
    let mut links = vec![early];
    rep.add_client(PeerId(1)).expect("client");
    rep.set_viewpoints(PeerId(1), &[Vec3::ZERO]).expect("vp");
    // Entity 7 is hidden from every client before the late joiner exists.
    assert!(rep.set_entity_visibility(
        7,
        Some(ExternalVisibility {
            allow: Vec::new(),
            deny: vec![PeerId(1), PeerId(2)],
        })
    ));
    for tick in 1..=HIDE_TICKS {
        // Move for most of the phase so the encoder keeps offering records, then stand still so
        // the lossy link settles and client 1 drops entity 7 from its interpolator.
        if tick <= HIDE_TICKS - 300 {
            fog.sim.time_s = tick as f32 / 60.0;
            fog.sim.push_all(&mut rep);
        }
        lossy_tick(&mut rep, &fog, &mut links, tick, |_| {});
    }
    // The early client converges to the world without the hidden entity.
    let all: Vec<u32> = (0..30).collect();
    let without: Vec<u32> = all.iter().copied().filter(|k| *k != 7).collect();
    assert_client_matches(&links[0], &fog, &without);

    // The late joiner arrives now, after entity 7 has been hidden and dropped.
    let peer = PeerId(2);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    links.push(Link::new(peer, bad_wifi(0x21), bad_wifi(0x22)));
    let late_index = links.len() - 1;
    let mut leaked: Vec<(u64, NetId)> = Vec::new();
    let mut late_packets = 0u32;
    for tick in HIDE_TICKS + 1..=HIDE_TICKS + LATE_TICKS {
        // Move for the first LATE_MOVE ticks, then stand still so the late joiner's link settles
        // and it converges to the exact visible set.
        if tick <= HIDE_TICKS + LATE_MOVE && tick % 3 == 0 {
            fog.sim.time_s = tick as f32 / 60.0;
            fog.sim.push_all(&mut rep);
        }
        lossy_tick(&mut rep, &fog, &mut links, tick, |p| {
            if p.peer == peer {
                late_packets += 1;
                for (kind, id) in wire_records(rep_schema(), &p.bytes) {
                    if id == NetId(7) {
                        leaked.push((kind, id));
                    }
                }
            }
        });
    }
    assert!(late_packets * 2 > LATE_TICKS, "{late_packets} late packets");
    assert!(
        leaked.is_empty(),
        "the late joiner's snapshot and later traffic named the hidden entity: {leaked:?}"
    );
    assert_client_matches(&links[late_index], &fog, &without);
    let c = rep.counters(peer).expect("counters");
    assert_eq!((c.relevant, c.hidden), (29, 1), "late joiner");
}

/// The schema the tests' replications use (the wire walker reads field widths from it).
fn rep_schema() -> &'static SnapshotSchema {
    static SCHEMA: std::sync::OnceLock<SnapshotSchema> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(schema)
}

/// A link that loses, reorders and repeats far more than bad-wifi: 10 % loss, 15 % reorder up to
/// 80 ms, 3 % duplicates, 0-40 ms jitter.
fn harsh(seed: u64) -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed,
        loss: 0.10,
        duplicate: 0.03,
        reorder: 0.15,
        reorder_max_ms: 80,
        delay_ms: 10,
        jitter_ms: 40,
        ..Default::default()
    }
}

/// A seeded run that toggles entity 5's visibility for client 1 (the game's predicate) and client
/// 2 (the masks) every 23 and 31 ticks over 600 ticks on harsh links, then hides it from both for
/// 300 settling ticks and shows it again for 300 more. Client 3 always sees it. Checks on the way:
/// no packet encoded while entity 5 was hidden from its client adds or updates it (a remove is
/// the only record that may name it). Returns every packet's bytes, in send order, and the links.
fn toggle_run(seed: u64) -> (Vec<Vec<u8>>, Vec<Link>, ExternalReplication<u32>, Fog) {
    const TOGGLE_UNTIL: u32 = 600;
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let mut fog = Fog::new(Sim::new(seed, 30, 50.0));
    fog.sim.push_all(&mut rep);
    let mut links = Vec::new();
    for c in 1..=3u32 {
        let peer = PeerId(c);
        rep.add_client(peer).expect("client");
        rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
        links.push(Link::new(
            peer,
            harsh(seed ^ (0x300 + u64::from(c))),
            harsh(seed ^ (0x400 + u64::from(c))),
        ));
    }
    rep.set_client_mask(PeerId(2), 0b01).expect("mask");
    let mut sent = Vec::new();
    let mut hidden_records = Vec::new();
    for tick in 1..=TOGGLE_UNTIL + 600 {
        let (hide_1, hide_2) = if tick <= TOGGLE_UNTIL {
            ((tick / 23) % 2 == 1, (tick / 31) % 2 == 1)
        } else {
            let settle = tick <= TOGGLE_UNTIL + 300;
            (settle, settle)
        };
        if hide_1 {
            fog.hide.insert((PeerId(1), 5));
        } else {
            fog.hide.remove(&(PeerId(1), 5));
        }
        assert!(rep.set_entity_mask(5, if hide_2 { 0b10 } else { u64::MAX }));
        // The sim moves except in the last 120 ticks of each settling phase.
        let still = (TOGGLE_UNTIL + 180..=TOGGLE_UNTIL + 300).contains(&tick) || tick > TOGGLE_UNTIL + 480;
        if !still {
            fog.sim.time_s = tick as f32 / 60.0;
            fog.sim.push_all(&mut rep);
        }
        lossy_tick(&mut rep, &fog, &mut links, tick, |p| {
            let hidden = match p.peer.0 {
                1 => hide_1,
                2 => hide_2,
                _ => false,
            };
            if hidden {
                for (kind, id) in wire_records(rep_schema(), &p.bytes) {
                    if id == NetId(5) && kind != 2 {
                        hidden_records.push((tick, p.peer, kind));
                    }
                }
            }
            sent.push(p.bytes.clone());
        });
        if tick == TOGGLE_UNTIL + 300 {
            // Hidden and settled: the clients the rule hides it from dropped it; the rest match.
            let all: Vec<u32> = (0..30).collect();
            let without: Vec<u32> = all.iter().copied().filter(|k| *k != 5).collect();
            assert_client_matches(&links[0], &fog, &without);
            assert_client_matches(&links[1], &fog, &without);
            assert_client_matches(&links[2], &fog, &all);
            let mut out = Vec::new();
            assert!(links[0].interp.latest(5, &mut out).is_none());
        }
    }
    assert!(
        hidden_records.is_empty(),
        "adds or updates of entity 5 while hidden: {hidden_records:?}"
    );
    (sent, links, rep, fog)
}

/// Toggling visibility while records are in flight, lost, repeated and reordered: nothing about
/// the entity is sent while it is hidden, a client the rule hides it from drops it, and when it
/// is shown again every client converges to the server's state (baseline-correct: every delta
/// decodes against a baseline the client holds).
#[test]
fn toggling_visibility_mid_stream_stays_consistent_under_loss_and_reorder() {
    let (sent, links, rep, fog) = toggle_run(0x7066);
    assert!(sent.len() >= 3 * 1100, "{} packets", sent.len());
    let all: Vec<u32> = (0..30).collect();
    for link in &links {
        assert_client_matches(link, &fog, &all);
        assert_eq!(link.interp.counters().decode_errors, 0, "{:?}", link.peer);
        let c = rep.counters(link.peer).expect("counters");
        assert_eq!((c.relevant, c.hidden), (30, 0), "{:?}", link.peer);
    }
}

/// The same seed sends byte-identical packets; another seed does not.
#[test]
fn a_visibility_toggle_run_is_deterministic() {
    let a = toggle_run(0xd37).0;
    let b = toggle_run(0xd37).0;
    assert_eq!(a, b);
    assert_ne!(a, toggle_run(0xd38).0);
}

/// Spawned and hidden in consecutive sends with the spawn delivered late: the add (packet 1) is
/// in flight when the entity is hidden, so packet 2 is a delta against a baseline that never held
/// it and carries no remove. The client must still drop it: packet 2 is complete, so it is the
/// server's whole world for the client.
#[test]
fn an_add_overtaken_by_a_hide_is_dropped_on_the_client() {
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    let mut fog = Fog::new(Sim::new(5, 6, 30.0));
    fog.sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    fog.hide.insert((peer, 3));
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    let deliver =
        |rep: &mut ExternalReplication<u32>, interp: &mut ExternalInterpolator<u32>, bytes: &[u8]| {
            interp.receive(bytes).expect("decode");
            if let Some(ack) = interp.ack() {
                rep.ack(peer, ack).expect("ack");
            }
        };
    let mut packets = Vec::new();
    for tick in 1..=4 {
        packets.clear();
        rep.send_tick(NetTick(tick), &fog, &mut packets).expect("send");
        deliver(&mut rep, &mut interp, &packets[0].bytes);
    }
    assert_eq!(interp.keys().collect::<Vec<_>>(), vec![0, 1, 2, 4, 5]);
    // Shown: packet 1 adds it. It is held back by the link.
    fog.hide.remove(&(peer, 3));
    packets.clear();
    rep.send_tick(NetTick(5), &fog, &mut packets).expect("send");
    let add = packets.remove(0);
    assert!(wire_records(rep_schema(), &add.bytes).contains(&(0, NetId(3))));
    // Hidden again before any ack: packet 2 cannot name it.
    fog.hide.insert((peer, 3));
    rep.send_tick(NetTick(6), &fog, &mut packets).expect("send");
    let next = packets.remove(0);
    assert!(
        wire_records(rep_schema(), &next.bytes)
            .iter()
            .all(|(_, id)| *id != NetId(3)),
        "nothing about a hidden entity"
    );
    deliver(&mut rep, &mut interp, &add.bytes);
    assert!(interp.keys().any(|k| k == 3), "the late add arrived");
    let got = interp.receive(&next.bytes).expect("decode");
    assert_eq!(got.removed, 1, "{got:?}");
    assert_eq!(interp.keys().collect::<Vec<_>>(), vec![0, 1, 2, 4, 5]);
    let mut out = Vec::new();
    assert!(interp.latest(3, &mut out).is_none());
    // And it stays gone while hidden, then comes back as a whole state.
    for tick in 7..=12 {
        packets.clear();
        rep.send_tick(NetTick(tick), &fog, &mut packets).expect("send");
        deliver(&mut rep, &mut interp, &packets[0].bytes);
        assert!(interp.keys().all(|k| k != 3), "tick {tick}");
    }
    fog.hide.remove(&(peer, 3));
    for tick in 13..=15 {
        packets.clear();
        rep.send_tick(NetTick(tick), &fog, &mut packets).expect("send");
        deliver(&mut rep, &mut interp, &packets[0].bytes);
    }
    let mut want = Vec::new();
    fog.record(3, &mut want);
    let want = WorldSnapshot::new(vec![EntitySnapshot::new(NetId(3), want)]);
    let want = schema().quantize_snapshot(&want).expect("quantize");
    assert!(interp.latest(3, &mut out).is_some());
    assert_eq!(out, want.entities[0].fields);
}

/// The rule's precedence and bookkeeping: deny wins over allow, an empty allow list allows all, a
/// zero mask on either side hides, a rule needs an indexed key, a freed slot does not pass its
/// rule to the next entity, and a hidden entity costs no record call and no budget.
#[test]
fn the_visibility_rule_follows_netvisibility_precedence_and_costs_hidden_entities_nothing() {
    let both = ExternalVisibility {
        allow: vec![PeerId(1), PeerId(2)],
        deny: vec![PeerId(2)],
    };
    assert!(both.allows(PeerId(1)));
    assert!(!both.allows(PeerId(2)), "deny wins over allow");
    assert!(!both.allows(PeerId(3)), "not on a non-empty allow list");
    assert!(ExternalVisibility::default().allows(PeerId(3)));
    assert!(stored_visible(u64::MAX, None, u64::MAX, PeerId(1)));
    assert!(!stored_visible(0, None, u64::MAX, PeerId(1)));
    assert!(!stored_visible(u64::MAX, None, 0, PeerId(1)));
    assert!(stored_visible(0b0110, None, 0b0100, PeerId(1)));
    assert!(!stored_visible(0b0110, Some(&both), 0b0100, PeerId(3)));

    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema(), one_class(500.0, 0.1)).expect("new");
    assert!(!rep.set_entity_mask(1, 0), "not indexed yet");
    assert!(!rep.set_entity_visibility(1, None));
    assert_eq!(
        rep.set_client_mask(PeerId(9), 1).map_err(|e| e.code()),
        Err("unknown_client")
    );
    let fog = Fog::new(Sim::new(6, 200, 40.0));
    fog.sim.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_viewpoints(peer, &[Vec3::ZERO]).expect("vp");
    // Hide 150 of 200 entities from the only client.
    for key in 50..200 {
        assert!(rep.set_entity_mask(key, 0));
    }
    let mut clients = vec![(
        peer,
        ExternalInterpolator::new(schema(), InterpolatorConfig::default()),
    )];
    let mut packets = Vec::new();
    rep.send_tick(NetTick(1), &fog, &mut packets).expect("send");
    let ids: Vec<NetId> = wire_records(rep_schema(), &packets[0].bytes)
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    assert_eq!(ids.len(), 50, "only the visible entities are spawned");
    assert!(ids.iter().all(|id| id.0 < 50));
    {
        let calls = fog.record_calls.borrow();
        assert!(
            calls.keys().all(|k| *k < 50),
            "no record call for a hidden entity"
        );
    }
    let c = rep.counters(peer).expect("counters");
    assert_eq!((c.relevant, c.hidden), (50, 150));
    // A freed slot: the next entity in it starts visible.
    assert!(rep.remove(199));
    assert!(!rep.set_entity_mask(199, 0), "removed");
    rep.upsert(1000, Vec3::new(1.0, 0.0, 1.0), 0)
        .expect("reuses the slot");
    assert!(rep.is_visible(peer, 1000, &fog));
    run_clean(&mut rep, &fog.sim, &mut clients, 2, 3);
    assert!(rep.relevant(peer).contains(&1000));
    assert!(!rep.relevant(peer).contains(&198));
}

/// Incomplete deltas on one old baseline each show other entities, and none may drop the tracks of
/// the ones it lacks. The tracks are still held to the entity limit.
#[test]
fn incomplete_deltas_cannot_grow_the_tracks_past_max_entities() {
    use crate::snapshot_delta::{MAX_ENTITIES, SnapshotEncoder, WorldSnapshot};
    let schema = SnapshotSchema::new(vec![FieldDef::new("alive", FieldKind::Bool)]).expect("schema");
    let count = MAX_ENTITIES as u32;
    let mut encoder = SnapshotEncoder::new(schema.clone());
    let mut client = ExternalInterpolator::<NetId>::new(schema, InterpolatorConfig::default());
    let empty = encoder
        .encode(NetTick(1), &WorldSnapshot::empty(), None, 1 << 20)
        .expect("empty full");
    client.receive(&empty).expect("empty full");
    let world = |first: u32| {
        WorldSnapshot::new(
            (first..first + count)
                .map(|id| EntitySnapshot::new(NetId(id), vec![FieldValue::Bool(true)]))
                .collect(),
        )
    };
    for n in 0..3u32 {
        let first = 1 + n * count;
        let packet = encoder
            .encode(NetTick(2 + n), &world(first), Some(Seq(1)), 100_000)
            .expect("delta");
        let got = client.receive(&packet).expect("an honest delta applies");
        assert!(
            got.added > count as usize / 3 && got.added < count as usize,
            "{got:?}"
        );
        assert!(
            client.tracks.len() <= MAX_ENTITIES,
            "{} tracks after delta {n}",
            client.tracks.len()
        );
        assert!(
            client.tracks.contains_key(&NetId(first)),
            "the newest world is kept"
        );
    }
}
