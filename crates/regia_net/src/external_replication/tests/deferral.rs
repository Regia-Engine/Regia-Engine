// SPDX-License-Identifier: MPL-2.0
//! Tests of the slow-link deferral order, the state pace and the downstream cap (ADR-16250).
//!
//! The army harness: `UNITS` units move in straight lines at 2-10 m/s, bouncing inside a square,
//! with half of them packed near the client's own unit (key 0). The client's viewpoint follows its
//! unit and faces where it moves. Every send's packet goes through a seeded link each way; a
//! decoder tap records which records the client applied, and the newest record the client holds
//! is compared with the truth every tick.

use std::collections::HashMap;

use glam::Vec3;

use super::{Rng, addr, now_ms, schema};
use crate::conditioner::{ConditionerConfig, NetConditioner};
use crate::external_replication::deferral::{DeferTier, drift_score, tier_of, tier_priority};
use crate::external_replication::*;
use crate::snapshot_delta::{EntitySnapshot, FieldValue, SnapshotDecoder};

const POS: usize = 0;

/// Half the side of the square the army moves in, metres.
const HALF: f32 = 600.0;

/// A triangle wave: `x` reflected into `-half..=half`.
fn bounce(x: f32, half: f32) -> f32 {
    let m = (x + half).rem_euclid(4.0 * half);
    if m <= 2.0 * half { m - half } else { 3.0 * half - m }
}

struct Army {
    /// key -> (start, velocity m/s)
    units: Vec<(Vec3, Vec3)>,
    time_s: f32,
    /// Keys spawned after the start: (key, start, velocity).
    extra: Vec<(u32, Vec3, Vec3)>,
}

impl Army {
    fn new(seed: u64, count: u32) -> Self {
        let mut rng = Rng::new(seed);
        let mut units = Vec::new();
        for key in 0..count {
            // Half within 150 m of the origin (where the own unit fights), half anywhere.
            let spread = if key % 2 == 0 { 150.0 } else { HALF };
            let start = Vec3::new(
                (rng.unit() * 2.0 - 1.0) * spread,
                0.0,
                (rng.unit() * 2.0 - 1.0) * spread,
            );
            let angle = rng.unit() * std::f32::consts::TAU;
            let speed = 2.0 + rng.unit() * 8.0;
            let velocity = Vec3::new(angle.cos() * speed, 0.0, angle.sin() * speed);
            units.push((start, velocity));
        }
        // The own unit circles the origin at 5 m/s: a radius of 30 m.
        if let Some(own) = units.first_mut() {
            *own = (Vec3::new(30.0, 0.0, 0.0), Vec3::ZERO);
        }
        Self {
            units,
            time_s: 0.0,
            extra: Vec::new(),
        }
    }

    fn unit(&self, key: u32) -> Option<(Vec3, Vec3)> {
        if let Some(u) = self.units.get(key as usize) {
            return Some(*u);
        }
        self.extra.iter().find(|e| e.0 == key).map(|e| (e.1, e.2))
    }

    fn position(&self, key: u32) -> Vec3 {
        if key == 0 {
            let a = self.time_s * 5.0 / 30.0;
            return Vec3::new(a.cos() * 30.0, 0.0, a.sin() * 30.0);
        }
        let Some((start, velocity)) = self.unit(key) else {
            return Vec3::ZERO;
        };
        let p = start + velocity * self.time_s;
        Vec3::new(bounce(p.x, HALF), 0.0, bounce(p.z, HALF))
    }

    fn facing(&self) -> Vec3 {
        let a = self.time_s * 5.0 / 30.0;
        Vec3::new(-a.sin(), 0.0, a.cos())
    }

    fn keys(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.units.len() as u32).chain(self.extra.iter().map(|e| e.0))
    }

    fn push_all(&self, rep: &mut ExternalReplication<u32>) {
        for key in self.keys() {
            rep.upsert(key, self.position(key), 0).expect("upsert");
        }
    }
}

impl ExternalSource<u32> for Army {
    fn priority(&self, _key: u32, _client: PeerId, _distance: Option<f32>) -> f32 {
        1.0
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        out.push(FieldValue::Vec3(self.position(key)));
        out.push(FieldValue::F32(0.0));
        out.push(FieldValue::U8(1));
    }
}

/// One army run's settings.
#[derive(Clone)]
struct Run {
    order: ExternalBudgetOrder,
    units: u32,
    rate: u32,
    tick_hz: f64,
    send_every: u32,
    /// The link profile, both ways.
    link: ConditionerConfig,
    /// Ticks the army moves; then it stands still for `settle` ticks.
    moving: u32,
    settle: u32,
    /// Ticks before measuring.
    warmup: u32,
    /// Acks are dropped (the server never learns what arrived).
    no_acks: bool,
    /// Entities within this many metres of the own unit count as near.
    near_m: f32,
}

impl Run {
    fn new(order: ExternalBudgetOrder, rate: u32) -> Self {
        Self {
            order,
            units: 400,
            rate,
            tick_hz: 60.0,
            send_every: 2,
            link: ConditionerConfig::default(),
            moving: 1200,
            settle: 600,
            warmup: 240,
            no_acks: false,
            near_m: 100.0,
        }
    }
}

/// What one army run measured (over the moving ticks after the warm-up).
#[derive(Debug, Default)]
struct Outcome {
    /// Bytes the server sent per second.
    bytes_per_s: f64,
    /// Updates applied per second per entity, all entities and near ones.
    states_per_s: f64,
    near_states_per_s: f64,
    /// Error of the newest record the client holds against the truth, metres, near entities.
    near_err_p50: f32,
    near_err_p99: f32,
    /// The own unit's error, p99, metres.
    own_err_p99: f32,
    /// Packets the client decoded as its newest after the warm-up, and those without the own unit.
    packets_in: u32,
    packets_without_own: u32,
    /// The longest gap between two applied records of one moving entity, ticks.
    max_gap: u32,
    /// Bytes sent while the army moves, and the most that many sends may use (once it stops, there
    /// is soon nothing left to send).
    total_bytes: u64,
    total_allowed: f64,
    /// Every entity converged to the server's quantized state after the settle ticks.
    converged: bool,
    counters: ExternalClientCounters,
    /// Keys spawned mid-run and the sends it took until their add applied.
    spawn_delay_sends: Vec<u32>,
}

fn percentile(v: &mut [f32], p: f32) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f32::total_cmp);
    let at = ((v.len() - 1) as f32 * p).round() as usize;
    v[at.min(v.len() - 1)]
}

fn run_army(run: &Run, spawn_at: &[u32]) -> Outcome {
    let config = ExternalConfig {
        tick_hz: run.tick_hz,
        send_every_ticks: run.send_every,
        rate: run.rate,
        max_packet_bytes: 1200,
        cell_m: 100.0,
        baseline_capacity: 64,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius: 4000.0,
                hysteresis: 0.1,
            },
            priority: 1.0,
            rate_tiers: None,
            max_interval_ticks: None,
        }],
        budget_order: run.order,
    };
    let send_hz = run.tick_hz / f64::from(run.send_every);
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    let mut army = Army::new(7, run.units);
    army.push_all(&mut rep);
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    rep.set_owned(peer, &[0]).expect("owned");
    let mut down = NetConditioner::new(ConditionerConfig {
        seed: run.link.seed.wrapping_add(11),
        ..run.link
    });
    let mut up = NetConditioner::new(ConditionerConfig {
        seed: run.link.seed.wrapping_add(23),
        ..run.link
    });
    let mut interp = ExternalInterpolator::<u32>::new(schema(), InterpolatorConfig::default());
    let mut tap = SnapshotDecoder::new(schema());
    let mut out = Outcome::default();
    let mut packets = Vec::new();
    let mut last_applied: HashMap<u32, u32> = HashMap::new();
    let mut updates = 0u64;
    let mut near_updates = 0u64;
    let mut near_samples = 0u64;
    let mut near_err = Vec::new();
    let mut own_err = Vec::new();
    let mut latest = Vec::new();
    let mut measured_bytes = 0u64;
    let mut sends = 0u32;
    let mut pending_spawns: Vec<(u32, u32)> = Vec::new();
    let end = run.moving + run.settle;
    for tick in 1..=end {
        let moving = tick <= run.moving;
        let measuring = moving && tick > run.warmup;
        if moving {
            army.time_s = tick as f32 / run.tick_hz as f32;
            if spawn_at.contains(&tick) {
                let key = 100_000 + tick;
                army.extra
                    .push((key, Vec3::new(20.0, 0.0, 20.0), Vec3::new(3.0, 0.0, 0.0)));
                pending_spawns.push((key, 0));
            }
            army.push_all(&mut rep);
            let own = army.position(0);
            rep.set_viewpoints(peer, &[own]).expect("viewpoint");
            rep.set_facing(peer, Some(army.facing())).expect("facing");
        }
        packets.clear();
        rep.send_tick(NetTick(tick), &army, &mut packets).expect("send");
        let send = tick.is_multiple_of(run.send_every);
        if send && moving {
            sends += 1;
        }
        if send {
            for s in &mut pending_spawns {
                s.1 += 1;
            }
        }
        let mut arrived = Vec::new();
        for packet in packets.drain(..) {
            if moving {
                out.total_bytes += packet.bytes.len() as u64;
            }
            if measuring {
                measured_bytes += packet.bytes.len() as u64;
            }
            arrived.extend(
                down.process(packet.bytes, addr(), now_ms(tick))
                    .into_iter()
                    .map(|(b, _)| b),
            );
        }
        arrived.extend(down.release_due(now_ms(tick)).into_iter().map(|(b, _)| b));
        for bytes in arrived {
            interp.receive(&bytes).expect("a delivered packet decodes");
            let applied = tap.decode(&bytes).expect("the tap decodes");
            let near_now: Vec<bool> = applied
                .updated
                .iter()
                .map(|id| {
                    u32::from_net_id(*id)
                        .is_some_and(|k| k != 0 && army.position(k).distance(army.position(0)) <= run.near_m)
                })
                .collect();
            // A packet older than one already decoded (the link reorders) only stores a
            // baseline: it applies nothing, so it says nothing about what the sender packed.
            let newest = tap.last_seq() == Some(applied.seq);
            if measuring && newest {
                out.packets_in += 1;
                let own = 0u32.net_id();
                if !applied.updated.contains(&own) && !applied.added.contains(&own) {
                    out.packets_without_own += 1;
                }
                updates += applied.updated.len() as u64;
                near_updates += near_now.iter().filter(|n| **n).count() as u64;
            }
            for id in applied.updated.iter().chain(&applied.added) {
                let Some(key) = u32::from_net_id(*id) else {
                    continue;
                };
                let prev = last_applied.insert(key, tick);
                if measuring && let Some(prev) = prev {
                    out.max_gap = out.max_gap.max(tick - prev);
                }
            }
            for id in &applied.added {
                if let Some(at) = pending_spawns
                    .iter()
                    .position(|s| u32::from_net_id(*id) == Some(s.0))
                {
                    out.spawn_delay_sends.push(pending_spawns.swap_remove(at).1);
                }
            }
        }
        interp.advance(1.0);
        if !run.no_acks
            && let Some(ack) = interp.ack()
        {
            let mut acks = up.process(ack.to_bytes().to_vec(), addr(), now_ms(tick));
            acks.extend(up.release_due(now_ms(tick)));
            for (bytes, _) in acks {
                let ack = ExternalAck::from_bytes(&bytes).expect("16 bytes");
                rep.ack(peer, ack).expect("ack");
            }
        }
        if measuring {
            let own = army.position(0);
            for key in army.keys() {
                let truth = army.position(key);
                let shown = match interp.latest(key, &mut latest).and(latest.get(POS)) {
                    Some(FieldValue::Vec3(v)) => *v,
                    _ => continue,
                };
                let err = shown.distance(truth);
                if key == 0 {
                    own_err.push(err);
                } else if truth.distance(own) <= run.near_m {
                    near_err.push(err);
                    near_samples += 1;
                }
            }
        }
    }
    let seconds = f64::from(run.moving - run.warmup) / run.tick_hz;
    let units = f64::from(run.units);
    out.bytes_per_s = measured_bytes as f64 / seconds;
    out.states_per_s = updates as f64 / seconds / units;
    // Near entities per tick on average, from the error samples.
    let near_mean = near_samples as f64 / f64::from(run.moving - run.warmup);
    out.near_states_per_s = near_updates as f64 / seconds / near_mean.max(1.0);
    out.near_err_p50 = percentile(&mut near_err, 0.5);
    out.near_err_p99 = percentile(&mut near_err, 0.99);
    out.own_err_p99 = percentile(&mut own_err, 0.99);
    out.total_allowed = f64::from(sends) * f64::from(run.rate) / send_hz;
    out.counters = rep.counters(peer).expect("counters");

    // Convergence: the client holds every entity at the server's quantized state.
    let schema = schema();
    out.converged = army.keys().all(|key| {
        let mut f = Vec::new();
        army.record(key, &mut f);
        let expected = schema
            .quantize_snapshot(&WorldSnapshot::new(vec![EntitySnapshot::new(key.net_id(), f)]))
            .expect("quantize");
        interp.latest(key, &mut latest).is_some()
            && expected.entities.first().is_some_and(|e| e.fields == latest)
    });
    out
}

fn deferral() -> ExternalBudgetOrder {
    ExternalBudgetOrder::Deferral(DeferralOrder::default())
}

#[test]
fn tiers_pack_before_scores_and_bypass_before_every_tier() {
    let scores = [0.0, 1e-30, 0.5, 1.0, 1e6, f32::MAX, f32::INFINITY, f32::NAN, -3.0];
    let tiers = [
        DeferTier::Spill,
        DeferTier::Normal,
        DeferTier::InFlight,
        DeferTier::Overdue,
    ];
    for (i, lower) in tiers.iter().enumerate() {
        for higher in &tiers[i + 1..] {
            for a in scores {
                for b in scores {
                    assert!(
                        tier_priority(*higher, a) > tier_priority(*lower, b),
                        "{higher:?}({a}) must pack before {lower:?}({b})"
                    );
                }
            }
        }
    }
    for tier in tiers {
        for s in scores {
            assert!(
                tier_priority(tier, s) < u32::MAX,
                "{tier:?}({s}) reaches the bypass priority"
            );
        }
        // Within a tier a larger score packs first.
        assert!(tier_priority(tier, 2.0) > tier_priority(tier, 1.0));
        assert!(tier_priority(tier, 100.0) > tier_priority(tier, 99.0));
    }
    let order = DeferralOrder::default();
    // Overdue counts from the newest send, so it outranks a record in flight.
    assert_eq!(tier_of(&order, 10_000, true), DeferTier::Overdue);
    assert_eq!(
        tier_of(&order, order.max_stale_ticks - 1, true),
        DeferTier::InFlight
    );
    assert_eq!(tier_of(&order, order.max_stale_ticks, false), DeferTier::Overdue);
    assert_eq!(
        tier_of(&order, order.max_stale_ticks - 1, false),
        DeferTier::Normal
    );
}

#[test]
fn drift_ranks_near_fast_stale_and_in_view_entities_first() {
    let order = DeferralOrder::default();
    let facing = Some(Vec3::new(0.0, 0.0, -1.0));
    let ahead = |d: f32| Some(Vec3::new(0.0, 0.0, -d));
    let behind = |d: f32| Some(Vec3::new(0.0, 0.0, d));
    let score = |stale: f32, speed: f32, d: f32, to: Option<Vec3>| {
        drift_score(&order, stale, speed, Some(d), to, facing)
    };
    // Nearer ranks higher, down to near_m (closer than that ranks the same).
    assert!(score(1.0, 5.0, 60.0, behind(60.0)) > score(1.0, 5.0, 500.0, behind(500.0)));
    assert_eq!(
        score(1.0, 5.0, 5.0, behind(5.0)),
        score(1.0, 5.0, 30.0, behind(30.0))
    );
    // Faster and staler rank higher; a still entity still grows with staleness.
    assert!(score(1.0, 9.0, 100.0, behind(100.0)) > score(1.0, 2.0, 100.0, behind(100.0)));
    assert!(score(2.0, 0.0, 100.0, behind(100.0)) > score(1.0, 0.0, 100.0, behind(100.0)));
    // In view ranks above behind at the same distance, by the weight.
    let front = score(1.0, 5.0, 100.0, ahead(100.0));
    let back = score(1.0, 5.0, 100.0, behind(100.0));
    assert!((front / back - order.in_view_weight).abs() < 1e-4);
    // Height does not matter (+Y up: the ground plane only); no facing weights nothing.
    let up = drift_score(
        &order,
        1.0,
        5.0,
        Some(100.0),
        Some(Vec3::new(0.0, 100.0, -1.0)),
        facing,
    );
    assert_eq!(up, front);
    let none = drift_score(&order, 1.0, 5.0, Some(100.0), ahead(100.0), None);
    assert_eq!(none, back);
    // Bad inputs rank finite.
    assert!(drift_score(&order, 1.0, f32::NAN, None, None, Some(Vec3::NAN)).is_finite());
}

#[test]
fn deferral_settings_are_validated() {
    let with = |order: DeferralOrder| ExternalConfig {
        budget_order: ExternalBudgetOrder::Deferral(order),
        ..ExternalConfig::default()
    };
    assert!(with(DeferralOrder::default()).validate().is_ok());
    let bad = [
        (
            DeferralOrder {
                max_stale_ticks: 0,
                ..DeferralOrder::default()
            },
            "budget_order.max_stale_ticks",
        ),
        (
            DeferralOrder {
                near_m: 0.0,
                ..DeferralOrder::default()
            },
            "budget_order.near_m",
        ),
        (
            DeferralOrder {
                in_view_weight: 0.5,
                ..DeferralOrder::default()
            },
            "budget_order.in_view_weight",
        ),
        (
            DeferralOrder {
                view_cos: f32::NAN,
                ..DeferralOrder::default()
            },
            "budget_order.view_cos",
        ),
        (
            DeferralOrder {
                in_flight_share: 1.5,
                ..DeferralOrder::default()
            },
            "budget_order.in_flight_share",
        ),
    ];
    for (order, field) in bad {
        match with(order).validate() {
            Err(ExternalError::InvalidConfig { field: f, .. }) => assert_eq!(f, field),
            other => panic!("{field}: {other:?}"),
        }
    }
}

/// Saturated (400 moving units at 8 KB/s, a clean link): under the deferral order every packet
/// carries the own unit, a unit spawned mid-run arrives in the next packet, nothing goes stale
/// past the overdue limit plus one round of the overdue tier, the byte total keeps to the rate
/// (one datagram of debt at most), and everything converges once the army stops. Under the
/// default order the own unit misses packets and no deferral tier is counted.
#[test]
fn deferral_order_keeps_own_and_new_units_current_and_culls_nothing() {
    let run = Run::new(deferral(), 8192);
    let o = run_army(&run, &[600, 900]);
    assert!(o.counters.omitted > 0, "the budget never bound: {:?}", o.counters);
    assert!(o.packets_in > 200, "packets after the warm-up: {}", o.packets_in);
    assert_eq!(
        o.packets_without_own, 0,
        "{} of {} packets lacked the own unit",
        o.packets_without_own, o.packets_in
    );
    assert_eq!(o.spawn_delay_sends, vec![1, 1], "sends until a spawn applied");
    let limit = DeferralOrder::default().max_stale_ticks;
    // Overdue entities drain stalest first at about a packet's worth per send: 400 units over
    // ~20 records per send is 20 sends (40 ticks); twice that covers the slack.
    assert!(
        o.max_gap <= limit + 120,
        "an entity waited {} ticks between applied records (limit {limit})",
        o.max_gap
    );
    assert!(
        o.counters.defer_sent[1] > 0,
        "no overdue record: {:?}",
        o.counters.defer_sent
    );
    assert!(
        o.total_bytes as f64 <= o.total_allowed + 1200.0,
        "{} bytes, the rate allows {:.0} plus one datagram",
        o.total_bytes,
        o.total_allowed
    );
    assert!(
        o.total_bytes as f64 >= 0.85 * o.total_allowed,
        "{} bytes of {:.0}: the carry starved the stream",
        o.total_bytes,
        o.total_allowed
    );
    assert!(o.converged, "the client did not converge after the army stopped");

    let base = run_army(&Run::new(ExternalBudgetOrder::Priority, 8192), &[]);
    assert_eq!(base.counters.defer_sent, [0; 5]);
    assert!(
        base.packets_without_own > 0,
        "the default order carried the own unit in every packet: the run is not saturated"
    );
    assert!(base.converged);
    assert!(
        base.total_bytes as f64 <= base.total_allowed,
        "the default order overspent: {} of {:.0}",
        base.total_bytes,
        base.total_allowed
    );
}

/// The same, on a delayed lossy link (records stay in flight for several sends; some are lost):
/// still nothing is culled and everything converges.
#[test]
fn deferral_order_culls_nothing_on_a_lossy_delayed_link() {
    let mut link = ConditionerConfig::from_profile("bad").expect("bad");
    link.seed = 41;
    let run = Run {
        link,
        ..Run::new(deferral(), 8192)
    };
    let o = run_army(&run, &[]);
    assert!(o.counters.omitted > 0);
    let limit = DeferralOrder::default().max_stale_ticks;
    // Plus the link: 180 ms each way and a lost record's resend.
    assert!(
        o.max_gap <= limit + 240,
        "an entity waited {} ticks between applied records (limit {limit})",
        o.max_gap
    );
    assert!(
        o.counters.defer_sent[2] > 0,
        "no in-flight record: {:?}",
        o.counters.defer_sent
    );
    assert!(o.converged, "the client did not converge after the army stopped");
}

/// With no acknowledgement ever, every sent entity stays in flight: past their share they spill
/// below the normal tier but are still sent (the budget is used, not withheld).
#[test]
fn in_flight_past_the_share_spill_but_are_still_sent() {
    let run = Run {
        no_acks: true,
        moving: 600,
        settle: 0,
        warmup: 120,
        ..Run::new(deferral(), 8192)
    };
    let o = run_army(&run, &[]);
    let d = o.counters.defer_sent;
    assert!(d[2] > 0 && d[4] > 0, "in-flight and spill records: {d:?}");
    assert!(
        o.total_bytes as f64 >= 0.85 * o.total_allowed,
        "{} bytes of {:.0}: spilled records were withheld",
        o.total_bytes,
        o.total_allowed
    );
    assert!(o.total_bytes as f64 <= o.total_allowed + 1200.0);
}

#[test]
fn downstream_cap_gives_state_four_fifths_above_the_floor() {
    assert_eq!(DownstreamCap::new(125_000).state_rate(), 100_000);
    assert_eq!(
        DownstreamCap::new(10_000).state_rate(),
        DownstreamCap::DEFAULT_FLOOR
    );
    let no_floor = DownstreamCap {
        bytes_per_second: 10_000,
        floor: 0,
    };
    assert_eq!(no_floor.state_rate(), 8_000);
    assert_eq!(
        DownstreamCap::new(u32::MAX).state_rate(),
        (u64::from(u32::MAX) * 4 / 5) as u32
    );

    let config = ExternalConfig {
        rate: 32_000,
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema(), config).expect("new");
    let peer = PeerId(3);
    rep.add_client(peer).expect("client");
    let rate = |rep: &ExternalReplication<u32>| rep.stats().clients.first().map(|c| c.rate);
    assert_eq!(rate(&rep), Some(32_000));
    rep.set_downstream_cap(peer, Some(DownstreamCap::new(25_000)))
        .expect("cap");
    assert_eq!(rate(&rep), Some(20_000));
    rep.set_downstream_cap(peer, Some(no_floor)).expect("cap");
    assert_eq!(rate(&rep), Some(8_000));
    // The cap and the allowance both bind; the lower one wins.
    rep.set_allowance(peer, Some(6_000)).expect("allowance");
    assert_eq!(rate(&rep), Some(6_000));
    rep.set_allowance(peer, None).expect("allowance");
    rep.set_downstream_cap(peer, None).expect("cap");
    assert_eq!(rate(&rep), Some(32_000));
    assert!(rep.set_downstream_cap(PeerId(9), None).is_err());
    assert!(rep.set_owned(PeerId(9), &[1]).is_err());
    assert!(rep.set_facing(PeerId(9), None).is_err());
}

fn sample(now_ms: u64, rtt_ms: f32, loss: f32, sent_bps: f32) -> PaceSample {
    PaceSample {
        now_ms,
        rtt_ms,
        loss,
        sent_bps,
        interrupted: false,
    }
}

#[test]
fn state_pace_cuts_only_when_delay_and_loss_both_rise() {
    let config = StatePaceConfig::default();
    let mut pace = StatePace::new(config);
    assert_eq!(pace.rate(), config.start);
    let full = config.ceiling as f32;
    // Base round trip 60 ms (not a LAN: no jump).
    pace.sample(sample(0, 60.0, 0.0, 0.0));
    assert_eq!(pace.rate(), config.start);
    assert_eq!(pace.base_rtt_ms(), Some(60.0));
    // Loss alone: no cut.
    pace.sample(sample(1_000, 70.0, 0.2, 0.0));
    // Delay alone: no cut.
    pace.sample(sample(2_000, 400.0, 0.0, 0.0));
    assert_eq!((pace.rate(), pace.cuts()), (config.start, 0));
    // Both: a cut by a quarter.
    pace.sample(sample(3_000, 400.0, 0.06, full));
    assert_eq!((pace.rate(), pace.cuts()), (config.start * 3 / 4, 1));
    let cut = pace.rate();
    // Held: no probe within hold_ms of the cut, however full the rate.
    for t in [4_000, 5_000, 6_000, 7_000] {
        pace.sample(sample(t, 60.0, 0.0, full));
        assert_eq!(pace.rate(), cut, "probed at {t} ms during the hold");
    }
    // After the hold: a probe by a quarter, but only when the rate is half used.
    pace.sample(sample(8_000, 60.0, 0.0, cut as f32 / 4.0));
    assert_eq!(pace.rate(), cut);
    pace.sample(sample(9_000, 60.0, 0.0, cut as f32));
    assert_eq!((pace.rate(), pace.probes()), (cut * 5 / 4, 1));
    // Samples closer than sample_ms change nothing.
    let r = pace.rate();
    pace.sample(sample(9_500, 900.0, 0.9, full));
    assert_eq!(pace.rate(), r);
    // Interrupted and non-finite samples change nothing (not even the base round trip).
    pace.sample(PaceSample {
        interrupted: true,
        ..sample(20_000, 1.0, 0.9, full)
    });
    pace.sample(sample(21_000, f32::NAN, 0.9, full));
    pace.sample(sample(22_000, -5.0, 0.9, full));
    assert_eq!(pace.rate(), r);
    assert_eq!(pace.base_rtt_ms(), Some(60.0));
    // Repeated cuts stop at the floor; repeated probes at the ceiling.
    let mut t = 30_000;
    for _ in 0..40 {
        pace.sample(sample(t, 900.0, 0.5, full));
        t += 1_000;
    }
    assert_eq!(pace.rate(), config.floor);
    t += config.hold_ms;
    for _ in 0..40 {
        pace.sample(sample(t, 60.0, 0.0, full));
        t += 1_000;
    }
    assert_eq!(pace.rate(), config.ceiling);
    // A lower ceiling pulls the rate down at once.
    pace.set_ceiling(40_000);
    assert_eq!(pace.rate(), 40_000);
}

#[test]
fn state_pace_jumps_to_the_ceiling_on_a_lan() {
    let config = StatePaceConfig::default();
    let mut pace = StatePace::new(config);
    pace.sample(sample(0, 2.0, 0.0, 0.0));
    assert_eq!(pace.rate(), config.ceiling);
    // Only the first sample jumps.
    let mut slow = StatePace::new(config);
    slow.sample(sample(0, 80.0, 0.0, 0.0));
    slow.sample(sample(1_000, 2.0, 0.0, 0.0));
    assert_eq!(slow.rate(), config.start);
    // A start outside floor..=ceiling is clamped.
    let odd = StatePace::new(StatePaceConfig { start: 1, ..config });
    assert_eq!(odd.rate(), config.floor);
}

/// The numbers of ADR-16250: the army bench (400 units, 32 KiB/s, `home` link) and a 1 Mbit
/// impaired link (`bad` profile, the downstream cap's state share, 60 sends a second), each
/// without and with the deferral order. Prints a table; run with `--ignored --nocapture`.
#[test]
#[ignore = "prints the ADR-16250 numbers table"]
fn deferral_numbers() {
    let home = ConditionerConfig::from_profile("home").expect("home");
    let bad = ConditionerConfig::from_profile("bad").expect("bad");
    let mbit = DownstreamCap::new(125_000).state_rate();
    let cases = [
        ("army400 32 KiB/s home", 32 * 1024, 2, home),
        ("army400 1 Mbit bad", mbit, 1, bad),
    ];
    println!(
        "| case | order | bytes/s | states/s/entity | near states/s/entity | near err p50 m | near err p99 m | own err p99 m | max gap s | own missing packets |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for (name, rate, send_every, link) in cases {
        for (label, order) in [
            ("priority", ExternalBudgetOrder::Priority),
            ("deferral", deferral()),
        ] {
            let run = Run {
                link: link.clone(),
                send_every,
                moving: 3600,
                warmup: 600,
                ..Run::new(order, rate)
            };
            let o = run_army(&run, &[]);
            println!(
                "| {name} | {label} | {:.0} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {}/{} |",
                o.bytes_per_s,
                o.states_per_s,
                o.near_states_per_s,
                o.near_err_p50,
                o.near_err_p99,
                o.own_err_p99,
                f64::from(o.max_gap) / run.tick_hz,
                o.packets_without_own,
                o.packets_in,
            );
        }
    }
}
