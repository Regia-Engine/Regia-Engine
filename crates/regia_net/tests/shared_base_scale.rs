// SPDX-License-Identifier: MPL-2.0
//! Scale proof for `regia_net::shared_base` (ADR-16965, ADR-17260): 20 seats, 600 moving units,
//! distinct acknowledged base ticks spread 0..=12 ticks plus 2 seats stalled 30+ ticks, and
//! per-seat private visibility masks.
//!
//! Compares:
//! - (a) Naive per-seat fork path: every active seat steps its own last acknowledged state forward
//!   to the current tick and encodes a range delta with `RangeDeltaEncoder`.
//! - (b) `SharedBase`: shared public prediction stepped O(1) times in seat count, with per-seat
//!   visibility masks and full-snapshot fallback for stalled seats past `max_lag_ticks`.
//!
//! Run the release timing benchmark with:
//! `cargo test --release -p regia_net --no-default-features --test shared_base_scale -- --ignored --nocapture --test-threads=1`

use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

use regia_core::tasks::{TaskPoolOptions, init, par_chunks_mut};
use regia_net::range_delta::{
    DeltaTarget, RangeDeltaConfig, RangeDeltaEncoder, RangeKey, RangeSnapshot, apply_range_delta,
};
use regia_net::shared_base::{SharedBase, SharedBaseConfig, SharedBaseMirror, SharedTarget};
use regia_net::{NetTick, PeerId};

const SEATS: usize = 20;
const STALLED_SEATS: usize = 2;
const LIVE_SEATS: usize = SEATS - STALLED_SEATS;
const UNITS: u64 = 600;
const TEAMS: u64 = 4;
const TEAM_RANGES: u64 = 20;
const OWN_RANGES: u64 = 4;
const UNIT_KIND: u32 = 1;
const TEAM_KIND: u32 = 8;
const OWN_KIND: u32 = 9;
const MAX_LAG_TICKS: u32 = 30;
const STALL_LAG_TICKS: u32 = 36;

/// Deterministic xorshift64* PRNG for repeatable unit trajectories and packet loss.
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
}

/// One moving public unit (24 bytes serialized).
#[derive(Clone, Copy, Default)]
struct Unit {
    id: u64,
    pos: [i32; 3],
    vel: [i16; 3],
    heading: u16,
    health: u16,
    flags: u8,
    pad: u8,
}

impl Unit {
    fn write(&self, out: &mut Vec<u8>) {
        out.clear();
        for p in self.pos {
            out.extend_from_slice(&p.to_le_bytes());
        }
        for v in self.vel {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.heading.to_le_bytes());
        out.extend_from_slice(&self.health.to_le_bytes());
        out.push(self.flags);
        out.push(self.pad);
    }

    fn read(id: u64, bytes: &[u8]) -> Option<Self> {
        let word = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
        let long = |at: usize| Some(i32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        Some(Self {
            id,
            pos: [long(0)?, long(4)?, long(8)?],
            vel: [
                word(12)?.cast_signed(),
                word(14)?.cast_signed(),
                word(16)?.cast_signed(),
            ],
            heading: word(18)?,
            health: word(20)?,
            flags: *bytes.get(22)?,
            pad: *bytes.get(23)?,
        })
    }
}

/// Advances 600 units by one fixed tick: pairwise separation within 6 m plus velocity integration.
fn step_world_once(units: &mut [Unit], pos_buf: &mut Vec<[i32; 3]>) {
    pos_buf.clear();
    pos_buf.extend(units.iter().map(|u| u.pos));
    for unit in units.iter_mut() {
        let mut push = [0i32; 2];
        for other in pos_buf.iter() {
            let (dx, dy) = (unit.pos[0] - other[0], unit.pos[1] - other[1]);
            if dx.abs() + dy.abs() < 6_000 {
                push[0] += dx.signum();
                push[1] += dy.signum();
            }
        }
        for (axis, p) in unit.pos.iter_mut().enumerate() {
            *p += i32::from(unit.vel[axis]) + push.get(axis).copied().unwrap_or(0);
        }
        unit.heading = unit.heading.wrapping_add_signed(unit.vel[0] / 8);
    }
}

/// Reusable scratch buffers for stepping public ranges from a `RangeSnapshot`.
#[derive(Default)]
struct StepScratch {
    units: Vec<Unit>,
    pos_buf: Vec<[i32; 3]>,
    bytes: Vec<u8>,
}

impl StepScratch {
    fn step_snapshot(
        &mut self,
        from: &RangeSnapshot,
        ticks: u32,
        out: &mut RangeSnapshot,
    ) -> Result<(), String> {
        self.units.clear();
        self.units.extend(
            from.iter()
                .take_while(|(key, _)| key.kind == UNIT_KIND)
                .filter_map(|(key, bytes)| Unit::read(key.sub, bytes)),
        );
        for _ in 0..ticks {
            step_world_once(&mut self.units, &mut self.pos_buf);
        }
        out.clear();
        for unit in &self.units {
            unit.write(&mut self.bytes);
            out.push(RangeKey::new(UNIT_KIND, unit.id), &self.bytes)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// View mask for seat `seat`: its team bit (0..4) plus its unique seat bit (4..24).
fn seat_mask(seat: usize) -> u64 {
    (1u64 << (seat % TEAMS as usize)) | (1u64 << (TEAMS as usize + seat))
}

/// Deterministic private ranges for all teams and seats at tick `tick`.
fn build_private_ranges(tick: u32) -> Vec<(RangeKey, u64, [u8; 16])> {
    let mut out = Vec::with_capacity((TEAMS * TEAM_RANGES + SEATS as u64 * OWN_RANGES) as usize);
    let mut push_val = |key: RangeKey, mask: u64| {
        let mut rng = Rng((key.sub << 8 | u64::from(key.kind)) + 1);
        let epoch = (u64::from(tick) + rng.below(3)) / 6;
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&rng.next().to_le_bytes());
        bytes[8..].copy_from_slice(&epoch.to_le_bytes());
        out.push((key, mask, bytes));
    };
    for sub in 0..TEAMS * TEAM_RANGES {
        push_val(RangeKey::new(TEAM_KIND, sub), 1u64 << (sub / TEAM_RANGES));
    }
    for sub in 0..SEATS as u64 * OWN_RANGES {
        push_val(RangeKey::new(OWN_KIND, sub), 1u64 << (TEAMS + sub / OWN_RANGES));
    }
    out
}

/// How seats acknowledge past frames in a scenario.
#[derive(Clone, Copy, Debug)]
enum AckPattern {
    /// Realistic RTT spread (0..=12 ticks) with cumulative streaming delivery and 5% random loss;
    /// last 2 seats stall past 30 ticks.
    CumulativeSpreadWithLoss,
    /// Disjoint cohort bases spread 0..=12 ticks: every active seat only holds one distinct base
    /// tick in `{T-3, T-6, T-9, T-12}` (so no single frame is held by all 18 live seats), plus
    /// 2 seats stalled past 30 ticks.
    DisjointSpread,
}

/// Per-seat state for the naive per-seat fork baseline.
struct NaiveSeat {
    peer: PeerId,
    mask: u64,
    history: VecDeque<(NetTick, RangeSnapshot)>,
    scratch: StepScratch,
    predicted: RangeSnapshot,
    target: RangeSnapshot,
    encoder: RangeDeltaEncoder,
    out: Vec<u8>,
    last_base: Option<NetTick>,
    last_steps: u32,
    failed: bool,
}

impl NaiveSeat {
    fn new(seat: usize) -> Self {
        Self {
            peer: PeerId(seat as u32),
            mask: seat_mask(seat),
            history: VecDeque::new(),
            scratch: StepScratch::default(),
            predicted: RangeSnapshot::new(),
            target: RangeSnapshot::new(),
            encoder: RangeDeltaEncoder::new(RangeDeltaConfig::default()),
            out: Vec::new(),
            last_base: None,
            last_steps: 0,
            failed: false,
        }
    }

    fn build_target(
        &mut self,
        public: &RangeSnapshot,
        private: &[(RangeKey, u64, [u8; 16])],
    ) -> Result<(), String> {
        self.target.clear();
        for (key, bytes) in public.iter() {
            self.target.push(key, bytes).map_err(|e| e.to_string())?;
        }
        for (key, rmask, bytes) in private {
            if rmask & self.mask != 0 {
                self.target.push(*key, bytes).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Forks from `acked_base` (if within `MAX_LAG_TICKS`), steps to `tick`, and encodes the delta.
    fn fork_and_encode(&mut self, tick: NetTick, acked_base: Option<NetTick>) -> Result<(), String> {
        self.last_steps = 0;
        self.last_base = None;
        let oldest = tick.0.saturating_sub(MAX_LAG_TICKS);
        let base_snap = acked_base
            .filter(|bt| bt.0 >= oldest)
            .and_then(|bt| self.history.iter().find(|(t, _)| *t == bt).map(|(t, s)| (*t, s)));
        if let Some((bt, snap)) = base_snap {
            let steps = tick.0.saturating_sub(bt.0);
            self.scratch.step_snapshot(snap, steps, &mut self.predicted)?;
            for (key, bytes) in snap.iter().filter(|(k, _)| k.kind >= TEAM_KIND) {
                self.predicted.push(key, bytes).map_err(|e| e.to_string())?;
            }
            self.encoder
                .encode(
                    &self.target,
                    Some(&self.predicted),
                    DeltaTarget::Shared,
                    &mut self.out,
                )
                .map_err(|e| e.to_string())?;
            self.last_base = Some(bt);
            self.last_steps = steps;
        } else {
            self.encoder
                .encode(&self.target, None, DeltaTarget::Shared, &mut self.out)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn remember(&mut self, tick: NetTick) {
        self.history.push_back((tick, self.target.clone()));
        while self.history.len() > 48 {
            self.history.pop_front();
        }
    }
}

/// Summary metrics for one path across the measured window.
#[derive(Debug, Clone)]
struct PathMetrics {
    ticks_measured: u64,
    sends_measured: u64,
    world_steps_total: u64,
    encode_bytes_total: u64,
    live_fallbacks_total: u64,
    stalled_fallbacks_total: u64,
    distinct_bases_max: usize,
    per_send_ms: Vec<f64>,
    predict_ms: Vec<f64>,
    encode_ms: Vec<f64>,
}

impl PathMetrics {
    fn steps_per_tick(&self) -> f64 {
        self.world_steps_total as f64 / self.ticks_measured.max(1) as f64
    }

    fn bytes_per_tick(&self) -> f64 {
        self.encode_bytes_total as f64 / self.ticks_measured.max(1) as f64
    }

    fn percentile(samples: &[f64], p: f64) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let idx = ((sorted.len() as f64 * p).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        sorted[idx]
    }
}

/// Lags (in ticks) assigned to the 20 seats: 18 live seats spread 0..=12 ticks, 2 stalled 36+.
fn seat_lags(send_every: u32) -> [u32; SEATS] {
    let mut lags = [0u32; SEATS];
    for (i, lag) in lags.iter_mut().enumerate().take(LIVE_SEATS) {
        let bucket = if send_every == 1 {
            // Spread across 1..=12 ticks.
            ((i as u32) % 12) + 1
        } else {
            // Spread across send-aligned multiples in 0..=12 ticks: {3, 6, 9, 12}.
            (((i as u32) % 4) + 1) * send_every
        };
        *lag = bucket;
    }
    for lag in lags.iter_mut().skip(LIVE_SEATS) {
        *lag = STALL_LAG_TICKS;
    }
    lags
}

/// Runs both paths side-by-side over the identical 600-unit 20-seat world and checks that every
/// receiver mirror reconstructs byte-identical state to the per-seat path.
fn run_scenario(
    pattern: AckPattern,
    send_every: u32,
    warm_sends: u32,
    measured_sends: u32,
    workers: usize,
    verify_mirrors: bool,
) -> (PathMetrics, PathMetrics) {
    init(TaskPoolOptions::default());

    let lags = seat_lags(send_every);
    let mut rng = Rng(0x5EA7_6000_0020 ^ u64::from(send_every));
    let mut world: Vec<Unit> = (0..UNITS)
        .map(|id| Unit {
            id,
            pos: [rng.below(300_000) as i32, rng.below(300_000) as i32, 0],
            vel: [rng.below(200) as i16 - 100, rng.below(200) as i16 - 100, 0],
            heading: rng.next() as u16,
            health: 1_000,
            flags: (id % 2) as u8,
            pad: 0,
        })
        .collect();
    let mut pos_buf = Vec::with_capacity(UNITS as usize);

    let mut naive_seats: Vec<NaiveSeat> = (0..SEATS).map(NaiveSeat::new).collect();
    let mut naive_client_history: Vec<BTreeMap<NetTick, RangeSnapshot>> =
        (0..SEATS).map(|_| BTreeMap::new()).collect();
    let mut naive_client_scratch = StepScratch::default();

    let config = SharedBaseConfig {
        history: 48,
        max_lag_ticks: MAX_LAG_TICKS,
        ..SharedBaseConfig::new(TEAM_KIND)
    };
    let mut shared = SharedBase::new(config);
    shared.set_workers(workers);
    for seat in 0..SEATS {
        assert!(shared.add_seat(PeerId(seat as u32), seat_mask(seat)));
    }
    let mut mirrors: Vec<SharedBaseMirror> = (0..SEATS).map(|_| SharedBaseMirror::new(config)).collect();
    let mut mirror_scratch = StepScratch::default();
    let mut mirror_pred = RangeSnapshot::new();

    // Pending deliveries for realistic RTT delay: (arrive_send_idx, seat, frame_tick).
    let mut inflight_acks: Vec<(u32, usize, NetTick)> = Vec::new();
    let mut latest_acked: [Option<NetTick>; SEATS] = [None; SEATS];

    let mut target = SharedTarget::new(&config);
    let mut public = RangeSnapshot::new();
    let mut unit_bytes = Vec::with_capacity(24);

    let mut naive_metrics = PathMetrics {
        ticks_measured: 0,
        sends_measured: 0,
        world_steps_total: 0,
        encode_bytes_total: 0,
        live_fallbacks_total: 0,
        stalled_fallbacks_total: 0,
        distinct_bases_max: 0,
        per_send_ms: Vec::with_capacity(measured_sends as usize),
        predict_ms: Vec::with_capacity(measured_sends as usize),
        encode_ms: Vec::with_capacity(measured_sends as usize),
    };
    let mut shared_metrics = naive_metrics.clone();

    let total_sends = warm_sends + measured_sends;
    let mut loss_rng = Rng(0xA11C_E001 ^ u64::from(send_every));

    for send_idx in 0..total_sends {
        let tick = NetTick(send_idx * send_every);

        // Advance authoritative simulation `send_every` ticks and inject player orders / combat.
        if send_idx > 0 {
            for _ in 0..send_every {
                step_world_once(&mut world, &mut pos_buf);
            }
            for _ in 0..(UNITS / 20) {
                if let Some(u) = world.get_mut(rng.below(UNITS) as usize) {
                    u.vel = [rng.below(200) as i16 - 100, rng.below(200) as i16 - 100, 0];
                }
            }
            for _ in 0..4 {
                if let Some(u) = world.get_mut(rng.below(UNITS) as usize) {
                    u.health = u.health.saturating_sub(25);
                }
            }
        }

        // Deliver due acks before this send.
        match pattern {
            AckPattern::CumulativeSpreadWithLoss => {
                inflight_acks.retain(|&(due, seat, ftick)| {
                    if due <= send_idx {
                        shared.ack(PeerId(seat as u32), ftick);
                        latest_acked[seat] = Some(
                            latest_acked[seat].map_or(ftick, |prev| if ftick > prev { ftick } else { prev }),
                        );
                        false
                    } else {
                        true
                    }
                });
            }
            AckPattern::DisjointSpread => {
                // Each live seat only receives and acks frames on its own cohort stride so no
                // single frame is shared across all 4 lag cohorts.
                inflight_acks.retain(|&(due, seat, ftick)| {
                    if due <= send_idx {
                        shared.ack(PeerId(seat as u32), ftick);
                        latest_acked[seat] = Some(
                            latest_acked[seat].map_or(ftick, |prev| if ftick > prev { ftick } else { prev }),
                        );
                        false
                    } else {
                        true
                    }
                });
            }
        }

        public.clear();
        for u in &world {
            u.write(&mut unit_bytes);
            assert!(public.push(RangeKey::new(UNIT_KIND, u.id), &unit_bytes).is_ok());
        }
        let private = build_private_ranges(tick.0);
        let timed = send_idx >= warm_sends;

        // --- (a) Naive per-seat fork path ---
        let t_naive_start = Instant::now();
        for seat in &mut naive_seats {
            assert!(seat.build_target(&public, &private).is_ok());
        }
        let t_naive_pred = Instant::now();
        let chunk = SEATS.div_ceil(workers.max(1));
        par_chunks_mut(&mut naive_seats, chunk, |_, part| {
            for seat in part {
                let acked = latest_acked[seat.peer.0 as usize];
                seat.failed = seat.fork_and_encode(tick, acked).is_err();
            }
        });
        let naive_total_ms = t_naive_start.elapsed().as_secs_f64() * 1e3;
        let naive_pred_encode_ms = t_naive_pred.elapsed().as_secs_f64() * 1e3;
        for seat in &mut naive_seats {
            assert!(!seat.failed, "naive encode failed for {:?}", seat.peer);
            seat.remember(tick);
        }

        if timed {
            naive_metrics.ticks_measured += u64::from(send_every);
            naive_metrics.sends_measured += 1;
            let mut bases = Vec::new();
            for (i, seat) in naive_seats.iter().enumerate() {
                naive_metrics.world_steps_total += u64::from(seat.last_steps);
                naive_metrics.encode_bytes_total += seat.out.len() as u64;
                if let Some(b) = seat.last_base {
                    if !bases.contains(&b) {
                        bases.push(b);
                    }
                } else if i < LIVE_SEATS {
                    naive_metrics.live_fallbacks_total += 1;
                } else {
                    naive_metrics.stalled_fallbacks_total += 1;
                }
            }
            naive_metrics.distinct_bases_max = naive_metrics.distinct_bases_max.max(bases.len());
            naive_metrics.per_send_ms.push(naive_total_ms);
            naive_metrics.predict_ms.push(naive_pred_encode_ms);
            naive_metrics
                .encode_ms
                .push(naive_total_ms - naive_pred_encode_ms);
        }

        // --- (b) SharedBase path ---
        let t_shared_start = Instant::now();
        target.clear();
        for (key, bytes) in public.iter() {
            assert!(target.push_public(key, bytes).is_ok());
        }
        for (key, rmask, bytes) in &private {
            assert!(target.push_private(*key, *rmask, bytes).is_ok());
        }
        let step_wall_ns = std::sync::atomic::AtomicU64::new(0);
        let send_res: Result<(), regia_net::shared_base::SharedBaseError> =
            shared.step_and_send_par(tick, &target, |step, out| {
                let t0 = Instant::now();
                let mut local = StepScratch::default();
                let res = local.step_snapshot(step.public, step.ticks, out);
                let ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
                step_wall_ns.fetch_max(ns, std::sync::atomic::Ordering::Relaxed);
                assert_eq!(res, Ok(()));
                Ok(step.ticks)
            });
        assert_eq!(send_res, Ok(()));
        let shared_total_ms = t_shared_start.elapsed().as_secs_f64() * 1e3;
        let shared_pred_ms = step_wall_ns.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6;
        let shared_enc_ms = (shared_total_ms - shared_pred_ms).max(0.0);
        let counters = shared.counters();

        if timed {
            shared_metrics.ticks_measured += u64::from(send_every);
            shared_metrics.sends_measured += 1;
            shared_metrics.world_steps_total += u64::from(counters.steps_last);
            for seat in 0..SEATS {
                let Some(d) = shared.delta(PeerId(seat as u32)) else {
                    panic!("missing shared delta for seat {seat}");
                };
                shared_metrics.encode_bytes_total += d.packet.delta.len() as u64;
                if d.packet.base_tick.is_none() {
                    if seat < LIVE_SEATS {
                        shared_metrics.live_fallbacks_total += 1;
                    } else {
                        shared_metrics.stalled_fallbacks_total += 1;
                    }
                }
            }
            shared_metrics.distinct_bases_max =
                shared_metrics.distinct_bases_max.max(counters.distinct_bases);
            shared_metrics.per_send_ms.push(shared_total_ms);
            shared_metrics.predict_ms.push(shared_pred_ms);
            shared_metrics.encode_ms.push(shared_enc_ms);
        }

        // Deliver packets to client mirrors and schedule acknowledgements.
        for seat in 0..SEATS {
            let deliver = match pattern {
                AckPattern::CumulativeSpreadWithLoss => {
                    if seat >= LIVE_SEATS {
                        send_idx == 0
                    } else {
                        // Deliver first send always, then 95% delivery (5% packet loss).
                        send_idx == 0 || loss_rng.below(20) != 0
                    }
                }
                AckPattern::DisjointSpread => {
                    if seat >= LIVE_SEATS {
                        send_idx == 0
                    } else {
                        // Each cohort (0..4) receives every 4th send offset by its cohort id,
                        // so at any tick the 4 cohorts hold 4 distinct bases spaced 3..12 ticks.
                        let cohort = (seat % 4) as u32;
                        send_idx % 4 == cohort
                    }
                }
            };
            if !deliver {
                continue;
            }
            let Some(d) = shared.delta(PeerId(seat as u32)) else {
                panic!("missing delta for seat {seat}");
            };
            if verify_mirrors {
                // Reconstruct via naive path.
                let mut naive_reconstructed = RangeSnapshot::new();
                if let Some(bt) = naive_seats[seat].last_base {
                    let Some(hist_snap) = naive_client_history[seat].get(&bt) else {
                        panic!("naive mirror missing base {bt:?} for seat {seat}");
                    };
                    let mut pred_buf = RangeSnapshot::new();
                    assert!(
                        naive_client_scratch
                            .step_snapshot(hist_snap, tick.0 - bt.0, &mut pred_buf)
                            .is_ok()
                    );
                    for (k, b) in hist_snap.iter().filter(|(k, _)| k.kind >= TEAM_KIND) {
                        assert!(pred_buf.push(k, b).is_ok());
                    }
                    assert_eq!(
                        apply_range_delta(Some(&pred_buf), &naive_seats[seat].out, &mut naive_reconstructed),
                        Ok(())
                    );
                } else {
                    assert_eq!(
                        apply_range_delta(None, &naive_seats[seat].out, &mut naive_reconstructed),
                        Ok(())
                    );
                }
                naive_client_history[seat].insert(tick, naive_reconstructed.clone());

                // Reconstruct via SharedBaseMirror.
                let input = mirrors[seat].step_input(&d.packet);
                assert!(
                    input.is_ok(),
                    "mirror step_input failed for seat {seat}: {input:?}"
                );
                let local_pred = match input.ok().flatten() {
                    Some(step) => {
                        assert!(
                            mirror_scratch
                                .step_snapshot(step.public, step.ticks, &mut mirror_pred)
                                .is_ok()
                        );
                        Some(&mirror_pred)
                    }
                    None => None,
                };
                let applied = mirrors[seat].apply(&d.packet, local_pred);
                assert!(
                    applied.is_ok(),
                    "mirror apply failed for seat {seat}: {applied:?}"
                );
                assert_eq!(
                    applied.ok(),
                    Some(&naive_reconstructed),
                    "seat {seat} tick {tick:?}: shared_base mirror diverged from naive per-seat state"
                );
            }

            let delay_sends = match pattern {
                AckPattern::CumulativeSpreadWithLoss => (lags[seat] / send_every).max(1),
                AckPattern::DisjointSpread => 1,
            };
            inflight_acks.push((send_idx + delay_sends, seat, tick));
        }
    }

    (naive_metrics, shared_metrics)
}

#[test]
fn disjoint_spread_bases_avoid_live_fallbacks_and_cut_steps_10x() {
    let (naive, shared) = run_scenario(AckPattern::DisjointSpread, 3, 12, 24, 1, true);
    assert_eq!(
        shared.live_fallbacks_total, 0,
        "live seats with valid distinct bases in ring must not fall back to full snapshots (got {})",
        shared.live_fallbacks_total
    );
    assert_eq!(
        shared.stalled_fallbacks_total,
        u64::from(STALLED_SEATS as u32) * shared.sends_measured,
        "stalled seats past max_lag_ticks must fall back to full snapshots"
    );
    assert!(
        naive.world_steps_total >= shared.world_steps_total * 10,
        "expected >= 10x fewer world steps: naive={} shared={}",
        naive.world_steps_total,
        shared.world_steps_total
    );
}

#[test]
fn cumulative_spread_with_loss_chains_steps_and_avoids_live_fallbacks() {
    let (naive, shared) = run_scenario(AckPattern::CumulativeSpreadWithLoss, 1, 20, 40, 1, true);
    assert_eq!(
        shared.live_fallbacks_total, 0,
        "live seats with valid bases in ring must not fall back to full snapshots (got {})",
        shared.live_fallbacks_total
    );
    assert!(
        naive.world_steps_total >= shared.world_steps_total * 10,
        "expected >= 10x fewer world steps: naive={} shared={}",
        naive.world_steps_total,
        shared.world_steps_total
    );
}

#[test]
#[ignore = "release timing benchmark; run with --release -- --ignored --nocapture --test-threads=1"]
fn bench_20_seats_600_units_spread_bases() {
    let workers = 6;
    for (name, pattern, send_every, warm, sends) in [
        (
            "cumulative_20hz_loss5pct",
            AckPattern::CumulativeSpreadWithLoss,
            3,
            20,
            120,
        ),
        ("disjoint_20hz_4cohorts", AckPattern::DisjointSpread, 3, 20, 120),
        (
            "cumulative_60hz_loss5pct",
            AckPattern::CumulativeSpreadWithLoss,
            1,
            30,
            180,
        ),
    ] {
        let (naive, shared) = run_scenario(pattern, send_every, warm, sends, workers, false);
        let ratio = naive.world_steps_total as f64 / shared.world_steps_total.max(1) as f64;
        for (path, m) in [("naive", &naive), ("shared_base", &shared)] {
            println!(
                "SCALE_PROOF case={name} path={path} steps_per_tick={:.3} total_steps={} \
                 distinct_bases_max={} live_fallbacks={} stalled_fallbacks={} \
                 bytes_per_tick={:.1} send_p50_ms={:.3} send_p99_ms={:.3} send_max_ms={:.3} \
                 pred_p50_ms={:.3} pred_p99_ms={:.3} enc_p50_ms={:.3} enc_p99_ms={:.3} \
                 step_reduction={:.2}x",
                m.steps_per_tick(),
                m.world_steps_total,
                m.distinct_bases_max,
                m.live_fallbacks_total,
                m.stalled_fallbacks_total,
                m.bytes_per_tick(),
                PathMetrics::percentile(&m.per_send_ms, 0.50),
                PathMetrics::percentile(&m.per_send_ms, 0.99),
                PathMetrics::percentile(&m.per_send_ms, 1.00),
                PathMetrics::percentile(&m.predict_ms, 0.50),
                PathMetrics::percentile(&m.predict_ms, 0.99),
                PathMetrics::percentile(&m.encode_ms, 0.50),
                PathMetrics::percentile(&m.encode_ms, 0.99),
                ratio,
            );
        }
    }
}
