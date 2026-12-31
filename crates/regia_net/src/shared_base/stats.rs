// SPDX-License-Identifier: MPL-2.0
//! What a shared base reports about itself, and the resource a host publishes it through
//! (`net.shared_base_stats`).

use std::collections::BTreeMap;
use std::time::Duration;

// The `Resource` derive emits `bevy_ecs::` paths: the prelude re-exports the crate under that name.
#[cfg(feature = "ecs")]
use regia_ecs::prelude::{Resource, bevy_ecs};
use serde::Serialize;

use super::SharedBase;
use crate::model::NetTick;

/// One send's measurements passed into [`Counters::record`].
#[derive(Debug, Clone, Copy)]
pub(super) struct SendSample {
    pub(super) tick: NetTick,
    pub(super) base_tick: Option<NetTick>,
    pub(super) steps: u32,
    pub(super) distinct_bases: usize,
    pub(super) fallbacks: usize,
    pub(super) encode_bytes: usize,
    pub(super) chain_reuses: usize,
    pub(super) elapsed: Duration,
}

/// Totals over a shared base's life, and the last send's own numbers.
#[derive(Debug, Clone, Default)]
pub(super) struct Counters {
    pub(super) first_tick: Option<NetTick>,
    pub(super) last_tick: Option<NetTick>,
    /// The last send's primary anchor.
    pub(super) base_tick: Option<NetTick>,
    sends: u64,
    world_steps: u64,
    steps_last: u32,
    distinct_bases_last: usize,
    distinct_bases_max: usize,
    fallbacks_last: usize,
    fallbacks_total: u64,
    encode_bytes_last: usize,
    encode_bytes_total: u64,
    chain_reuses_last: usize,
    chain_reuses_total: u64,
    elapsed: Duration,
}

impl Counters {
    pub(super) fn record(&mut self, sample: SendSample) {
        self.first_tick.get_or_insert(sample.tick);
        self.last_tick = Some(sample.tick);
        self.base_tick = sample.base_tick;
        self.sends += 1;
        self.world_steps += u64::from(sample.steps);
        self.steps_last = sample.steps;
        self.distinct_bases_last = sample.distinct_bases;
        self.distinct_bases_max = self.distinct_bases_max.max(sample.distinct_bases);
        self.fallbacks_last = sample.fallbacks;
        self.fallbacks_total += sample.fallbacks as u64;
        self.encode_bytes_last = sample.encode_bytes;
        self.encode_bytes_total += sample.encode_bytes as u64;
        self.chain_reuses_last = sample.chain_reuses;
        self.chain_reuses_total += sample.chain_reuses as u64;
        self.elapsed = sample.elapsed;
    }
}

/// Per-send shared-base counters (ADR-17260). `Copy` and allocation-free, safe to read and publish
/// on every server tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SharedBaseCounters {
    /// The last send's tick (`None` before the first send).
    pub tick: Option<u32>,
    /// Total sends recorded.
    pub sends: u64,
    /// World steps run in the last send.
    pub steps_last: u32,
    /// Cumulative world steps run across all sends.
    pub steps_total: u64,
    /// Distinct predicted bases stepped in the last send.
    pub distinct_bases: usize,
    /// Peak distinct predicted bases stepped in any send so far.
    pub distinct_bases_max: usize,
    /// Configured cap on distinct active bases per send.
    pub max_bases: usize,
    /// Seats that fell back to a full snapshot in the last send.
    pub fallbacks_last: usize,
    /// Cumulative full-snapshot fallbacks across all sends.
    pub fallbacks_total: u64,
    /// Total delta and snapshot bytes encoded across all seats in the last send.
    pub encode_bytes_last: usize,
    /// Cumulative encoded bytes across all sends.
    pub encode_bytes_total: u64,
    /// Distinct bases that continued a cached prediction chain in the last send.
    pub chain_reuses_last: usize,
    /// Cumulative prediction-chain continuations across all sends.
    pub chain_reuses_total: u64,
}

/// One seat's row in [`SharedBaseStats`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SharedSeatStats {
    /// The seat's peer id.
    pub peer: u32,
    /// Its view mask.
    pub view_mask: u64,
    /// Whether the last send encoded it against the shared base (otherwise it got a full snapshot).
    pub on_base: bool,
    /// The newest frame it acknowledged, of those still kept.
    pub acked_tick: Option<u32>,
    /// Private ranges it holds at another value than the last frame's, or not at all.
    pub overlay_ranges: usize,
    /// The bytes stored for them.
    pub overlay_bytes: usize,
    /// Ranges deferred for this seat alone in the last send.
    pub deferred: usize,
    /// Public ranges the last send corrected for it but not for every seat.
    pub carried: usize,
    /// The last delta's length in bytes (0 when it was refused).
    pub delta_bytes: usize,
    /// Ranges the last delta kept.
    pub kept: u32,
    /// Ranges the last delta patched or replaced.
    pub changed: u32,
    /// Ranges the last delta inserted.
    pub inserted: u32,
    /// Ranges the last delta dropped.
    pub dropped: u32,
    /// Sends encoded for this seat.
    pub sends: u64,
    /// Sends that were full snapshots.
    pub full_sends: u64,
}

/// A shared base's state and cost, from [`SharedBase::stats`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedBaseStats {
    /// Sends so far.
    pub sends: u64,
    /// The last send's tick.
    pub tick: Option<u32>,
    /// The frame the last send was predicted from (`None`: every seat got a full snapshot).
    pub base_tick: Option<u32>,
    /// World steps the game reported for the last send.
    pub steps_last: u32,
    /// World steps the game reported in all.
    pub world_steps: u64,
    /// `world_steps` per tick between the first and the last send.
    pub steps_per_tick: f64,
    /// Frames kept.
    pub frames: usize,
    /// Public ranges in the last frame.
    pub public_ranges: usize,
    /// Private ranges in the last frame, over all seats.
    pub private_ranges: usize,
    /// Public ranges whose shared value is still a prediction because a send deferred them.
    pub unsettled: usize,
    /// The last send's delta bytes over all seats.
    pub delta_bytes: usize,
    /// Wall-clock time of the last [`SharedBase::send`], in microseconds.
    pub send_us: u64,
    /// Every seat, in peer order.
    pub seats: Vec<SharedSeatStats>,
}

impl SharedBase {
    /// The current numbers. Allocates one row per seat, so call it at a reporting rate, not per tick.
    pub fn stats(&self) -> SharedBaseStats {
        let c = &self.counters;
        let last = self.frames.back();
        let seats: Vec<SharedSeatStats> = self
            .seats
            .iter()
            .map(|seat| {
                let delta = seat
                    .result
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .copied()
                    .unwrap_or_default();
                let held = last.and_then(|f| f.seat(seat.peer)).map(|s| &s.held);
                SharedSeatStats {
                    peer: seat.peer.0,
                    view_mask: seat.mask,
                    on_base: seat.on_base,
                    acked_tick: self
                        .frames
                        .iter()
                        .rev()
                        .find(|f| f.seat(seat.peer).is_some_and(|s| s.acked))
                        .map(|f| f.tick.0),
                    overlay_ranges: held.map_or(0, |h| h.len()),
                    overlay_bytes: held.map_or(0, |h| h.total_bytes()),
                    deferred: seat.deferred_last,
                    carried: seat.carried.len(),
                    delta_bytes: delta.bytes,
                    kept: delta.kept,
                    changed: delta.patched + delta.replaced,
                    inserted: delta.inserted,
                    dropped: delta.dropped,
                    sends: seat.sends,
                    full_sends: seat.full_sends,
                }
            })
            .collect();
        let ticks = match (c.first_tick, c.last_tick) {
            (Some(first), Some(last)) => last.0.saturating_sub(first.0),
            _ => 0,
        };
        SharedBaseStats {
            sends: c.sends,
            tick: c.last_tick.map(|t| t.0),
            base_tick: c.base_tick.map(|t| t.0),
            steps_last: c.steps_last,
            world_steps: c.world_steps,
            steps_per_tick: if ticks == 0 {
                0.0
            } else {
                c.world_steps as f64 / f64::from(ticks)
            },
            frames: self.frames.len(),
            public_ranges: last.map_or(0, |f| f.public.len()),
            private_ranges: last.map_or(0, |f| f.private.len()),
            unsettled: self.unsettled.len(),
            delta_bytes: seats.iter().map(|s| s.delta_bytes).sum(),
            send_us: u64::try_from(c.elapsed.as_micros()).unwrap_or(u64::MAX),
            seats,
        }
    }

    /// Per-send shared-base counters (ADR-17260). Allocation-free and `Copy`, safe to read every
    /// server tick.
    pub fn counters(&self) -> SharedBaseCounters {
        let c = &self.counters;
        SharedBaseCounters {
            tick: c.last_tick.map(|t| t.0),
            sends: c.sends,
            steps_last: c.steps_last,
            steps_total: c.world_steps,
            distinct_bases: c.distinct_bases_last,
            distinct_bases_max: c.distinct_bases_max,
            max_bases: self.max_bases,
            fallbacks_last: c.fallbacks_last,
            fallbacks_total: c.fallbacks_total,
            encode_bytes_last: c.encode_bytes_last,
            encode_bytes_total: c.encode_bytes_total,
            chain_reuses_last: c.chain_reuses_last,
            chain_reuses_total: c.chain_reuses_total,
        }
    }

    /// Publishes [`Self::counters`] under `label` in `into` without allocating per-seat rows.
    /// Safe to call every server tick. Returns `false` when `label` is new and
    /// [`NetSharedBaseStats::MAX_LABELS`] labels are already held.
    pub fn publish_counters(&self, into: &mut NetSharedBaseStats, label: &str) -> bool {
        let tick = self.counters.last_tick.unwrap_or_default();
        into.publish_counters(label, tick, self.counters())
    }

    /// Publishes [`Self::stats`] and [`Self::counters`] under `label` in `into`, stamped with the
    /// last send's tick. Returns `false` as [`NetSharedBaseStats::publish`] does.
    pub fn publish_stats(&self, into: &mut NetSharedBaseStats, label: &str) -> bool {
        let tick = self.counters.last_tick.unwrap_or_default();
        self.publish_counters(into, label) && into.publish(label, tick, self.stats())
    }
}

/// One published [`SharedBaseStats`] snapshot in [`NetSharedBaseStats`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedBaseStatsEntry {
    /// The tick the host published at.
    pub tick: u32,
    /// How many times this label was published (1 on the first publish).
    pub publishes: u64,
    /// The snapshot.
    pub stats: SharedBaseStats,
}

/// Shared base stats a host publishes for agents (`net.shared_base_stats`, `net.stats`,
/// `net.play_feel`, ADR-16965, ADR-17260). A shared base lives in the game's own code, where the
/// engine cannot find it, so the host calls [`SharedBase::publish_stats`] (at a reporting rate)
/// and/or [`SharedBase::publish_counters`] (every tick, allocation-free) under a label. Full stats
/// name every seat's view mask, so publish them on the server only. An ECS resource with the `ecs`
/// feature; a plain value without.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct NetSharedBaseStats {
    entries: BTreeMap<String, SharedBaseStatsEntry>,
    // Keep the original public entry shape. The live counters may advance many
    // times before the host captures another set of seat rows.
    snapshot_counters: BTreeMap<String, SharedBaseCounters>,
    counters: BTreeMap<String, SharedBaseCounters>,
}

impl NetSharedBaseStats {
    /// The most labels kept; a new label past it is refused (an existing one still refreshes).
    pub const MAX_LABELS: usize = 16;

    /// Stores `stats` as the newest snapshot of `label`, taken at `tick`. Returns `false` (and stores
    /// nothing) for a new label when [`Self::MAX_LABELS`] labels are already held.
    pub fn publish(&mut self, label: &str, tick: NetTick, stats: SharedBaseStats) -> bool {
        let snapshot_tick = stats.tick.or(Some(tick.0));
        let counters = self
            .counters(label)
            .filter(|c| c.tick == snapshot_tick)
            .unwrap_or_else(|| counters_from_stats(tick, &stats));
        // Every label has a live counter slot, including a direct stats publisher.
        if !self.publish_counters(label, tick, counters) {
            return false;
        }
        if let Some(slot) = self.snapshot_counters.get_mut(label) {
            *slot = counters;
        } else {
            self.snapshot_counters.insert(label.to_owned(), counters);
        }
        if let Some(entry) = self.entries.get_mut(label) {
            entry.tick = tick.0;
            entry.publishes += 1;
            entry.stats = stats;
        } else {
            self.entries.insert(
                label.to_owned(),
                SharedBaseStatsEntry {
                    tick: tick.0,
                    publishes: 1,
                    stats,
                },
            );
        }
        true
    }

    /// Stores allocation-free per-tick [`SharedBaseCounters`] under `label` (ADR-17260). Returns
    /// `false` for a new label when [`Self::MAX_LABELS`] labels are already held.
    pub fn publish_counters(&mut self, label: &str, tick: NetTick, mut counters: SharedBaseCounters) -> bool {
        if counters.tick.is_none() {
            counters.tick = Some(tick.0);
        }
        if let Some(slot) = self.counters.get_mut(label) {
            *slot = counters;
        } else {
            if self.counters.len() >= Self::MAX_LABELS {
                return false;
            }
            self.counters.insert(label.to_owned(), counters);
        }
        true
    }

    /// The newest snapshot of `label`.
    pub fn get(&self, label: &str) -> Option<&SharedBaseStatsEntry> {
        self.entries.get(label)
    }

    /// Every published snapshot, by label.
    pub fn entries(&self) -> &BTreeMap<String, SharedBaseStatsEntry> {
        &self.entries
    }

    /// Counters captured with [`Self::get`]'s seat rows. Publishing live counters
    /// alone leaves this snapshot unchanged.
    pub fn snapshot_counters(&self, label: &str) -> Option<SharedBaseCounters> {
        self.snapshot_counters.get(label).copied()
    }

    /// The newest per-tick counters published under `label`.
    pub fn counters(&self, label: &str) -> Option<SharedBaseCounters> {
        self.counters.get(label).copied()
    }

    /// Every published per-tick counter entry, by label.
    pub fn all_counters(&self) -> &BTreeMap<String, SharedBaseCounters> {
        &self.counters
    }

    /// Aggregated per-tick counters across all published labels, or `None` when nothing has been
    /// published. Used by `net.stats` and `net.play_feel` (ADR-17260).
    pub fn aggregate_counters(&self) -> Option<SharedBaseCounters> {
        if self.counters.is_empty() {
            return None;
        }
        let mut total = SharedBaseCounters::default();
        for c in self.counters.values() {
            total.tick = match (total.tick, c.tick) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            total.sends = total.sends.saturating_add(c.sends);
            total.steps_last = total.steps_last.saturating_add(c.steps_last);
            total.steps_total = total.steps_total.saturating_add(c.steps_total);
            total.distinct_bases = total.distinct_bases.saturating_add(c.distinct_bases);
            total.distinct_bases_max = total.distinct_bases_max.max(c.distinct_bases_max);
            total.max_bases = total.max_bases.max(c.max_bases);
            total.fallbacks_last = total.fallbacks_last.saturating_add(c.fallbacks_last);
            total.fallbacks_total = total.fallbacks_total.saturating_add(c.fallbacks_total);
            total.encode_bytes_last = total.encode_bytes_last.saturating_add(c.encode_bytes_last);
            total.encode_bytes_total = total.encode_bytes_total.saturating_add(c.encode_bytes_total);
            total.chain_reuses_last = total.chain_reuses_last.saturating_add(c.chain_reuses_last);
            total.chain_reuses_total = total.chain_reuses_total.saturating_add(c.chain_reuses_total);
        }
        Some(total)
    }

    /// Forgets `label`; `false` if it was not published.
    pub fn remove(&mut self, label: &str) -> bool {
        self.entries.remove(label);
        self.snapshot_counters.remove(label);
        self.counters.remove(label).is_some()
    }
}

fn counters_from_stats(tick: NetTick, stats: &SharedBaseStats) -> SharedBaseCounters {
    let distinct = usize::from(stats.base_tick.is_some());
    SharedBaseCounters {
        tick: stats.tick.or(Some(tick.0)),
        sends: stats.sends,
        steps_last: stats.steps_last,
        steps_total: stats.world_steps,
        distinct_bases: distinct,
        distinct_bases_max: distinct,
        max_bases: super::DEFAULT_MAX_BASES,
        fallbacks_last: stats.seats.iter().filter(|s| !s.on_base).count(),
        fallbacks_total: stats.seats.iter().map(|s| s.full_sends).sum(),
        encode_bytes_last: stats.delta_bytes,
        encode_bytes_total: stats.delta_bytes as u64,
        chain_reuses_last: 0,
        chain_reuses_total: 0,
    }
}
