// SPDX-License-Identifier: MPL-2.0
//! Shared base tests: byte equality with the per-recipient encoder over naively built snapshots, end to
//! end reproduction by the receiver half, non-interference of hidden state, and typed refusals.

use std::collections::BTreeMap;

use super::*;
use crate::range_delta::encode_range_delta;

const UNIT: u32 = 1;
const SHOT: u32 = 2;
/// The first private kind.
const PRIVATE: u32 = 10;
const ECONOMY: u32 = 10;
const CLOAKED: u32 = 11;

type Ranges = BTreeMap<RangeKey, Vec<u8>>;
type Masked = BTreeMap<RangeKey, (u64, Vec<u8>)>;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

fn snapshot(ranges: &Ranges) -> RangeSnapshot {
    let mut out = RangeSnapshot::new();
    for (key, bytes) in ranges {
        assert_eq!(out.push(*key, bytes), Ok(()));
    }
    out
}

fn ranges(snapshot: &RangeSnapshot) -> Ranges {
    snapshot.iter().map(|(k, b)| (k, b.to_vec())).collect()
}

/// Steps the public ranges once. Every range depends on all the others and on its own bytes, so a step
/// from an input that differs anywhere differs everywhere; shots also expire.
fn step_once(world: &Ranges) -> Ranges {
    let mut field = 0u64;
    for (key, bytes) in world {
        for (i, b) in bytes.iter().enumerate() {
            field = field
                .wrapping_mul(31)
                .wrapping_add(key.sub ^ u64::from(*b).wrapping_shl(i as u32 % 56));
        }
    }
    let mut out = Ranges::new();
    for (key, bytes) in world {
        let mut bytes = bytes.clone();
        if key.kind == SHOT {
            match bytes.first_mut() {
                Some(life) if *life > 0 => *life -= 1,
                _ => continue,
            }
        }
        if let Some(last) = bytes.last_mut() {
            *last = last.wrapping_add((field % 3) as u8);
        }
        out.insert(*key, bytes);
    }
    out
}

fn step(world: &RangeSnapshot, ticks: u32) -> RangeSnapshot {
    let mut world = ranges(world);
    for _ in 0..ticks {
        world = step_once(&world);
    }
    snapshot(&world)
}

/// The true world: public ranges the seats predict, and private ones with masks.
#[derive(Clone, Default)]
struct Truth {
    public: Ranges,
    private: Masked,
}

impl Truth {
    fn new(rng: &mut Rng) -> Self {
        let mut truth = Self::default();
        for sub in 0..12 {
            truth.public.insert(RangeKey::new(UNIT, sub), rng.bytes(20));
        }
        for sub in 0..6 {
            let mask = 1 << (sub % 3);
            truth
                .private
                .insert(RangeKey::new(ECONOMY, sub), (mask, rng.bytes(24)));
        }
        truth
    }

    /// Advances `ticks`, then perturbs the world the way inputs and hidden units do: edits, resizes, new
    /// and lost ranges, units cloaking and uncloaking, reveals and revocations.
    fn advance(&mut self, rng: &mut Rng, ticks: u32) {
        for _ in 0..ticks {
            self.public = step_once(&self.public);
        }
        for bytes in self.public.values_mut() {
            if rng.one_in(3) {
                let len = bytes.len() as u64;
                if let Some(b) = bytes.get_mut(rng.below(len) as usize) {
                    *b = rng.next() as u8;
                }
            }
            if rng.one_in(12) {
                bytes.extend(rng.bytes(3));
                bytes.truncate(40);
            }
        }
        if rng.one_in(2) {
            let mut shot = rng.bytes(9);
            shot[0] = 6;
            self.public.insert(RangeKey::new(SHOT, rng.below(20)), shot);
        }
        let sub = rng.below(12);
        let (open, cloaked) = (RangeKey::new(UNIT, sub), RangeKey::new(CLOAKED, sub));
        if rng.one_in(3) {
            if let Some(bytes) = self.public.remove(&open) {
                self.private.insert(cloaked, (1 << (sub % 3), bytes));
            } else if let Some((_, bytes)) = self.private.remove(&cloaked) {
                self.public.insert(open, bytes);
            } else {
                self.public.insert(open, rng.bytes(20));
            }
        }
        if rng.one_in(20) {
            self.public.remove(&RangeKey::new(UNIT, rng.below(12)));
        }
        for (mask, bytes) in self.private.values_mut() {
            if rng.one_in(2) {
                *bytes = rng.bytes(24);
            }
            if rng.one_in(6) {
                *mask ^= 1 << rng.below(3);
            }
        }
    }

    fn target(&self, config: &SharedBaseConfig) -> SharedTarget {
        let mut target = SharedTarget::new(config);
        for (key, bytes) in &self.public {
            assert_eq!(target.push_public(*key, bytes), Ok(()));
        }
        for (key, (mask, bytes)) in &self.private {
            assert_eq!(target.push_private(*key, *mask, bytes), Ok(()));
        }
        target
    }
}

/// What the test itself records of a send, to rebuild each seat's snapshots without the module's code.
struct Record {
    public: Ranges,
    private: BTreeMap<PeerId, Ranges>,
}

/// An acknowledgement on its way: the send index it arrives at, the seat and the tick.
type Ack = (u32, PeerId, NetTick);

fn config() -> SharedBaseConfig {
    SharedBaseConfig {
        history: 8,
        max_lag_ticks: 18,
        ..SharedBaseConfig::new(PRIVATE)
    }
}

/// Runs a random session and checks every seat's packet against the per-recipient encoder and the
/// receiver half. Returns (packets on the base, full packets, packets with carried keys).
fn session(seed: u64, sends: u32) -> (u32, u32, u32) {
    let mut rng = Rng(seed);
    let config = config();
    let mut base = SharedBase::new(config);
    base.set_workers(1);
    let mut truth = Truth::new(&mut rng);
    let mut masks: BTreeMap<PeerId, u64> = BTreeMap::new();
    let mut mirrors: BTreeMap<PeerId, SharedBaseMirror> = BTreeMap::new();
    let mut records: BTreeMap<NetTick, Record> = BTreeMap::new();
    let mut acks: Vec<Ack> = Vec::new();
    let mut seen = (0, 0, 0);
    for peer in 0..5 {
        masks.insert(PeerId(peer), 1 << (peer % 3));
        assert!(base.add_seat(PeerId(peer), 1 << (peer % 3)));
        mirrors.insert(PeerId(peer), SharedBaseMirror::new(config));
    }
    for send in 1..=sends {
        let tick = NetTick(send * 3);
        truth.advance(&mut rng, 3);
        acks.retain(|&(due, peer, tick)| {
            if due <= send {
                base.ack(peer, tick);
            }
            due > send
        });
        if rng.one_in(5) {
            let peer = PeerId(rng.below(5) as u32);
            if let Some(mask) = masks.get_mut(&peer) {
                *mask = 1 << rng.below(3);
                assert!(base.set_seat_mask(peer, *mask));
            }
        }
        if rng.one_in(15) {
            // The same peer id leaves and joins again: nothing of the old seat may be reused.
            let peer = PeerId(rng.below(5) as u32);
            assert!(base.remove_seat(peer));
            assert!(base.add_seat(peer, masks[&peer]));
            mirrors.insert(peer, SharedBaseMirror::new(config));
            acks.retain(|&(_, p, _)| p != peer);
        }

        let mut all: Vec<RangeKey> = Vec::new();
        let mut own: BTreeMap<PeerId, Vec<RangeKey>> = BTreeMap::new();
        let keys: Vec<RangeKey> = truth.public.keys().chain(truth.private.keys()).copied().collect();
        for &key in &keys {
            if rng.one_in(10) {
                base.defer_all(key);
                all.push(key);
            }
            for &peer in masks.keys() {
                if rng.one_in(25) {
                    assert!(base.defer(peer, key));
                    own.entry(peer).or_default().push(key);
                }
            }
        }

        let begun = base.begin(tick);
        assert!(begun.is_ok(), "{begun:?}");
        let predicted = begun
            .ok()
            .flatten()
            .map(|s| (s.base_tick, s.ticks, step(s.public, s.ticks)));
        let target = truth.target(&config);
        let prediction = predicted.as_ref().map(|(_, steps, public)| SharedPrediction {
            public,
            steps: *steps,
        });
        assert_eq!(base.send(prediction, &target), Ok(()));

        // The shared public state, by the rule: predicted where any seat on the base was left out.
        let deferred = |peer: PeerId, key: &RangeKey| {
            all.contains(key) || own.get(&peer).is_some_and(|keys| keys.contains(key))
        };
        let on_base: Vec<PeerId> = masks
            .keys()
            .copied()
            .filter(|p| base.delta(*p).is_some_and(|d| d.packet.base_tick.is_some()))
            .collect();
        let predicted_ranges = predicted.as_ref().map(|(_, _, p)| ranges(p)).unwrap_or_default();
        let mut shared = truth.public.clone();
        if predicted.is_some() {
            for key in truth.public.keys() {
                if all.contains(key) || on_base.iter().any(|p| deferred(*p, key)) {
                    match predicted_ranges.get(key) {
                        Some(bytes) => shared.insert(*key, bytes.clone()),
                        None => shared.remove(key),
                    };
                }
            }
        }

        let mut record = Record {
            public: shared.clone(),
            private: BTreeMap::new(),
        };
        for (&peer, &mask) in &masks {
            let Some(delta) = base.delta(peer) else {
                panic!("seat {peer:?} has no packet: {:?}", base.seat_error(peer));
            };
            let packet = delta.packet;
            assert_eq!(packet.tick, tick);
            // The seat's base and target, each built whole as the per-recipient path needs them.
            let mut old = Ranges::new();
            let mut new = Ranges::new();
            if let Some(base_tick) = packet.base_tick {
                assert_eq!(predicted.as_ref().map(|p| p.0), Some(base_tick));
                old.extend(records[&base_tick].private[&peer].clone());
                for (key, bytes) in &truth.public {
                    if !deferred(peer, key) {
                        new.insert(*key, bytes.clone());
                    } else if let Some(bytes) = predicted_ranges.get(key) {
                        new.insert(*key, bytes.clone());
                    }
                }
            } else {
                new.extend(shared.clone());
            }
            let mut private = Ranges::new();
            for (key, (range_mask, bytes)) in &truth.private {
                if range_mask & mask == 0 {
                    continue;
                }
                if !deferred(peer, key) {
                    private.insert(*key, bytes.clone());
                } else if let Some(held) = old.get(key) {
                    private.insert(*key, held.clone());
                }
            }
            if packet.base_tick.is_some() {
                old.extend(predicted_ranges.clone());
            }
            new.extend(private.clone());
            record.private.insert(peer, private);
            let (old, new) = (snapshot(&old), snapshot(&new));
            let expected = encode_range_delta(
                &new,
                packet.base_tick.map(|_| &old),
                DeltaTarget::Shared,
                config.delta,
            );
            assert_eq!(
                Ok(packet.delta),
                expected.as_deref(),
                "seed {seed}, tick {tick:?}, {peer:?}"
            );

            seen.0 += u32::from(packet.base_tick.is_some());
            seen.1 += u32::from(packet.base_tick.is_none());
            seen.2 += u32::from(!packet.carried.is_empty());
            if rng.one_in(6) {
                continue;
            }
            // Delivered: the receiver steps its own copy and must land on the same state.
            let Some(mirror) = mirrors.get_mut(&peer) else {
                continue;
            };
            let input = mirror.step_input(&packet);
            assert!(input.is_ok(), "{input:?}");
            let local = input.ok().flatten().map(|s| step(s.public, s.ticks));
            assert_eq!(mirror.apply(&packet, local.as_ref()), Ok(&new));
            if !rng.one_in(8) {
                acks.push((send + 1 + rng.below(2) as u32, peer, tick));
            }
        }
        records.insert(tick, record);
        let stats = base.stats();
        assert_eq!(stats.steps_last, predicted.as_ref().map_or(0, |p| p.1));
        assert!(records[&tick].public == shared);
    }
    seen
}

#[test]
fn packets_equal_the_per_recipient_encoder_and_reproduce_on_the_receiver() {
    let mut total = (0, 0, 0);
    for seed in 1..=60 {
        let seen = session(0x9E37_79B9 * seed, 60);
        total = (total.0 + seen.0, total.1 + seen.1, total.2 + seen.2);
    }
    // The random sessions must exercise all three cases, not pass by never reaching them.
    assert!(total.0 > 5_000, "{total:?}");
    assert!(total.1 > 200, "{total:?}");
    assert!(total.2 > 1_000, "{total:?}");
}

/// One packet of a watched seat, owned so whole sessions compare.
#[derive(PartialEq)]
struct WatchedPacket {
    tick: u32,
    base_tick: Option<u32>,
    delta: Vec<u8>,
    carried: Vec<RangeKey>,
}

/// The packets of one seat over a session whose other ranges differ by `secret_seed` only where they are
/// hidden from it.
fn watched_packets(seed: u64, secret_seed: u64, workers: usize) -> Vec<WatchedPacket> {
    let watched = PeerId(0);
    let mut rng = Rng(seed);
    let mut secret = Rng(secret_seed);
    let config = config();
    let mut base = SharedBase::new(config);
    base.set_workers(workers);
    let mut truth = Truth::new(&mut rng);
    let mut mask = 1u64;
    for peer in 0..5 {
        base.add_seat(PeerId(peer), 1 << (peer % 3));
    }
    let mut packets = Vec::new();
    for send in 1..=80u32 {
        let tick = NetTick(send * 3);
        truth.advance(&mut rng, 3);
        if rng.one_in(6) {
            mask = 1 << rng.below(3);
            base.set_seat_mask(watched, mask);
        }
        // Rewrite everything the watched seat may not see: bytes, lengths, masks, presence and new keys.
        let mut world = truth.clone();
        world
            .private
            .retain(|_, (m, _)| *m & mask != 0 || !secret.one_in(4));
        for (m, bytes) in world.private.values_mut() {
            if *m & mask == 0 {
                let len = 1 + secret.below(60) as usize;
                *bytes = secret.bytes(len);
                *m = secret.next() & !mask;
            }
        }
        for _ in 0..secret.below(6) {
            let len = secret.below(60) as usize;
            let key = RangeKey::new(CLOAKED + secret.below(3) as u32, 100 + secret.below(50));
            world
                .private
                .insert(key, (secret.next() & !mask, secret.bytes(len)));
        }
        for &key in world.public.keys() {
            if rng.one_in(12) {
                base.defer(PeerId(rng.below(5) as u32), key);
            }
        }
        for &key in truth.private.keys() {
            if rng.one_in(6) {
                base.defer(watched, key);
            }
        }
        for &key in world.private.keys() {
            // Other seats' private deferrals are theirs alone.
            if secret.one_in(4) {
                base.defer(PeerId(1 + secret.below(4) as u32), key);
            }
        }
        let predicted = base
            .begin(tick)
            .ok()
            .flatten()
            .map(|s| (s.ticks, step(s.public, s.ticks)));
        let prediction = predicted.as_ref().map(|(steps, public)| SharedPrediction {
            public,
            steps: *steps,
        });
        assert_eq!(base.send(prediction, &world.target(&config)), Ok(()));
        if let Some(delta) = base.delta(watched) {
            packets.push(WatchedPacket {
                tick: delta.packet.tick.0,
                base_tick: delta.packet.base_tick.map(|t| t.0),
                delta: delta.packet.delta.to_vec(),
                carried: delta.packet.carried.to_vec(),
            });
        }
        for peer in 0..5 {
            if !rng.one_in(4) {
                base.ack(PeerId(peer), tick);
            }
        }
    }
    packets
}

#[test]
fn hidden_state_does_not_change_one_byte_of_a_seats_packets() {
    for seed in 1..=30 {
        let plain = watched_packets(seed, 1, 1);
        assert_eq!(plain.len(), 80);
        assert!(plain.iter().filter(|p| p.base_tick.is_some()).count() > 40);
        for secret in 2..=4 {
            assert!(plain == watched_packets(seed, 0xD1CE * secret, 1), "seed {seed}");
        }
    }
}

#[test]
fn packets_do_not_depend_on_the_worker_count() {
    let serial = watched_packets(7, 7, 1);
    for workers in [0, 2, 3, 4, 8] {
        assert!(serial == watched_packets(7, 7, workers), "{workers} workers");
    }
}

fn has(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Sends `target` predicted by the unchanged base state, and returns each seat's packet bytes.
fn send_still(base: &mut SharedBase, tick: u32, target: &SharedTarget, seats: &[PeerId]) -> Vec<Vec<u8>> {
    let begun = base.begin(NetTick(tick));
    assert!(begun.is_ok(), "{begun:?}");
    let public = begun.ok().flatten().map(|s| s.public.clone());
    let prediction = public
        .as_ref()
        .map(|public| SharedPrediction { public, steps: 0 });
    assert_eq!(base.send(prediction, target), Ok(()));
    seats
        .iter()
        .map(|p| {
            base.delta(*p)
                .map(|d| d.packet.delta.to_vec())
                .unwrap_or_default()
        })
        .collect()
}

#[test]
fn a_revoked_reveal_leaves_no_trace() {
    const OWNER: PeerId = PeerId(1);
    const OTHER: PeerId = PeerId(2);
    let config = SharedBaseConfig::new(PRIVATE);
    let key = RangeKey::new(CLOAKED, 0xABCD_EF01_2345);
    let target = |mask: u64, secret: &[u8]| {
        let mut t = SharedTarget::new(&config);
        assert_eq!(t.push_public(RangeKey::new(UNIT, 1), b"open"), Ok(()));
        assert_eq!(t.push_private(key, mask, secret), Ok(()));
        t
    };
    // Whether the receiver got the packet that showed the range decides what the revocation sends.
    for reveal_received in [false, true] {
        let mut base = SharedBase::new(config);
        base.add_seat(OWNER, 1);
        base.add_seat(OTHER, 2);
        let both = [OWNER, OTHER];
        let first = send_still(&mut base, 1, &target(1, b"secret-one-aaaa"), &both);
        assert!(has(&first[0], b"secret-one-aaaa"));
        assert!(!has(&first[1], b"secret-one"));
        assert!(base.ack(OWNER, NetTick(1)) && base.ack(OTHER, NetTick(1)));

        let shown = send_still(&mut base, 2, &target(3, b"secret-two-bbbb"), &both);
        assert!(has(&shown[1], b"secret-two-bbbb"));
        if reveal_received {
            assert!(base.ack(OWNER, NetTick(2)) && base.ack(OTHER, NetTick(2)));
        }

        // Hidden again, and deferred for the seat that may no longer see it: visibility wins.
        assert!(base.defer(OTHER, key));
        let hidden = send_still(&mut base, 3, &target(1, b"secret-tri-cccc"), &both);
        let stats = base.delta(OTHER).map(|d| d.stats).unwrap_or_default();
        assert!(!has(&hidden[1], b"secret"));
        assert_eq!(stats.dropped, u32::from(reveal_received));
        assert_eq!((stats.inserted, stats.patched, stats.replaced), (0, 0, 0));
        assert_eq!(stats.target_ranges, 1);
        assert!(base.ack(OWNER, NetTick(3)) && base.ack(OTHER, NetTick(3)));

        let after = send_still(&mut base, 4, &target(1, b"secret-for-dddd"), &both);
        let stats = base.delta(OTHER).map(|d| d.stats).unwrap_or_default();
        assert!(!has(&after[1], b"secret"));
        assert_eq!((stats.kept, stats.dropped, stats.inserted), (1, 0, 0));
    }
}

#[test]
fn a_team_switch_swaps_private_state_without_another_step() {
    let config = SharedBaseConfig::new(PRIVATE);
    let mut target = SharedTarget::new(&config);
    assert_eq!(target.push_public(RangeKey::new(UNIT, 1), b"open"), Ok(()));
    assert_eq!(
        target.push_private(RangeKey::new(ECONOMY, 1), 1, b"team one"),
        Ok(())
    );
    assert_eq!(
        target.push_private(RangeKey::new(ECONOMY, 2), 2, b"team two"),
        Ok(())
    );
    let mut base = SharedBase::new(config);
    let seat = PeerId(9);
    base.add_seat(seat, 1);
    send_still(&mut base, 1, &target, &[seat]);
    assert!(base.ack(seat, NetTick(1)));
    assert!(base.set_seat_mask(seat, 2));
    let sent = send_still(&mut base, 2, &target, &[seat]);
    let stats = base.delta(seat).map(|d| d.stats).unwrap_or_default();
    assert_eq!((stats.kept, stats.dropped, stats.inserted), (1, 1, 1));
    assert!(has(&sent[0], b"team two") && !has(&sent[0], b"team one"));
}

#[test]
fn world_steps_do_not_grow_with_seats() {
    for seats in [1u32, 8, 20, 40] {
        let config = SharedBaseConfig::new(PRIVATE);
        let mut base = SharedBase::new(config);
        let mut rng = Rng(5);
        let mut truth = Truth::new(&mut rng);
        for peer in 0..seats {
            base.add_seat(PeerId(peer), 1 << (peer % 3));
        }
        for send in 0..40 {
            let tick = NetTick(send * 3);
            truth.advance(&mut rng, 3);
            let predicted = base
                .begin(tick)
                .ok()
                .flatten()
                .map(|s| (s.ticks, step(s.public, s.ticks)));
            let prediction = predicted.as_ref().map(|(steps, public)| SharedPrediction {
                public,
                steps: *steps,
            });
            assert_eq!(base.send(prediction, &truth.target(&config)), Ok(()));
            // A reliable ordered stream: queued is as good as received.
            for peer in 0..seats {
                assert!(base.ack(PeerId(peer), tick));
            }
        }
        let stats = base.stats();
        assert_eq!(stats.world_steps, 39 * 3, "{seats} seats");
        assert_eq!(stats.steps_per_tick, 1.0);
        assert!(stats.seats.iter().all(|s| s.full_sends == 1));
    }
}

#[test]
fn a_failed_step_keeps_earlier_frames_for_late_acks_and_retry() {
    for parallel in [false, true] {
        let config = SharedBaseConfig::new(PRIVATE);
        let target = SharedTarget::new(&config);
        let seats = [PeerId(1), PeerId(2)];
        let mut base = SharedBase::new(config);
        base.set_workers(2);
        for seat in seats {
            base.add_seat(seat, 1);
        }
        for tick in 1..=3 {
            send_still(&mut base, tick, &target, &seats);
        }
        assert!(base.ack(seats[0], NetTick(2)));
        assert!(base.ack(seats[1], NetTick(3)));
        let before = base.counters();
        let fail = |step: SharedBaseStep<'_>, _: &mut RangeSnapshot| {
            if step.base_tick == NetTick(2) {
                Err(SharedBaseError::UnknownBase { base_tick: 2 })
            } else {
                Ok(step.ticks)
            }
        };
        let result = if parallel {
            base.step_and_send_par(NetTick(4), &target, fail)
        } else {
            base.step_and_send(NetTick(4), &target, fail)
        };
        assert_eq!(result, Err(SharedBaseError::UnknownBase { base_tick: 2 }));
        assert_eq!(base.counters(), before);
        assert_eq!(base.send_steps(&[], &target), Err(SharedBaseError::NotBegun));
        // The failed plan would retire tick 1. Both seats can still acknowledge it
        // before the retry, which then needs only one prediction.
        for seat in seats {
            assert!(base.ack(seat, NetTick(1)), "parallel = {parallel}");
        }
        assert_eq!(
            base.step_and_send(NetTick(4), &target, |step, _| {
                assert_eq!((step.base_tick, step.seat_count), (NetTick(1), 2));
                Ok::<_, SharedBaseError>(step.ticks)
            }),
            Ok(())
        );
        assert_eq!(base.counters().distinct_bases, 1);
    }
}

#[test]
fn the_anchor_is_the_frame_most_seats_hold_and_never_moves_back() {
    let config = SharedBaseConfig {
        max_lag_ticks: 10,
        ..SharedBaseConfig::new(PRIVATE)
    };
    let target = SharedTarget::new(&config);
    let mut base = SharedBase::new(config);
    let seats = [PeerId(1), PeerId(2), PeerId(3)];
    for seat in seats {
        base.add_seat(seat, 1);
    }
    let anchor =
        |base: &mut SharedBase, tick: u32| base.begin(NetTick(tick)).ok().flatten().map(|s| s.base_tick.0);
    for tick in 1..=3 {
        send_still(&mut base, tick, &target, &seats);
    }
    assert!(seats.iter().all(|s| base.ack(*s, NetTick(1))));
    assert!(base.ack(seats[0], NetTick(3)) && base.ack(seats[1], NetTick(3)));
    assert_eq!(anchor(&mut base, 4), Some(1));
    assert!(base.ack(seats[2], NetTick(3)));
    assert_eq!(anchor(&mut base, 4), Some(3));
    assert!(!base.ack(seats[0], NetTick(1)), "a dropped frame takes no ack");
    assert!(!base.ack(PeerId(4), NetTick(3)), "no such seat");
    // Too old to step from: every seat starts over.
    assert_eq!(anchor(&mut base, 14), None);
}

#[test]
fn a_range_one_seat_defers_settles_when_a_send_reaches_all() {
    let config = SharedBaseConfig::new(PRIVATE);
    let key = RangeKey::new(UNIT, 1);
    let target = |bytes: &[u8]| {
        let mut t = SharedTarget::new(&config);
        assert_eq!(t.push_public(key, bytes), Ok(()));
        t
    };
    let seats = [PeerId(1), PeerId(2)];
    let mut base = SharedBase::new(config);
    for seat in seats {
        base.add_seat(seat, 1);
    }
    let ack_all = |base: &mut SharedBase, tick| seats.iter().all(|s| base.ack(*s, NetTick(tick)));
    send_still(&mut base, 1, &target(b"aaaa"), &seats);
    assert!(ack_all(&mut base, 1));
    for tick in 2..=3 {
        assert!(base.defer(seats[0], key));
        send_still(&mut base, tick, &target(b"bbbb"), &seats);
        assert_eq!(base.unsettled_keys(), &[(key, NetTick(2))]);
        let carried = |s: PeerId| base.delta(s).map(|d| d.packet.carried.to_vec());
        assert_eq!(carried(seats[0]), Some(Vec::new()));
        assert_eq!(carried(seats[1]), Some(vec![key]));
        assert_eq!(base.delta(seats[0]).map(|d| d.stats.kept), Some(1));
        assert_eq!(base.delta(seats[1]).map(|d| d.stats.kept), Some(0));
        assert!(ack_all(&mut base, tick));
    }
    send_still(&mut base, 4, &target(b"bbbb"), &seats);
    assert!(base.unsettled_keys().is_empty());
    assert!(ack_all(&mut base, 4));
    send_still(&mut base, 5, &target(b"bbbb"), &seats);
    assert!(
        seats
            .iter()
            .all(|s| base.delta(*s).is_some_and(|d| d.stats.kept == 1))
    );
}

#[test]
fn refusals_are_typed_and_change_nothing() {
    let config = SharedBaseConfig::new(PRIVATE);
    let open = RangeKey::new(UNIT, 1);
    let hidden = RangeKey::new(ECONOMY, 1);
    let mut target = SharedTarget::new(&config);
    assert_eq!(
        target.push_public(hidden, b"x"),
        Err(SharedBaseError::PrivateKey { key: hidden })
    );
    assert_eq!(
        target.push_private(open, 1, b"x"),
        Err(SharedBaseError::PublicKey { key: open })
    );
    assert_eq!(target.push_public(open, b"open"), Ok(()));
    assert!(matches!(
        target.push_public(open, b"open"),
        Err(SharedBaseError::Range(RangeDeltaError::KeyOrder { .. }))
    ));

    let mut base = SharedBase::new(config);
    let seat = PeerId(1);
    assert!(base.add_seat(seat, 1) && !base.add_seat(seat, 2));
    assert!(!base.set_seat_mask(PeerId(2), 1) && !base.defer(PeerId(2), open));
    assert!(!base.remove_seat(PeerId(2)));
    assert_eq!(base.send(None, &target), Err(SharedBaseError::NotBegun));
    assert!(matches!(base.begin(NetTick(5)), Ok(None)));
    let empty = RangeSnapshot::new();
    let nothing = SharedPrediction {
        public: &empty,
        steps: 0,
    };
    assert_eq!(
        base.send(Some(nothing), &target),
        Err(SharedBaseError::PredictionWithoutBase)
    );
    let other = SharedTarget::new(&SharedBaseConfig::new(3));
    assert_eq!(
        base.send(None, &other),
        Err(SharedBaseError::SplitMismatch {
            got: 3,
            expected: PRIVATE
        })
    );
    assert_eq!(base.send(None, &target), Ok(()));
    assert!(matches!(
        base.begin(NetTick(5)),
        Err(SharedBaseError::TickOrder { tick: 5, newest: 5 })
    ));
    assert!(base.ack(seat, NetTick(5)));
    assert!(matches!(base.begin(NetTick(6)), Ok(Some(_))));
    assert_eq!(
        base.send(None, &target),
        Err(SharedBaseError::PredictionMissing { base_tick: 5 })
    );
    let mut leaky = RangeSnapshot::new();
    assert_eq!(leaky.push(hidden, b"x"), Ok(()));
    let leaky = SharedPrediction {
        public: &leaky,
        steps: 1,
    };
    assert_eq!(
        base.send(Some(leaky), &target),
        Err(SharedBaseError::PrivateKey { key: hidden })
    );
    assert_eq!(base.send(Some(nothing), &target), Ok(()));

    let mut mirror = SharedBaseMirror::new(config);
    let Some(delta) = base.delta(seat) else {
        panic!("no packet");
    };
    assert!(matches!(
        mirror.step_input(&delta.packet),
        Err(SharedBaseError::UnknownBase { base_tick: 5 })
    ));
    assert_eq!(
        mirror.apply(&delta.packet, Some(&empty)).err(),
        Some(SharedBaseError::UnknownBase { base_tick: 5 })
    );
    let bad = SharedPacket {
        base_tick: None,
        carried: &[open],
        ..delta.packet
    };
    assert_eq!(
        mirror.apply(&bad, None).err(),
        Some(SharedBaseError::CarriedWithoutBase)
    );
    assert_eq!(mirror.tick(), None);
}

#[test]
fn a_seat_over_the_cap_fails_alone() {
    let mut config = SharedBaseConfig::new(PRIVATE);
    config.delta.max_snapshot_bytes = 16;
    let mut target = SharedTarget::new(&config);
    assert_eq!(target.push_public(RangeKey::new(UNIT, 1), &[1; 10]), Ok(()));
    assert_eq!(
        target.push_private(RangeKey::new(ECONOMY, 1), 2, &[2; 10]),
        Ok(())
    );
    let mut base = SharedBase::new(config);
    base.add_seat(PeerId(1), 1);
    base.add_seat(PeerId(2), 2);
    send_still(&mut base, 1, &target, &[]);
    assert!(base.delta(PeerId(1)).is_some() && base.delta(PeerId(2)).is_none());
    assert!(matches!(
        base.seat_error(PeerId(2)),
        Some(RangeDeltaError::SnapshotTooLarge { .. })
    ));
    assert!(base.ack(PeerId(1), NetTick(1)) && !base.ack(PeerId(2), NetTick(1)));
}

#[test]
fn published_stats_are_kept_by_label() {
    let config = SharedBaseConfig::new(PRIVATE);
    let mut base = SharedBase::new(config);
    base.add_seat(PeerId(3), 1);
    let mut target = SharedTarget::new(&config);
    let key = RangeKey::new(ECONOMY, 1);
    assert_eq!(target.push_private(key, 1, b"gold"), Ok(()));
    send_still(&mut base, 1, &target, &[]);
    let mut direct = NetSharedBaseStats::default();
    assert!(direct.publish("state", NetTick(1), base.stats()));
    assert_eq!(direct.aggregate_counters().and_then(|c| c.tick), Some(1));
    assert!(base.ack(PeerId(3), NetTick(1)));
    target.clear();
    assert_eq!(target.push_private(key, 1, b"iron"), Ok(()));
    assert!(base.defer(PeerId(3), key));
    send_still(&mut base, 2, &target, &[]);
    assert!(direct.publish("state", NetTick(2), base.stats()));
    let summary = direct.aggregate_counters().expect("published counters");
    assert_eq!(
        (summary.tick, summary.sends, summary.distinct_bases),
        (Some(2), 2, 1)
    );
    assert_eq!((summary.fallbacks_last, summary.fallbacks_total), (0, 1));

    let mut all = NetSharedBaseStats::default();
    assert!(base.publish_stats(&mut all, "state") && base.publish_stats(&mut all, "state"));
    let Some(entry) = all.get("state") else {
        panic!("not published");
    };
    assert_eq!((entry.tick, entry.publishes), (2, 2));
    let row = &entry.stats.seats[0];
    assert_eq!(
        (row.peer, row.overlay_ranges, row.overlay_bytes, row.deferred),
        (3, 1, 4, 1)
    );
    assert_eq!((row.on_base, row.acked_tick, row.kept), (true, Some(1), 1));
    for i in 1..NetSharedBaseStats::MAX_LABELS {
        assert!(base.publish_stats(&mut all, &format!("s{i}")));
    }
    assert!(!base.publish_stats(&mut all, "one too many"));
    assert!(all.remove("state") && !all.remove("state"));
    assert!(all.snapshot_counters("state").is_none());
    assert!(base.publish_counters(&mut all, "live"));
    assert!(all.snapshot_counters("live").is_none());
    assert!(!base.publish_stats(&mut all, "one too many"));
    assert!(base.publish_stats(&mut all, "live"));
    assert_eq!(all.snapshot_counters("live"), Some(base.counters()));
}

#[test]
fn multi_base_reconstructs_byte_identical_state_to_per_seat_with_masked_fields() {
    let config = SharedBaseConfig {
        history: 32,
        max_lag_ticks: 30,
        ..SharedBaseConfig::new(PRIVATE)
    };
    for seed in [11u64, 29, 73] {
        let mut rng = Rng(0x51A7_0000 ^ seed);
        let mut base = SharedBase::new(config);
        base.set_workers(1);
        base.set_max_bases(4);
        let mut truth = Truth::new(&mut rng);
        // Add 20 seats with distinct team + seat private masks and extra private ranges.
        let seat_count = 20u32;
        let mut masks: BTreeMap<PeerId, u64> = BTreeMap::new();
        let mut mirrors: BTreeMap<PeerId, SharedBaseMirror> = BTreeMap::new();
        let mut per_seat_history: BTreeMap<PeerId, BTreeMap<NetTick, RangeSnapshot>> = BTreeMap::new();
        let mut per_seat_acked: BTreeMap<PeerId, Option<NetTick>> = BTreeMap::new();
        for seat in 0..seat_count {
            let peer = PeerId(seat);
            let m = (1u64 << (seat % 4)) | (1u64 << (4 + seat));
            masks.insert(peer, m);
            assert!(base.add_seat(peer, m));
            mirrors.insert(peer, SharedBaseMirror::new(config));
            per_seat_history.insert(peer, BTreeMap::new());
            per_seat_acked.insert(peer, None);
            truth.private.insert(
                RangeKey::new(ECONOMY, 100 + u64::from(seat)),
                (1u64 << (4 + seat), rng.bytes(16)),
            );
        }

        let mut inflight: Vec<(u32, PeerId, NetTick)> = Vec::new();
        for send in 1..=48u32 {
            let tick = NetTick(send * 3);
            truth.advance(&mut rng, 3);
            for seat in 0..seat_count {
                if rng.one_in(3) {
                    truth.private.insert(
                        RangeKey::new(ECONOMY, 100 + u64::from(seat)),
                        (1u64 << (4 + seat), rng.bytes(16)),
                    );
                }
            }
            inflight.retain(|&(due, peer, ftick)| {
                if due <= send {
                    base.ack(peer, ftick);
                    per_seat_acked.insert(peer, Some(ftick));
                    false
                } else {
                    true
                }
            });
            // Occasionally switch a seat's team bit while keeping its unique seat bit.
            if rng.one_in(6) {
                let seat = rng.below(u64::from(seat_count - 2)) as u32;
                let peer = PeerId(seat);
                let new_mask = (1u64 << rng.below(4)) | (1u64 << (4 + seat));
                masks.insert(peer, new_mask);
                assert!(base.set_seat_mask(peer, new_mask));
            }
            // Exercise private deferrals on non-stalled seats.
            let mut deferred_private: BTreeMap<PeerId, Vec<RangeKey>> = BTreeMap::new();
            for seat in 0..(seat_count - 2) {
                let peer = PeerId(seat);
                let own_key = RangeKey::new(ECONOMY, 100 + u64::from(seat));
                if rng.one_in(5) {
                    assert!(base.defer(peer, own_key));
                    deferred_private.entry(peer).or_default().push(own_key);
                }
            }

            let target = truth.target(&config);
            let res: Result<(), SharedBaseError> = base.step_and_send(tick, &target, |step_req, out| {
                let stepped = step(step_req.public, step_req.ticks);
                out.assign_target(&stepped, DeltaTarget::Shared)?;
                Ok(step_req.ticks)
            });
            assert_eq!(res, Ok(()));
            let c = base.counters();
            assert!(c.distinct_bases <= base.max_bases());

            // Deliver packets in 4 disjoint cohorts for seats 0..18; seats 18..20 stall after send 1.
            for seat in 0..seat_count {
                let peer = PeerId(seat);
                let mask = masks[&peer];
                let deliver = if seat >= seat_count - 2 {
                    send == 1
                } else {
                    (send % 4) == (seat % 4)
                };
                if !deliver {
                    continue;
                }
                let Some(delta) = base.delta(peer) else {
                    panic!("missing delta for {peer:?} at tick {tick:?}");
                };
                let packet = delta.packet;
                if seat >= seat_count - 2 && send > 11 {
                    assert_eq!(
                        packet.base_tick, None,
                        "stalled seat must fall back to full snapshot"
                    );
                }
                // Build expected per-seat state independently from truth + mask + held private deferrals.
                let mut expected_ranges = truth.public.clone();
                let prev_seat_base = packet.base_tick.and_then(|bt| per_seat_history[&peer].get(&bt));
                for (key, (rmask, bytes)) in &truth.private {
                    if rmask & mask == 0 {
                        continue;
                    }
                    let is_def = deferred_private.get(&peer).is_some_and(|ks| ks.contains(key));
                    if !is_def {
                        expected_ranges.insert(*key, bytes.clone());
                    } else if let Some(held_bytes) = prev_seat_base.and_then(|s| s.get(*key)) {
                        expected_ranges.insert(*key, held_bytes.to_vec());
                    }
                }
                let expected_snap = snapshot(&expected_ranges);

                // Reconstruct through SharedBaseMirror.
                let Some(mirror) = mirrors.get_mut(&peer) else {
                    panic!("missing mirror");
                };
                let input = mirror.step_input_detail(&packet);
                assert!(input.is_ok(), "step_input_detail failed for {peer:?}: {input:?}");
                let local_pred = input.ok().flatten().map(|s| step(s.public, s.ticks));
                let applied = mirror.apply(&packet, local_pred.as_ref());
                assert_eq!(
                    applied,
                    Ok(&expected_snap),
                    "seed {seed} tick {tick:?} {peer:?}: reconstructed state diverged from per-seat path"
                );
                // Ensure no hidden private range leaked into reconstructed state.
                for (key, (rmask, _)) in &truth.private {
                    if rmask & mask == 0 {
                        assert_eq!(mirror.state().get(*key), None);
                    }
                }
                per_seat_history
                    .entry(peer)
                    .or_default()
                    .insert(tick, expected_snap);
                inflight.push((send + 1, peer, tick));
            }
        }
        let c = base.counters();
        assert!(
            c.chain_reuses_total > 0,
            "seed {seed}: expected prediction chain reuses"
        );
        assert!(c.distinct_bases_max <= base.max_bases());
    }
}

#[test]
fn multi_base_hidden_state_non_interference_and_worker_determinism() {
    let run_watched = |seed: u64, secret_seed: u64, workers: usize| -> Vec<WatchedPacket> {
        let watched = PeerId(0);
        let mut rng = Rng(seed);
        let mut secret = Rng(secret_seed);
        let config = SharedBaseConfig {
            history: 24,
            max_lag_ticks: 24,
            ..SharedBaseConfig::new(PRIVATE)
        };
        let mut base = SharedBase::new(config);
        base.set_workers(workers);
        base.set_max_bases(4);
        let mut truth = Truth::new(&mut rng);
        let mut mask = 1u64;
        for peer in 0..8u32 {
            base.add_seat(PeerId(peer), 1u64 << (peer % 4));
        }
        let mut out = Vec::new();
        for send in 1..=40u32 {
            let tick = NetTick(send * 3);
            truth.advance(&mut rng, 3);
            if rng.one_in(6) {
                mask = 1u64 << rng.below(4);
                base.set_seat_mask(watched, mask);
            }
            let mut world = truth.clone();
            world
                .private
                .retain(|_, (m, _)| *m & mask != 0 || !secret.one_in(4));
            for (m, bytes) in world.private.values_mut() {
                if *m & mask == 0 {
                    let len = 1 + secret.below(40) as usize;
                    *bytes = secret.bytes(len);
                    *m = secret.next() & !mask;
                }
            }
            for &key in world.public.keys() {
                if rng.one_in(10) {
                    base.defer(PeerId(rng.below(8) as u32), key);
                }
            }
            for &key in truth.private.keys() {
                if rng.one_in(6) {
                    base.defer(watched, key);
                }
            }
            let target = world.target(&config);
            let res: Result<(), SharedBaseError> = base.step_and_send(tick, &target, |step_req, buf| {
                let stepped = step(step_req.public, step_req.ticks);
                buf.assign_target(&stepped, DeltaTarget::Shared)?;
                Ok(step_req.ticks)
            });
            assert_eq!(res, Ok(()));
            if let Some(d) = base.delta(watched) {
                out.push(WatchedPacket {
                    tick: d.packet.tick.0,
                    base_tick: d.packet.base_tick.map(|t| t.0),
                    delta: d.packet.delta.to_vec(),
                    carried: d.packet.carried.to_vec(),
                });
            }
            // Disjoint cohort acks so multiple bases stay active simultaneously.
            for peer in 0..8u32 {
                if (send % 4) == (peer % 4) {
                    base.ack(PeerId(peer), tick);
                }
            }
        }
        out
    };

    let serial = run_watched(19, 1, 1);
    assert_eq!(serial.len(), 40);
    assert!(serial.iter().filter(|p| p.base_tick.is_some()).count() > 20);
    for secret in [2u64, 3, 4] {
        assert!(serial == run_watched(19, 0xFACE * secret, 1));
    }
    for workers in [0, 2, 4, 8] {
        assert!(serial == run_watched(19, 1, workers));
    }
}

#[test]
fn multi_base_begin_steps_and_counters_report_distinct_bases_and_fallbacks() {
    let config = SharedBaseConfig {
        history: 16,
        max_lag_ticks: 12,
        ..SharedBaseConfig::new(PRIVATE)
    };
    let mut base = SharedBase::new(config);
    base.set_max_bases(3);
    assert_eq!(base.max_bases(), 3);
    let seats = [PeerId(1), PeerId(2), PeerId(3), PeerId(4)];
    for (i, &seat) in seats.iter().enumerate() {
        base.add_seat(seat, 1u64 << i);
    }
    let mut target = SharedTarget::new(&config);
    assert_eq!(target.push_public(RangeKey::new(UNIT, 1), b"u1"), Ok(()));

    // Send ticks 1, 2, 3 and let seats 1..3 hold distinct ticks while seat 4 stays unacked.
    for tick in 1..=3u32 {
        let plan = base.begin_steps(NetTick(tick));
        assert!(plan.is_ok());
        assert_eq!(base.send_steps(&[], &target), Ok(()));
    }
    assert!(base.ack(seats[0], NetTick(1)));
    assert!(base.ack(seats[1], NetTick(2)));
    assert!(base.ack(seats[2], NetTick(3)));

    let plan = base.begin_steps(NetTick(4));
    let Ok(plan) = plan else {
        panic!("begin_steps failed");
    };
    assert_eq!(plan.len(), 3);
    let snapshots: Vec<(NetTick, RangeSnapshot, u32)> = plan
        .iter()
        .map(|s| (s.base_tick, s.public.clone(), s.ticks))
        .collect();
    // Missing prediction is refused without mutating state.
    assert!(matches!(
        base.send_steps(&[], &target),
        Err(SharedBaseError::PredictionMissing { .. })
    ));
    let preds: Vec<SharedBasePrediction<'_>> = snapshots
        .iter()
        .map(|(bt, snap, ticks)| SharedBasePrediction {
            base_tick: *bt,
            public: snap,
            steps: *ticks,
        })
        .collect();
    assert_eq!(base.send_steps(&preds, &target), Ok(()));

    let c = base.counters();
    assert_eq!(c.tick, Some(4));
    assert_eq!(c.distinct_bases, 3);
    assert_eq!(c.distinct_bases_max, 3);
    assert_eq!(c.max_bases, 3);
    assert_eq!(
        c.fallbacks_last, 1,
        "seat 4 had no ack and fell back to full snapshot"
    );
    assert!(c.encode_bytes_last > 0);
    assert!(c.encode_bytes_total >= c.encode_bytes_last as u64);

    // Publish counters allocation-free and verify aggregate_counters.
    let mut published = NetSharedBaseStats::default();
    assert!(base.publish_counters(&mut published, "match"));
    assert_eq!(published.counters("match"), Some(c));
    assert_eq!(published.aggregate_counters(), Some(c));

    // Test ack_through helper.
    assert_eq!(base.ack_through(seats[3], NetTick(4)), 4);
}

#[test]
fn step_and_send_par_matches_serial_byte_for_byte() {
    let run = |workers: usize, parallel: bool| -> Vec<Vec<WatchedPacket>> {
        let mut rng = Rng(0x70A1_1E11);
        let config = SharedBaseConfig {
            history: 24,
            max_lag_ticks: 24,
            ..SharedBaseConfig::new(PRIVATE)
        };
        let mut base = SharedBase::new(config);
        base.set_workers(workers);
        base.set_max_bases(4);
        let mut truth = Truth::new(&mut rng);
        for peer in 0..12u32 {
            assert!(base.add_seat(PeerId(peer), (1u64 << (peer % 4)) | (1u64 << (4 + peer))));
        }
        let mut out = Vec::new();
        for send in 1..=24u32 {
            let tick = NetTick(send * 3);
            truth.advance(&mut rng, 3);
            let target = truth.target(&config);
            let res: Result<(), SharedBaseError> = if parallel {
                base.step_and_send_par(tick, &target, |step_req, buf| {
                    let stepped = step(step_req.public, step_req.ticks);
                    buf.assign_target(&stepped, DeltaTarget::Shared)?;
                    Ok(step_req.ticks)
                })
            } else {
                base.step_and_send(tick, &target, |step_req, buf| {
                    let stepped = step(step_req.public, step_req.ticks);
                    buf.assign_target(&stepped, DeltaTarget::Shared)?;
                    Ok(step_req.ticks)
                })
            };
            assert_eq!(res, Ok(()));
            let row: Vec<WatchedPacket> = (0..12u32)
                .filter_map(|p| {
                    let d = base.delta(PeerId(p))?;
                    Some(WatchedPacket {
                        tick: d.packet.tick.0,
                        base_tick: d.packet.base_tick.map(|t| t.0),
                        delta: d.packet.delta.to_vec(),
                        carried: d.packet.carried.to_vec(),
                    })
                })
                .collect();
            assert_eq!(row.len(), 12);
            out.push(row);
            for peer in 0..10u32 {
                if (send % 4) == (peer % 4) {
                    assert!(base.ack(PeerId(peer), tick));
                }
            }
        }
        out
    };

    let serial = run(1, false);
    for workers in [0, 1, 2, 4, 8] {
        assert!(
            serial == run(workers, true),
            "step_and_send_par diverged for workers={workers}"
        );
    }
}

#[test]
fn single_anchor_keeps_the_original_step_origin_and_newest_tie_break() {
    let config = SharedBaseConfig::new(PRIVATE);
    let target = SharedTarget::new(&config);
    let seat = PeerId(1);
    let mut base = SharedBase::new(config);
    base.add_seat(seat, 1);
    send_still(&mut base, 1, &target, &[seat]);
    assert!(base.ack(seat, NetTick(1)));
    send_still(&mut base, 2, &target, &[seat]);
    send_still(&mut base, 3, &target, &[seat]);

    // Only tick 1 has been acknowledged. A tick-dependent step needs both elapsed ticks
    // and the original time origin, even if the server has already predicted up to tick 3.
    let input = base.begin(NetTick(4)).expect("begin").expect("anchor");
    assert_eq!((input.base_tick, input.ticks), (NetTick(1), 3));
    assert!(base.ack(seat, NetTick(2)));
    let input = base.begin(NetTick(4)).expect("begin").expect("newer anchor");
    assert_eq!((input.base_tick, input.ticks), (NetTick(2), 2));
}

#[test]
fn old_mirror_and_chained_mirror_decode_the_same_deltas_after_loss() {
    let config = SharedBaseConfig::new(PRIVATE);
    let mut base = SharedBase::new(config);
    let mut original = SharedBaseMirror::new(config);
    let mut chained = SharedBaseMirror::new(config);
    let seat = PeerId(1);
    base.add_seat(seat, 1);
    let key = RangeKey::new(UNIT, 1);
    // One byte advanced by the absolute tick number. Using an anchor tick as a chain's
    // start would predict different bytes whenever a receiver misses a packet.
    let advance = |public: &RangeSnapshot, start: NetTick, ticks: u32| {
        let mut value = public.get(key).expect("unit")[0];
        for tick in start.0 + 1..=start.0 + ticks {
            value = value.wrapping_add(tick as u8);
        }
        let mut state = RangeSnapshot::new();
        assert_eq!(state.push(key, &[value]), Ok(()));
        state
    };
    for tick in 1..=5 {
        let mut target = SharedTarget::new(&config);
        assert_eq!(target.push_public(key, &[100 + tick as u8]), Ok(()));
        let sent: Result<(), SharedBaseError> = base.step_and_send(NetTick(tick), &target, |s, out| {
            assert_eq!(s.from_tick, NetTick(tick - 1));
            *out = advance(s.public, s.from_tick, s.ticks);
            Ok(s.ticks)
        });
        assert_eq!(sent, Ok(()));
        if tick == 3 {
            continue;
        }
        let packet = base.delta(seat).expect("packet").packet;
        let full = original.step_input(&packet).expect("original input").map(|s| {
            assert_eq!((s.base_tick, s.ticks), (NetTick(1), tick - 1));
            advance(s.public, s.base_tick, s.ticks)
        });
        let incremental = chained.step_input_detail(&packet).expect("chain input").map(|s| {
            assert_eq!(s.base_tick, NetTick(1));
            assert_eq!(s.from_tick, NetTick(if tick == 4 { 2 } else { tick - 1 }));
            advance(s.public, s.from_tick, s.ticks)
        });
        assert_eq!(original.apply(&packet, full.as_ref()), Ok(target.public()));
        assert_eq!(chained.apply(&packet, incremental.as_ref()), Ok(target.public()));
        if tick == 1 {
            assert!(base.ack(seat, NetTick(1)));
        }
    }
}
