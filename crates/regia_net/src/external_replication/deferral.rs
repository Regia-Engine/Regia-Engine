// SPDX-License-Identifier: MPL-2.0
//! The slow-link deferral order of [`super::ExternalReplication`] (ADR-16250), the per-client state
//! pace and the downstream cap.
//!
//! The default budget order packs offered records by priority accumulator. On a link that cannot
//! carry every changed entity every send, that order spends the budget evenly, so the entities
//! the player watches closely drift as far from the truth as distant ones. The deferral order
//! composes an over-budget update in tiers instead:
//!
//! 1. **Bypass**: the client's own entities and entities it has never been sent. They are packed
//!    first, and the packet budget grows (up to one datagram) to hold them; the overspend is a
//!    debt the next sends pay back.
//! 2. **Overdue**: entities not sent for `max_stale_ticks` (counted from the newest applied record
//!    instead when the newest send was lost), stalest applied record first. This tier is what makes
//!    the order cull nothing: the wait only grows until a record goes out, so every relevant entity
//!    reaches the top. Counting from the send rotates the tier: an overdue entity just sent waits
//!    for its acknowledgement in the lower tiers instead of taking the top of every send until then.
//! 3. **In flight**: entities whose newest record is still in flight, at most `in_flight_share` of
//!    the room the bypass tier leaves, by predicted drift (below). Refreshing them keeps the codec's
//!    chain near the state the client shows, so the next delta against an acknowledged baseline
//!    stays small.
//! 4. **Normal**: the rest, by predicted drift over distance: `wait_s × (speed + 1) /
//!    max(distance, near_m)`, times `in_view_weight` when the entity lies in front of the client's
//!    facing on the ground plane (+Y up). `wait_s` is the time since the entity was last sent.
//!
//! In-flight entities past their share drop below the normal tier (the spill tier) instead of
//! being withheld, so a budget the other tiers leave unused still carries them. A deferred entity
//! keeps the last record the client applied: [`super::ExternalInterpolator`] keeps showing (and
//! predicting from) it.

use serde::{Deserialize, Serialize};

/// How [`super::ExternalReplication`] packs a client's offered records when they do not all fit
/// its byte budget.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum ExternalBudgetOrder {
    /// By priority accumulator (class priority × game priority × distance factor, grown every
    /// send an entity waits). The default.
    #[default]
    Priority,
    /// The slow-link deferral order (module docs): own and new entities bypass the budget, then
    /// overdue, in-flight and drift-ranked entities.
    Deferral(DeferralOrder),
}

/// Settings of [`ExternalBudgetOrder::Deferral`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeferralOrder {
    /// Ticks since an entity was last sent (since its newest applied record when that send was
    /// lost) after which it is overdue (4 s at 60 Hz).
    pub max_stale_ticks: u32,
    /// Distances below this many metres rank as this distance (a nearby entity's drift does not
    /// grow without bound as it closes in).
    pub near_m: f32,
    /// Drift multiplier of an entity in front of the client's facing (>= 1; 1 turns it off).
    pub in_view_weight: f32,
    /// Cosine of the half angle that counts as in front, on the ground plane.
    pub view_cos: f32,
    /// Share of the room left after the bypass tier that in-flight entities may take, `0..=1`.
    pub in_flight_share: f32,
}

impl Default for DeferralOrder {
    fn default() -> Self {
        Self {
            max_stale_ticks: 240,
            near_m: 40.0,
            in_view_weight: 2.0,
            view_cos: 0.5,
            in_flight_share: 0.5,
        }
    }
}

impl DeferralOrder {
    /// Checks the settings: the field name and the problem when one is out of range.
    pub fn check(&self) -> Result<(), (&'static str, String)> {
        if self.max_stale_ticks == 0 {
            return Err(("budget_order.max_stale_ticks", "must be >= 1".into()));
        }
        if !(self.near_m > 0.0 && self.near_m.is_finite()) {
            return Err(("budget_order.near_m", format!("must be > 0, is {}", self.near_m)));
        }
        if !(self.in_view_weight >= 1.0 && self.in_view_weight.is_finite()) {
            return Err((
                "budget_order.in_view_weight",
                format!("must be >= 1, is {}", self.in_view_weight),
            ));
        }
        if !(-1.0..=1.0).contains(&self.view_cos) {
            return Err((
                "budget_order.view_cos",
                format!("must be in -1..=1, is {}", self.view_cos),
            ));
        }
        if !(0.0..=1.0).contains(&self.in_flight_share) {
            return Err((
                "budget_order.in_flight_share",
                format!("must be in 0..=1, is {}", self.in_flight_share),
            ));
        }
        Ok(())
    }
}

/// A deferral tier (module docs), in pack order; the codec packs higher tiers first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DeferTier {
    /// In-flight entities past their share.
    Spill = 0,
    /// Ranked by drift over distance.
    Normal = 1,
    /// The newest record is in flight.
    InFlight = 2,
    /// Not sent for the limit (or the newest send lost and the applied record that old).
    Overdue = 3,
}

/// Bits of a codec priority below the tier.
const TIER_SHIFT: u32 = 29;
const SCORE_MAX: u32 = (1 << TIER_SHIFT) - 1;

/// The codec priority of an entity in `tier` with a non-negative `score` (higher packs first).
/// Below the bypass priority (`u32::MAX`), which the caller assigns.
pub(super) fn tier_priority(tier: DeferTier, score: f32) -> u32 {
    // A non-negative finite f32's bits order like the value; three low mantissa bits go so the
    // tier fits above it.
    let score = if score.is_finite() {
        score.max(0.0)
    } else {
        f32::MAX
    };
    let bits = (score.to_bits() >> 3).min(SCORE_MAX);
    (((tier as u32) << TIER_SHIFT) | bits).min(u32::MAX - 1)
}

/// The tier of an offered entity that does not bypass the budget. `wait` is the ticks since it was
/// last sent (since its newest applied record when that send was lost).
pub(super) fn tier_of(order: &DeferralOrder, wait: u32, in_flight: bool) -> DeferTier {
    if wait >= order.max_stale_ticks {
        DeferTier::Overdue
    } else if in_flight {
        DeferTier::InFlight
    } else {
        DeferTier::Normal
    }
}

/// The in-flight and normal tiers' score: predicted drift in metres over the ranking distance,
/// weighted when in view. `facing` is the client's view direction (any length; ignored when not
/// finite or flat).
pub(super) fn drift_score(
    order: &DeferralOrder,
    wait_s: f32,
    speed: f32,
    distance: Option<f32>,
    to_entity: Option<glam::Vec3>,
    facing: Option<glam::Vec3>,
) -> f32 {
    let speed = if speed.is_finite() { speed.max(0.0) } else { 0.0 };
    let drift = wait_s.max(0.0) * (speed + 1.0);
    let range = distance
        .filter(|d| d.is_finite())
        .unwrap_or(order.near_m)
        .max(order.near_m);
    let weight = match (to_entity, facing) {
        (Some(to), Some(f)) if in_view(to, f, order.view_cos) => order.in_view_weight,
        _ => 1.0,
    };
    drift / range * weight
}

/// Whether `to` (viewpoint to entity) lies within the half angle of `facing`, on the ground plane.
fn in_view(to: glam::Vec3, facing: glam::Vec3, view_cos: f32) -> bool {
    let to = glam::Vec2::new(to.x, to.z);
    let facing = glam::Vec2::new(facing.x, facing.z);
    let (Some(to), Some(facing)) = (to.try_normalize(), facing.try_normalize()) else {
        // An entity at the viewpoint is in view; a flat or invalid facing weights nothing.
        return to.length_squared() == 0.0 && facing.is_finite() && facing.length_squared() > 0.0;
    };
    to.dot(facing) >= view_cos
}

/// A client's downstream cap: the most bytes per second the server may send it. State replication
/// gets four fifths of it (the rest is left for reliable traffic: chat, events, files), never less
/// than `floor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownstreamCap {
    /// The cap, bytes per second.
    pub bytes_per_second: u32,
    /// The least state rate, bytes per second, however low the cap.
    pub floor: u32,
}

impl DownstreamCap {
    /// The default floor: 16 KiB/s.
    pub const DEFAULT_FLOOR: u32 = 16 * 1024;

    /// A cap of `bytes_per_second` with the default floor.
    pub fn new(bytes_per_second: u32) -> Self {
        Self {
            bytes_per_second,
            floor: Self::DEFAULT_FLOOR,
        }
    }

    /// The state rate the cap leaves: `max(cap × 4 / 5, floor)`.
    pub fn state_rate(&self) -> u32 {
        let share = u64::from(self.bytes_per_second) * 4 / 5;
        (share as u32).max(self.floor)
    }
}

/// Settings of a [`StatePace`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatePaceConfig {
    /// The first rate, bytes per second.
    pub start: u32,
    /// The least rate, bytes per second.
    pub floor: u32,
    /// The most rate, bytes per second (the downstream share, or the transport's admit rate).
    pub ceiling: u32,
    /// Milliseconds between two samples the pace acts on.
    pub sample_ms: u64,
    /// A first round trip below this many milliseconds (a LAN) jumps the rate to the ceiling.
    pub fast_rtt_ms: f32,
    /// Outbound loss, `0..=1`, at or above which a cut is possible.
    pub cut_loss: f32,
    /// Round-trip rise over the lowest seen, in milliseconds, above which a cut is possible.
    pub cut_delay_ms: f32,
    /// Milliseconds after a cut before the pace probes upward again.
    pub hold_ms: u64,
}

impl Default for StatePaceConfig {
    fn default() -> Self {
        Self {
            start: 64 * 1024,
            floor: 16 * 1024,
            ceiling: 160 * 1024,
            sample_ms: 1_000,
            fast_rtt_ms: 20.0,
            cut_loss: 0.05,
            cut_delay_ms: 125.0,
            hold_ms: 5_000,
        }
    }
}

/// One measurement a [`StatePace`] takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaceSample {
    /// Now, milliseconds on any monotonic clock.
    pub now_ms: u64,
    /// The smoothed round trip, milliseconds.
    pub rtt_ms: f32,
    /// Outbound loss over the last interval, `0..=1`.
    pub loss: f32,
    /// State bytes per second actually sent over the last interval.
    pub sent_bps: f32,
    /// The connection was interrupted (a stall, a path change): the sample says nothing.
    pub interrupted: bool,
}

/// A per-client state pace: the rate to feed [`super::ExternalReplication::set_allowance`].
///
/// It cuts by a quarter only when the round trip has risen past `cut_delay_ms` over the lowest
/// seen AND outbound loss is at least `cut_loss`: loss alone (a lossy radio) or delay alone (a
/// queue that is not overflowing) does not slow the state. After a cut it holds `hold_ms`, then
/// probes up by a quarter on each sample in which the sender used at least half the rate (a rate
/// nobody fills is not evidence the path holds more).
#[derive(Debug, Clone, PartialEq)]
pub struct StatePace {
    config: StatePaceConfig,
    rate: u32,
    base_rtt: Option<f32>,
    last_sample: Option<u64>,
    held_until: u64,
    cuts: u64,
    probes: u64,
}

impl StatePace {
    /// A pace at `config.start`, clamped to `floor..=ceiling`.
    pub fn new(config: StatePaceConfig) -> Self {
        let ceiling = config.ceiling.max(config.floor);
        Self {
            rate: config.start.clamp(config.floor, ceiling),
            config,
            base_rtt: None,
            last_sample: None,
            held_until: 0,
            cuts: 0,
            probes: 0,
        }
    }

    /// The rate, bytes per second.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Cuts made so far.
    pub fn cuts(&self) -> u64 {
        self.cuts
    }

    /// Upward probes made so far.
    pub fn probes(&self) -> u64 {
        self.probes
    }

    /// The lowest round trip seen, milliseconds.
    pub fn base_rtt_ms(&self) -> Option<f32> {
        self.base_rtt
    }

    /// Moves the ceiling (a new downstream share); the rate follows it down at once.
    pub fn set_ceiling(&mut self, ceiling: u32) {
        self.config.ceiling = ceiling.max(self.config.floor);
        self.rate = self.rate.min(self.config.ceiling);
    }

    /// Takes a sample. Samples closer than `sample_ms` to the last acted-on one, interrupted ones
    /// and ones with a round trip that is not finite and positive change nothing. Returns the
    /// rate.
    pub fn sample(&mut self, s: PaceSample) -> u32 {
        if s.interrupted || !(s.rtt_ms.is_finite() && s.rtt_ms > 0.0) {
            return self.rate;
        }
        if self
            .last_sample
            .is_some_and(|t| s.now_ms.saturating_sub(t) < self.config.sample_ms)
        {
            return self.rate;
        }
        let first = self.last_sample.is_none();
        self.last_sample = Some(s.now_ms);
        let ceiling = self.config.ceiling.max(self.config.floor);
        if first && s.rtt_ms < self.config.fast_rtt_ms {
            self.rate = ceiling;
        }
        let base = self.base_rtt.map_or(s.rtt_ms, |b| b.min(s.rtt_ms));
        self.base_rtt = Some(base);
        let loss = if s.loss.is_finite() { s.loss } else { 0.0 };
        if loss >= self.config.cut_loss && s.rtt_ms - base > self.config.cut_delay_ms {
            let cut = (u64::from(self.rate) * 3 / 4) as u32;
            self.rate = cut.max(self.config.floor);
            self.held_until = s.now_ms.saturating_add(self.config.hold_ms);
            self.cuts += 1;
        } else if s.now_ms >= self.held_until
            && self.rate < ceiling
            && s.sent_bps.is_finite()
            && s.sent_bps >= self.rate as f32 / 2.0
        {
            let probe = (u64::from(self.rate) * 5 / 4).min(u64::from(ceiling)) as u32;
            self.rate = probe;
            self.probes += 1;
        }
        self.rate
    }
}
