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

/// Totals over a shared base's life, and the last send's own numbers.
#[derive(Debug, Clone, Default)]
pub(super) struct Counters {
    pub(super) first_tick: Option<NetTick>,
    pub(super) last_tick: Option<NetTick>,
    /// The last send's anchor.
    pub(super) base_tick: Option<NetTick>,
    sends: u64,
    world_steps: u64,
    steps_last: u32,
    elapsed: Duration,
}

impl Counters {
    pub(super) fn record(&mut self, tick: NetTick, base: Option<NetTick>, steps: u32, elapsed: Duration) {
        self.first_tick.get_or_insert(tick);
        self.last_tick = Some(tick);
        self.base_tick = base;
        self.sends += 1;
        self.world_steps += u64::from(steps);
        self.steps_last = steps;
        self.elapsed = elapsed;
    }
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

    /// Publishes [`Self::stats`] under `label` in `into`, stamped with the last send's tick. Returns
    /// `false` as [`NetSharedBaseStats::publish`] does.
    pub fn publish_stats(&self, into: &mut NetSharedBaseStats, label: &str) -> bool {
        let tick = self.counters.last_tick.unwrap_or_default();
        into.publish(label, tick, self.stats())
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

/// Shared base stats a host publishes for agents (`net.shared_base_stats`, ADR-16965). A shared base
/// lives in the game's own code, where the engine cannot find it, so the host calls
/// [`SharedBase::publish_stats`] under a label at whatever rate it likes. It names every seat's view mask,
/// so publish it on the server only. An ECS resource with the `ecs` feature; a plain value without.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct NetSharedBaseStats {
    entries: BTreeMap<String, SharedBaseStatsEntry>,
}

impl NetSharedBaseStats {
    /// The most labels kept; a new label past it is refused (an existing one still refreshes).
    pub const MAX_LABELS: usize = 16;

    /// Stores `stats` as the newest snapshot of `label`, taken at `tick`. Returns `false` (and stores
    /// nothing) for a new label when [`Self::MAX_LABELS`] labels are already held.
    pub fn publish(&mut self, label: &str, tick: NetTick, stats: SharedBaseStats) -> bool {
        if let Some(entry) = self.entries.get_mut(label) {
            entry.tick = tick.0;
            entry.publishes += 1;
            entry.stats = stats;
            return true;
        }
        if self.entries.len() >= Self::MAX_LABELS {
            return false;
        }
        self.entries.insert(
            label.to_owned(),
            SharedBaseStatsEntry {
                tick: tick.0,
                publishes: 1,
                stats,
            },
        );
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

    /// Forgets `label`; `false` if it was not published.
    pub fn remove(&mut self, label: &str) -> bool {
        self.entries.remove(label).is_some()
    }
}
