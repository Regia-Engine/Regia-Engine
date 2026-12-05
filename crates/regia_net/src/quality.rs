// SPDX-License-Identifier: MPL-2.0
//! Connection quality: one [`PeerQuality`] per link with a [`LinkGrade`] (spec 120 § 13.1,
//! ADR-8182).
//!
//! Both ends keep a `QualityTracker` per link. Every [`QUALITY_SAMPLE_MS`] it samples the
//! connection's cumulative counters into windows of [`QUALITY_WINDOW_MS`] and derives:
//!
//! * round-trip time: the smoothed value (RFC 6298 `SRTT`), its variation (`RTTVAR`) and the p50
//!   and p95 of the raw samples in the window;
//! * one-way jitter: the RFC 3550 § 6.4.1 interarrival jitter of the peer's clock stamps (the
//!   server's tick syncs, the client's clock records), next to `RTTVAR`;
//! * loss in both directions: `loss_out` from this end's acknowledgments, `loss_in` as the peer
//!   measured what this end sent (the server's `LinkFeedback` for a client), and `loss_recv` from
//!   the packet numbers this end received. A fraction stays 0 below [`MIN_LOSS_PACKETS`]. The
//!   grade reads it as 0 until four losses and a Wilson lower bound at z = 2 clears 75 % of
//!   the `Good` loss limit, so two losses in a short window cannot show `Fair` (ADR-10450);
//! * input lateness: missing and late input fractions over the window (server-measured; a client
//!   learns them from `LinkFeedback`).
//!
//! The grade is [`GOOD_LIMITS`] / [`FAIR_LIMITS`] on those, and on the delivery evidence a bad
//! link shows before a loss fraction can (ADR-10450): the mean absolute deviation of the
//! round-trip samples ([`PeerQuality::rtt_mad_ms`]), the fraction of those samples later than the
//! window's minimum by [`LATE_MARGIN_MS`] ([`PeerQuality::late_ratio`]: jitter, a delayed
//! acknowledgment, or a late retransmission), the fraction of clock-stamp gaps longer than
//! the median by [`GAP_MARGIN_MS`] ([`PeerQuality::gap_ratio`]: an inter-arrival gap or a burst),
//! and the arrival core ([`PeerQuality::arrival_core_ms`]: the width of the shortest interval
//! that covers half the gaps between accepted packets). RFC 9002 records one round-trip sample
//! from the largest acknowledged packet, so a side that sends little still has this core from
//! what it receives. The two fractions stay 0 until [`MIN_DELIVERY_SAMPLES`] and a Wilson lower
//! bound at z = 2 clears 75 % of the `Good` limit, so a few samples cannot move the grade. A worse grade shows
//! after it held for [`DEGRADE_HOLD_MS`], a better one after it held for [`RECOVER_HOLD_MS`] with
//! every signal under [`RECOVER_MARGIN`] of the better grade's limit, and `Interrupted` shows at
//! once (it is already debounced by the silence policy's `interrupt_ms`). The degrade timer keeps
//! running while the counted signals stay past [`RECOVER_MARGIN`] of the limit (a Schmitt band);
//! the spread signals must stay past the limit itself (ADR-10518). A link that received nothing
//! since the last sample moves no grade.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::connection::Connection;

/// The window every quality signal covers, milliseconds (spec 120 § 13.1: "last 10 s").
pub const QUALITY_WINDOW_MS: u64 = 10_000;
/// How often a tracker samples its connection and re-grades, milliseconds.
pub const QUALITY_SAMPLE_MS: u64 = 250;
/// How long a worse grade must hold before it shows, milliseconds. The signals are 10 s window
/// values, so they move slowly; the hold and the [`RECOVER_MARGIN`] band keep the grade steady.
pub const DEGRADE_HOLD_MS: u64 = 500;
/// How long a better grade must hold before it shows, milliseconds (spec 120 § 13.1: 2 s).
pub const RECOVER_HOLD_MS: u64 = 2_000;
/// A better grade counts only while every signal is under this fraction of its limits, so a
/// signal that sits on a limit does not flip the grade back and forth.
pub const RECOVER_MARGIN: f32 = 0.75;
/// Resolved packets a loss window needs before its fraction counts toward the grade: the fewest
/// at which one lost packet stays under [`RECOVER_MARGIN`] of the `Good` loss limit
/// (1 / 67 < 0.75 x 2 %). With fewer, a single loss reads as a loss rate past the limit and a
/// clean link shows `Fair` for seconds after it starts (ADR-8889; it was 32).
pub const MIN_LOSS_PACKETS: u64 = 67;
/// Lost packets a window needs before its fraction can move the grade. Three losses at
/// [`MIN_LOSS_PACKETS`] put the Wilson lower bound on the recovery band while the raw ratio
/// (about 4.5 %) is already past the `Good` loss limit. Fewer than this publish 0 (ADR-10450).
const MIN_CONFIDENT_LOSSES: u64 = 4;
/// Simulated ticks an input window needs before its fractions count toward the grade.
pub const MIN_INPUT_TICKS: u64 = 30;
/// Round-trip samples, or clock-stamp gaps, a delivery window needs before its ratio or its
/// deviation can move the grade (ADR-10450). Below this the signals read 0.
pub const MIN_DELIVERY_SAMPLES: u64 = 16;
/// A round-trip sample is late when it exceeds the minimum in the window by this many
/// milliseconds. Good-wifi adds at most 8 ms of jitter and a rare 10 ms reorder; a 2 ms wired
/// path and a 0 ms LAN path add none. Bad-wifi's two independent 0-30 ms jitters put most
/// samples past this (ADR-10450).
pub const LATE_MARGIN_MS: f32 = 24.0;
/// A clock-stamp gap is long when it exceeds the median gap in the window by this many
/// milliseconds (an inter-arrival gap or the wait after a burst). The stamps are sent about
/// every [`QUALITY_SAMPLE_MS`]; a clean link's scheduling sits inside this margin (ADR-10450).
pub const GAP_MARGIN_MS: u64 = 40;
/// Inter-arrival gaps the arrival core needs before it can move the grade (ADR-10450). Sixteen
/// can make one short mode the whole half. Twice that keeps the half on the dense send period,
/// and a 30 Hz stream still fills it inside the first second.
pub const ARRIVAL_CORE_SAMPLES: usize = 32;
/// An inter-arrival gap longer than this, milliseconds, is silence or a handshake hole, not path
/// spread. Bad-wifi adds at most 30 ms of jitter and 30 ms of reorder to a stream whose period
/// is well under this, so a delivered pair lands inside it unless the sender was idle. A
/// keepalive spaced further apart publishes no arrival core and is graded from its round
/// trips (ADR-10450).
pub const ARRIVAL_GAP_KEEP_MS: u64 = 80;
/// `z²` of the Wilson score lower bound on a delivery ratio (z = 2, about 95 %). The bound is
/// the one in the NIST/SEMATECH e-Handbook §§ 7.2.4 and 7.2.4.1.
const WILSON_Z2: f64 = 4.0;
/// After an interruption ends, the loss, RTT and input windows restart this long after the
/// restore: packets sent into the outage resolve as lost only once traffic flows again, and they
/// and the ticks simulated without the peer describe the outage, not the link.
pub const RESTORE_SETTLE_MS: u64 = 1_000;
/// RTT samples a tracker keeps at most (a peer cannot grow it). Clock-stamp gaps, arrival gaps
/// and transit samples share the cap (ADR-10518).
const MAX_RTT_SAMPLES: usize = 1_024;
/// The part of a steady round trip the RTT bars do not count, milliseconds (ADR-10518). The
/// bars read the p95 over the window's median, and the median only past this: spec 120 § 1.1
/// keeps a link playable through 650 ms, which is this allowance plus the 150 ms `Good` bar.
/// A steady 600 ms path is distance, not an impaired link; a steady 650 ms one is `Fair`.
pub const RTT_STEADY_ALLOWANCE_MS: f32 = 500.0;
/// Loss rate a clean link stays under (ADR-10518): good-wifi loses 0.2 % each way. The grade
/// reads a direction's loss once the Wilson lower bound at z = 2 of both directions' losses
/// together clears this, so the evidence of the two directions adds up inside the first seconds.
pub const LOSS_EVIDENCE_FLOOR: f32 = 0.005;
/// Losses, both directions together, the pooled evidence needs before it can move the grade.
const MIN_POOLED_LOSSES: u64 = 3;
/// A peer that sent no new input for this long is idle, not late (ADR-10518): its missing
/// ticks are not the link's.
pub const INPUT_IDLE_MS: u64 = 250;

/// The limits a link must stay under for a grade (spec 120 § 13.1).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GradeLimits {
    /// Round-trip time p95 over the window, milliseconds.
    pub rtt_p95_ms: f32,
    /// Loss fraction, the worst of `loss_out`, `loss_in` and `loss_recv`.
    pub loss: f32,
    /// Fraction of simulated ticks without this peer's input.
    pub inputs_missing: f32,
    /// Mean absolute deviation of the round-trip samples, milliseconds. `0` until
    /// [`MIN_DELIVERY_SAMPLES`] (ADR-10450). Graded only on a link without transit samples (the
    /// peer reports no receive timestamps), because a round trip also holds both hosts' poll
    /// waits (ADR-10518).
    pub rtt_mad_ms: f32,
    /// Width of the shortest interval that covers half the inter-arrival gaps, milliseconds.
    /// `0` until [`ARRIVAL_CORE_SAMPLES`] gaps of at most [`ARRIVAL_GAP_KEEP_MS`] (ADR-10450).
    /// Graded only on a link without transit samples: a gap also holds the sender's own
    /// schedule (ADR-10518).
    pub arrival_core_ms: f32,
    /// Mean absolute deviation of the one-way transit of what this end received, milliseconds
    /// ([`PeerQuality::transit_mad_ms`]). `0` until [`MIN_DELIVERY_SAMPLES`] (ADR-10518).
    pub transit_mad_ms: f32,
    /// Late-packet ratio: round trips later than the window's minimum by [`LATE_MARGIN_MS`].
    /// `0` until the Wilson lower bound is confident (ADR-10450).
    pub late_ratio: f32,
    /// Long clock-stamp gaps: gaps later than the median by [`GAP_MARGIN_MS`]. `0` until the
    /// Wilson lower bound is confident (ADR-10450).
    pub gap_ratio: f32,
}

/// `Good`: RTT p95 under 150 ms over the steady part ([`PeerQuality::rtt_excess_ms`]), loss
/// under 2 %, missing inputs under 0.5 %, round-trip deviation under 6 ms and arrival core under
/// 12 ms (both without transit samples), transit deviation under 5 ms, late-packet ratio under
/// 20 %, long-gap ratio under 20 %.
pub const GOOD_LIMITS: GradeLimits = GradeLimits {
    rtt_p95_ms: 150.0,
    loss: 0.02,
    inputs_missing: 0.005,
    rtt_mad_ms: 6.0,
    arrival_core_ms: 12.0,
    transit_mad_ms: 5.0,
    late_ratio: 0.20,
    gap_ratio: 0.20,
};
/// `Fair`: RTT p95 under 300 ms over the steady part, loss under 5 %, missing inputs under 2 %,
/// round-trip deviation under 12 ms and arrival core under 24 ms (both without transit samples),
/// transit deviation under 10 ms, late-packet ratio under 55 %, long-gap ratio under 55 %; `Poor`
/// otherwise.
pub const FAIR_LIMITS: GradeLimits = GradeLimits {
    rtt_p95_ms: 300.0,
    loss: 0.05,
    inputs_missing: 0.02,
    rtt_mad_ms: 12.0,
    arrival_core_ms: 24.0,
    transit_mad_ms: 10.0,
    late_ratio: 0.55,
    gap_ratio: 0.55,
};

/// How a link feels, for a HUD's connection icon (spec 120 § 13.1). Ordered from best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkGrade {
    /// Under every [`GOOD_LIMITS`] limit.
    #[default]
    Good,
    /// Under every [`FAIR_LIMITS`] limit.
    Fair,
    /// Over a [`FAIR_LIMITS`] limit.
    Poor,
    /// The peer is silent past the silence policy's `interrupt_ms` (spec 120 § 10.2).
    Interrupted,
}

impl LinkGrade {
    /// `"good"`, `"fair"`, `"poor"` or `"interrupted"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Fair => "fair",
            Self::Poor => "poor",
            Self::Interrupted => "interrupted",
        }
    }
}

impl std::fmt::Display for LinkGrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the transport knows about one peer's link, for the game's HUD and its own decisions
/// (spec 120 § 13.1). Fractions are `0.0..=1.0`. Signals without enough samples read `0`.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerQuality {
    /// Smoothed round-trip time (RFC 6298 `SRTT`), milliseconds.
    pub rtt_ms: f32,
    /// Median raw round-trip sample over the last [`QUALITY_WINDOW_MS`], milliseconds.
    pub rtt_p50_ms: f32,
    /// 95th percentile raw round-trip sample over the same window, milliseconds.
    pub rtt_p95_ms: f32,
    /// Round-trip variation (RFC 6298 `RTTVAR`), milliseconds.
    pub rttvar_ms: f32,
    /// One-way interarrival jitter of what the peer sends (RFC 3550 § 6.4.1), milliseconds.
    pub jitter_ms: f32,
    /// Loss on what this end sent, as this end measured it from acknowledgments, last 10 s.
    pub loss_out: f32,
    /// Loss on what this end sent, as the peer measured it: for a client the upstream loss the
    /// server reports in `LinkFeedback`. `0` on the server (clients send no loss report).
    pub loss_in: f32,
    /// Loss on what the peer sent this end, measured here from packet numbers, last 10 s: for a
    /// client the downstream loss; for the server the upstream loss it reports to the client.
    pub loss_recv: f32,
    /// Queueing delay over the minimum RTT in the rate controller's latest round, milliseconds
    /// (spec 120 § 4.2; `LinkStats::queue_delay_ms`, ADR-8889).
    pub queue_delay_ms: f32,
    /// Rate the controller lets the game's own traffic use now, bytes per second
    /// (`LinkStats::send_allowance_bps`; `u32::MAX` with the controller off, ADR-8889).
    pub send_allowance_bps: u32,
    /// What this end sent over the last second, bytes per second.
    pub sent_bps: u32,
    /// The server-measured 5th percentile input arrival margin, ticks (`LinkFeedback`).
    pub input_margin_p5: i16,
    /// Fraction of simulated ticks whose input arrived after the tick, last 10 s.
    pub inputs_late: f32,
    /// Fraction of simulated ticks without this peer's input, last 10 s.
    pub inputs_missing: f32,
    /// Mean absolute deviation of the raw round-trip samples in the window, milliseconds.
    /// `0` until [`MIN_DELIVERY_SAMPLES`] (ADR-10450). This is the window's own deviation, not
    /// the connection's smoothed [`Self::rttvar_ms`], so an outage does not keep a stale value.
    pub rtt_mad_ms: f32,
    /// Width of the shortest interval that covers half the gaps between accepted packets,
    /// milliseconds (Rousseeuw's shortest half). A gap over [`ARRIVAL_GAP_KEEP_MS`] is silence
    /// or a handshake hole and is not a sample. `0` until [`ARRIVAL_CORE_SAMPLES`] kept gaps
    /// (ADR-10450). The send period is a tight cluster on a clean path, so a same-flush pair
    /// and a rare long gap sit outside the half and do not widen it. RFC 9002 records one
    /// round-trip sample per acknowledgment of the largest packet, so a side that sends little
    /// still has this width from what it receives.
    pub arrival_core_ms: f32,
    /// Fraction of round-trip samples later than the window's minimum by [`LATE_MARGIN_MS`]
    /// (jitter, a delayed acknowledgment, or a retransmission whose round trip itself ran long).
    /// `0` until [`MIN_DELIVERY_SAMPLES`] and the Wilson lower bound at z = 2 clears 75 % of the
    /// `Good` limit, so a few late packets publish nothing (ADR-10450).
    pub late_ratio: f32,
    /// Fraction of clock-stamp gaps longer than the median gap by [`GAP_MARGIN_MS`] (an
    /// inter-arrival gap, or the wait after a burst). Gated the same way as [`Self::late_ratio`].
    pub gap_ratio: f32,
    /// Mean absolute deviation of the one-way transit of the packets the peer sent this end,
    /// over the last [`QUALITY_WINDOW_MS`], milliseconds (ADR-10518): the upstream on the
    /// server, the downstream on a client. A transit is this end's poll that read the packet
    /// minus the peer's clock when it left: an acknowledgment frame that names the peer's newest
    /// arrival carries that arrival's time and how long the peer held it before sending (wire
    /// 6). The sender's own schedule (a 10 Hz sender, a burst, an idle player) and the way back
    /// are not in it, and this host's poll wait comes out (Sheppard's correction for grouped
    /// data). `0` until [`MIN_DELIVERY_SAMPLES`].
    /// From that many transit samples on, this replaces [`Self::rtt_mad_ms`] and
    /// [`Self::arrival_core_ms`] in the grade: both also hold a host's poll wait or schedule.
    pub transit_mad_ms: f32,
    /// Transit samples in the window behind [`Self::transit_mad_ms`]: one per received packet
    /// whose acknowledgment frame names the peer's newest arrival. `0` with a peer that has
    /// nothing to acknowledge.
    pub transit_samples: u32,
    /// The grade, with hysteresis.
    pub grade: LinkGrade,
    /// Whether the link is interrupted now.
    pub interrupted: bool,
}

impl PeerQuality {
    /// The worst of the three loss fractions.
    pub fn loss(&self) -> f32 {
        self.loss_out.max(self.loss_in).max(self.loss_recv)
    }

    /// The grade these signals have now, without hysteresis and without `Interrupted`.
    pub fn instant_grade(&self) -> LinkGrade {
        if self.within(&GOOD_LIMITS, 1.0) {
            LinkGrade::Good
        } else if self.within(&FAIR_LIMITS, 1.0) {
            LinkGrade::Fair
        } else {
            LinkGrade::Poor
        }
    }

    /// The round trip the RTT bars read, milliseconds (ADR-10518): the p95 over the window's
    /// median, where the median counts only past [`RTT_STEADY_ALLOWANCE_MS`]. A steady long
    /// path (its p95 near its median) stays under the bars up to spec 120 § 1.1's 650 ms; a
    /// tail of late round trips, or a median past the envelope, does not.
    pub fn rtt_excess_ms(&self) -> f32 {
        let steady = self.rtt_p50_ms.clamp(0.0, RTT_STEADY_ALLOWANCE_MS);
        (self.rtt_p95_ms - steady).max(0.0)
    }

    /// Whether every signal is under `margin` times `limits`.
    pub fn within(&self, limits: &GradeLimits, margin: f32) -> bool {
        self.within_split(limits, margin, margin)
    }

    /// Whether every counted signal (RTT, loss, missing inputs) is under `counted` times its
    /// limit and every spread signal (deviations, ratios, arrival core) under `spread` times its
    /// limit. With [`MIN_DELIVERY_SAMPLES`] transit samples in the window, the transit deviation
    /// stands for the round-trip deviation and the arrival core (ADR-10518).
    fn within_split(&self, limits: &GradeLimits, counted: f32, spread: f32) -> bool {
        let counted_ok = self.rtt_excess_ms() < limits.rtt_p95_ms * counted
            && self.loss() < limits.loss * counted
            && self.inputs_missing < limits.inputs_missing * counted;
        let host_free = if u64::from(self.transit_samples) >= MIN_DELIVERY_SAMPLES {
            self.transit_mad_ms < limits.transit_mad_ms * spread
        } else {
            self.rtt_mad_ms < limits.rtt_mad_ms * spread
                && self.arrival_core_ms < limits.arrival_core_ms * spread
        };
        counted_ok
            && host_free
            && self.late_ratio < limits.late_ratio * spread
            && self.gap_ratio < limits.gap_ratio * spread
    }
}

/// Wilson score lower bound at z = 2 (`z²` = `WILSON_Z2`). `0` when `n` is 0 or nothing
/// succeeded. Same counts give the same bound: the arithmetic is IEEE-754 on those counts, and
/// the sim clock never enters it (ADR-10450).
fn wilson_lower(successes: u64, n: u64) -> f32 {
    if n == 0 || successes == 0 {
        return 0.0;
    }
    let n = n as f64;
    let p = (successes as f64 / n).min(1.0);
    let denom = 1.0 + WILSON_Z2 / n;
    let centre = p + WILSON_Z2 / (2.0 * n);
    let margin = (WILSON_Z2 * (p * (1.0 - p) / n + WILSON_Z2 / (4.0 * n * n))).sqrt();
    ((centre - margin) / denom).max(0.0) as f32
}

/// The raw fraction `successes / n`, or `0` when the window is short or its Wilson lower bound
/// does not clear [`RECOVER_MARGIN`] of `good_limit`. A handful of events therefore cannot cross
/// a grade limit.
fn gated_fraction(successes: u64, n: u64, good_limit: f32) -> f32 {
    if n < MIN_DELIVERY_SAMPLES {
        return 0.0;
    }
    let lower = wilson_lower(successes, n);
    if lower < good_limit * RECOVER_MARGIN {
        0.0
    } else {
        (successes as f64 / n as f64) as f32
    }
}

/// Mean absolute deviation of `samples`, or `0` below [`MIN_DELIVERY_SAMPLES`].
fn mean_abs_dev(samples: &[f32]) -> f32 {
    let n = samples.len();
    if n < MIN_DELIVERY_SAMPLES as usize {
        return 0.0;
    }
    let n_f = n as f32;
    let mean = samples.iter().sum::<f32>() / n_f;
    samples.iter().map(|s| (s - mean).abs()).sum::<f32>() / n_f
}

/// Mean absolute deviation of `(transit, poll_wait)` samples with the receiving host's poll
/// wait taken out, milliseconds, or `0` below [`MIN_DELIVERY_SAMPLES`] (ADR-10518). A packet
/// read in a poll arrived somewhere in the wait since the previous poll, so each transit is
/// the path's plus up to that wait: grouped data, whose variance Sheppard's correction lowers
/// by `h² / 12` for a group width `h`. The deviation is scaled by the share of the variance
/// left after taking out the mean of `wait² / 12`, so a host that polls at 30 Hz does not read
/// its own 33 ms grid as path jitter, and a 1 ms poll takes out almost nothing.
fn poll_corrected_mad(samples: impl Iterator<Item = (f64, f64)> + Clone) -> f32 {
    let n = samples.clone().count();
    if n < MIN_DELIVERY_SAMPLES as usize {
        return 0.0;
    }
    let n_f = n as f64;
    let mean = samples.clone().map(|(d, _)| d).sum::<f64>() / n_f;
    let (mut abs, mut var, mut grid) = (0.0, 0.0, 0.0);
    for (d, w) in samples {
        abs += (d - mean).abs();
        var += (d - mean) * (d - mean);
        grid += w * w / 12.0;
    }
    let (mad, var, grid) = (abs / n_f, var / n_f, grid / n_f);
    if var <= 0.0 {
        return 0.0;
    }
    (mad * (1.0 - grid / var).max(0.0).sqrt()) as f32
}

/// Shortest interval, milliseconds, that covers half the gaps of at most [`ARRIVAL_GAP_KEEP_MS`].
/// `0` below [`ARRIVAL_CORE_SAMPLES`]. The length of the shortest half is Rousseeuw's robust
/// scale (JASA 1984): a minority of same-flush pairs or silence holes cannot widen it when the
/// send period is the dense half (ADR-10450).
fn arrival_core(gaps: &[u64]) -> f32 {
    let mut kept: Vec<u64> = gaps
        .iter()
        .copied()
        .filter(|gap| *gap <= ARRIVAL_GAP_KEEP_MS)
        .collect();
    let n = kept.len();
    if n < ARRIVAL_CORE_SAMPLES {
        return 0.0;
    }
    kept.sort_unstable();
    let cover = n.div_ceil(2);
    let mut best = u64::MAX;
    for window in kept.windows(cover) {
        best = best.min(window[window.len() - 1] - window[0]);
    }
    best as f32
}

/// Late-packet ratio and round-trip mean absolute deviation of `samples`.
fn late_and_mad(samples: &[f32]) -> (f32, f32) {
    let n = samples.len() as u64;
    if n == 0 {
        return (0.0, 0.0);
    }
    let min = samples.iter().copied().fold(f32::INFINITY, f32::min);
    let late = samples.iter().filter(|r| **r > min + LATE_MARGIN_MS).count() as u64;
    let ratio = gated_fraction(late, n, GOOD_LIMITS.late_ratio);
    (ratio, mean_abs_dev(samples))
}

/// Long-gap ratio of clock-stamp spacings, milliseconds.
fn gap_ratio_of(gaps: &[u64]) -> f32 {
    let n = gaps.len() as u64;
    if n == 0 {
        return 0.0;
    }
    let mut sorted = Vec::with_capacity(gaps.len());
    sorted.extend_from_slice(gaps);
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    let long = gaps
        .iter()
        .filter(|g| **g > median.saturating_add(GAP_MARGIN_MS))
        .count() as u64;
    gated_fraction(long, n, GOOD_LIMITS.gap_ratio)
}

/// A grade change, as `ClientEvent::QualityChanged` and `ServerEvent::QualityChanged` carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GradeChange {
    /// The grade shown before.
    pub from: LinkGrade,
    /// The grade shown now.
    pub to: LinkGrade,
}

/// RFC 3550 § 6.4.1 interarrival jitter: `J += (|D(i-1, i)| - J) / 16`, where `D` is the
/// difference of two consecutive arrivals' transit times (arrival minus the sender's stamp).
#[derive(Debug, Clone, Default)]
pub struct InterarrivalJitter {
    /// The sender stamp of the previous arrival, its unwrapped value and its transit time.
    last: Option<(u32, i64, i64)>,
    jitter: f64,
    samples: u64,
}

impl InterarrivalJitter {
    /// Takes one arrival at `arrival_ms` (this end's clock) of a packet the peer stamped
    /// `sent_ms` (its clock, wrapping).
    pub fn on_arrival(&mut self, sent_ms: u32, arrival_ms: u64) {
        let arrival = i64::try_from(arrival_ms).unwrap_or(i64::MAX);
        let sent = match self.last {
            None => i64::from(sent_ms),
            Some((last_raw, last_sent, _)) => last_sent + i64::from(sent_ms.wrapping_sub(last_raw) as i32),
        };
        let transit = arrival.saturating_sub(sent);
        if let Some((_, _, last_transit)) = self.last {
            let d = transit.saturating_sub(last_transit).unsigned_abs() as f64;
            self.jitter += (d - self.jitter) / 16.0;
            self.samples += 1;
        }
        self.last = Some((sent_ms, sent, transit));
    }

    /// The jitter estimate, milliseconds (`0` before two arrivals).
    pub fn jitter_ms(&self) -> f64 {
        self.jitter
    }

    /// Pairs of arrivals taken so far.
    pub fn samples(&self) -> u64 {
        self.samples
    }
}

/// Cumulative counter pairs sampled over time; the difference across the window.
#[derive(Debug, Clone, Default)]
struct CounterWindow {
    samples: VecDeque<(u64, u64, u64)>,
}

impl CounterWindow {
    fn push(&mut self, now: u64, a: u64, b: u64) {
        self.samples.push_back((now, a, b));
        // Keep the newest sample at or before the window start as the base.
        let start = now.saturating_sub(QUALITY_WINDOW_MS);
        while self.samples.len() > 1 && self.samples.get(1).is_some_and(|(t, _, _)| *t <= start) {
            self.samples.pop_front();
        }
    }

    fn delta(&self) -> (u64, u64) {
        match (self.samples.front(), self.samples.back()) {
            (Some(first), Some(last)) => (last.1.saturating_sub(first.1), last.2.saturating_sub(first.2)),
            _ => (0, 0),
        }
    }

    fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Packet numbers seen from the peer, unwrapped: how many it sent (progress of its newest
/// packet number) against how many arrived.
#[derive(Debug, Clone, Default)]
pub(crate) struct SeqProgress {
    last: Option<u16>,
    spanned: u64,
}

impl SeqProgress {
    /// Whether a first packet number was seen.
    pub(crate) fn has_base(&self) -> bool {
        self.last.is_some()
    }

    /// Takes the newest received packet number; returns the packet numbers spanned so far. A jump
    /// of half the sequence space or more is not progress (a wrap or a reset).
    pub(crate) fn update(&mut self, newest: Option<u16>) -> u64 {
        if let Some(seq) = newest {
            if let Some(last) = self.last {
                let span = seq.wrapping_sub(last);
                if span < 1 << 15 {
                    self.spanned += u64::from(span);
                    self.last = Some(seq);
                }
            } else {
                self.last = Some(seq);
            }
        }
        self.spanned
    }
}

/// Loss fraction of `lost` among `total`, or `0` with fewer than [`MIN_LOSS_PACKETS`].
/// This is the reported ratio. The grade uses [`graded_fraction`].
fn fraction(lost: u64, total: u64) -> f32 {
    if total < MIN_LOSS_PACKETS {
        0.0
    } else {
        (lost.min(total) as f64 / total as f64) as f32
    }
}

/// The loss fraction the grade reads. `0` when [`fraction`] is `0`, when fewer than
/// [`MIN_CONFIDENT_LOSSES`] were lost, or when the Wilson lower bound at z = 2 does not clear
/// [`RECOVER_MARGIN`] of the `Good` loss limit. The reported fields stay on [`fraction`]: a
/// bound that opens snaps from 0 to the raw ratio, and the peer's echoed copy is one report
/// behind (ADR-10450).
fn graded_fraction(lost: u64, total: u64) -> f32 {
    let lost = lost.min(total);
    if total < MIN_LOSS_PACKETS || lost < MIN_CONFIDENT_LOSSES {
        return 0.0;
    }
    let lower = wilson_lower(lost, total);
    if lower < GOOD_LIMITS.loss * RECOVER_MARGIN {
        0.0
    } else {
        (lost as f64 / total as f64) as f32
    }
}

/// Whether `lost` of `total` packets, both directions together, show a loss past a clean
/// link's: at least [`MIN_POOLED_LOSSES`] and a Wilson lower bound at z = 2 at or over
/// [`LOSS_EVIDENCE_FLOOR`] (ADR-10518). Each direction then grades on its own raw fraction.
fn pooled_loss_confident(lost: u64, total: u64) -> bool {
    lost >= MIN_POOLED_LOSSES && wilson_lower(lost, total) >= LOSS_EVIDENCE_FLOOR
}

/// A direction's raw loss fraction once the pooled evidence is confident: from
/// [`MIN_DELIVERY_SAMPLES`] resolved packets, not [`MIN_LOSS_PACKETS`] (ADR-10518). The
/// 67-packet floor keeps one loss from reading past the `Good` band; the pooled gate already
/// asks for three losses past a clean link's rate, and the floor alone held a 15 % downlink
/// loss back until about 2.2 s.
fn pooled_fraction(lost: u64, total: u64) -> f32 {
    if total < MIN_DELIVERY_SAMPLES {
        0.0
    } else {
        (lost.min(total) as f64 / total as f64) as f32
    }
}

/// Echoed `loss_in` the grade reads. A rate between the `Good` and `Fair` loss limits has no
/// sample count on this end: a short window on the peer reads about 2.3 % there, and grading
/// that echo shows `Fair` while the peer that counted the packets still grades 0. A rate under
/// the `Good` limit cannot leave `Good`. A rate at the `Fair` limit or beyond is a loss this
/// end should show (the 15 % upstream mirror) (ADR-10450).
fn graded_loss_in(loss_in: f32) -> f32 {
    if loss_in < GOOD_LIMITS.loss || loss_in >= FAIR_LIMITS.loss {
        loss_in
    } else {
        0.0
    }
}

/// The input side of one sample: totals since the join.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct InputTotals {
    /// The server's next tick to simulate.
    pub(crate) server_tick: u64,
    /// Inputs whose first copy arrived after their tick.
    pub(crate) late: u64,
    /// Ticks simulated without the peer's input.
    pub(crate) missing: u64,
    /// The missing ticks the grade reads: on the server the misses inside a live input stream
    /// (`InputArrivals::live_missing_total`); on a client the reported total (ADR-10518).
    pub(crate) graded_missing: u64,
    /// The 5th percentile arrival margin, ticks.
    pub(crate) margin_p5: i32,
}

/// One link's quality tracker. See the module docs.
#[derive(Debug, Default)]
pub(crate) struct QualityTracker {
    rtt: VecDeque<(u64, f32)>,
    scratch: Vec<f32>,
    /// Clock-stamp gaps in the window: `(arrival_ms, gap_ms)`.
    gaps: VecDeque<(u64, u64)>,
    /// Inter-arrival gaps of accepted packets in the window, at most [`ARRIVAL_GAP_KEEP_MS`]:
    /// `(arrival_ms, gap_ms)`.
    arrival_gaps: VecDeque<(u64, u64)>,
    /// One-way transit of what the peer sent, in the window: `(sampled_ms, transit_ms,
    /// poll_wait_ms)` (ADR-10518).
    transit: VecDeque<(u64, f64, f64)>,
    /// Arrival time of the previous clock stamp, so the next one has a gap.
    last_stamp_at: Option<u64>,
    jitter: InterarrivalJitter,
    out: CounterWindow,
    /// `out` without the start-up losses (`Connection::startup_losses`), for the grade
    /// (ADR-10518).
    out_graded: CounterWindow,
    recv: CounterWindow,
    seq: SeqProgress,
    late: CounterWindow,
    missing: CounterWindow,
    /// The window of `InputTotals::graded_missing` (ADR-10518).
    graded_missing_window: CounterWindow,
    next_sample_ms: Option<u64>,
    settle_until: Option<u64>,
    quality: PeerQuality,
    /// The grade the signals point at and since when, while it differs from the shown one.
    pending: Option<(LinkGrade, u64)>,
    /// Loss fractions the grade reads (`loss_out`, `loss_in`, `loss_recv`). `None` until the
    /// first sample, so a test that writes the quality fields and calls `regrade` grades on
    /// those fields. `loss_out` and `loss_recv` are [`graded_fraction`]. `loss_in` is
    /// [`graded_loss_in`]: the echo has no counts on this end.
    graded_loss: Option<(f32, f32, f32)>,
    /// Missing-input fraction the grade reads: the live-stream misses on the server, and `0` on
    /// a client that was idle in the window (ADR-10518). `None` until the first sample with
    /// input totals.
    graded_missing: Option<f32>,
    /// When this end last saw the input stream idle (ADR-10518).
    input_idle_at: Option<u64>,
    /// The grade shown before the current interruption.
    before_interrupt: LinkGrade,
    /// Packets received at the previous sample: a sample with none new is a silent link.
    last_received: u64,
}

impl QualityTracker {
    /// The latest quality.
    pub(crate) fn quality(&self) -> PeerQuality {
        self.quality
    }

    /// Takes one clock stamp of the peer that arrived at `now`.
    pub(crate) fn on_stamp(&mut self, sent_ms: u32, now: u64) {
        self.jitter.on_arrival(sent_ms, now);
        if let Some(prev) = self.last_stamp_at {
            let gap = now.saturating_sub(prev);
            // A peer can stamp every datagram: the window alone would hold as many gaps as it
            // can send (ADR-10518).
            if self.gaps.len() >= MAX_RTT_SAMPLES {
                self.gaps.pop_front();
            }
            self.gaps.push_back((now, gap));
            let start = now.saturating_sub(QUALITY_WINDOW_MS);
            while self.gaps.front().is_some_and(|(t, _)| *t < start) {
                self.gaps.pop_front();
            }
        }
        self.last_stamp_at = Some(now);
    }

    /// Notes that the input stream is idle at `now`: this client sent no input for
    /// [`INPUT_IDLE_MS`]. Missing inputs the peer reports for the next [`QUALITY_WINDOW_MS`] are
    /// this end's own silence, not the link's, and do not move the grade (ADR-10518).
    pub(crate) fn note_input_idle(&mut self, now: u64) {
        self.input_idle_at = Some(now);
    }

    /// Moves the link in or out of the interrupted state at once; returns the change.
    pub(crate) fn set_interrupted(&mut self, interrupted: bool, now: u64) -> Option<GradeChange> {
        if self.quality.interrupted == interrupted {
            return None;
        }
        self.quality.interrupted = interrupted;
        self.pending = None;
        let from = self.quality.grade;
        let to = if interrupted {
            self.before_interrupt = from;
            LinkGrade::Interrupted
        } else {
            self.settle_until = Some(now + RESTORE_SETTLE_MS);
            self.before_interrupt
        };
        self.quality.grade = to;
        (from != to).then_some(GradeChange { from, to })
    }

    /// Samples `conn` at most every [`QUALITY_SAMPLE_MS`] and re-grades; returns a change of the
    /// shown grade. `inputs` are the server's input totals for this peer (none for a spectator
    /// or before the first report); `loss_in` is the peer's report of what this end sent.
    pub(crate) fn sample(
        &mut self,
        now: u64,
        conn: &mut Connection,
        inputs: Option<InputTotals>,
        loss_in: Option<f32>,
    ) -> Option<GradeChange> {
        // Every observation, including several that landed in this poll. Keeping only the newest
        // left a bursty link with too few samples to grade (ADR-10450).
        for sample in conn.take_rtt_raw() {
            if self.rtt.len() >= MAX_RTT_SAMPLES {
                self.rtt.pop_front();
            }
            self.rtt.push_back((now, sample as f32));
        }
        for (transit, wait) in conn.take_transits() {
            if self.transit.len() >= MAX_RTT_SAMPLES {
                self.transit.pop_front();
            }
            self.transit.push_back((now, transit, wait));
        }
        for gap in conn.take_arrival_gaps() {
            if gap > ARRIVAL_GAP_KEEP_MS {
                continue;
            }
            if self.arrival_gaps.len() >= MAX_RTT_SAMPLES {
                self.arrival_gaps.pop_front();
            }
            self.arrival_gaps.push_back((now, gap));
        }
        if self.next_sample_ms.is_some_and(|t| now < t) {
            return None;
        }
        self.next_sample_ms = Some(now + QUALITY_SAMPLE_MS);
        let _span = tracing::trace_span!("regia_net::quality_sample").entered();
        if self.settle_until.is_some_and(|t| now >= t) {
            self.settle_until = None;
            self.out.clear();
            self.out_graded.clear();
            self.recv.clear();
            self.rtt.clear();
            self.arrival_gaps.clear();
            self.transit.clear();
            // Ticks simulated without the peer during the outage say nothing about the link.
            self.late.clear();
            self.missing.clear();
            self.graded_missing_window.clear();
            // A gap across the outage is the outage, not the link.
            self.gaps.clear();
            self.last_stamp_at = None;
        }
        let stats = conn.stats();
        self.out.push(now, stats.packets_acked, stats.packets_lost);
        self.out_graded.push(
            now,
            stats.packets_acked,
            stats.packets_lost.saturating_sub(conn.startup_losses()),
        );
        // Packets received before the first packet number was seen have no span to count against:
        // the window starts at the first sample with a baseline.
        let had_base = self.seq.has_base();
        let spanned = self.seq.update(conn.remote_seq());
        if had_base {
            self.recv.push(now, spanned, stats.packets_received);
        } else {
            self.recv.clear();
        }
        let start = now.saturating_sub(QUALITY_WINDOW_MS);
        while self.rtt.front().is_some_and(|(t, _)| *t < start) {
            self.rtt.pop_front();
        }
        while self.arrival_gaps.front().is_some_and(|(t, _)| *t < start) {
            self.arrival_gaps.pop_front();
        }
        while self.transit.front().is_some_and(|(t, _, _)| *t < start) {
            self.transit.pop_front();
        }
        self.scratch.clear();
        self.scratch.extend(self.rtt.iter().map(|(_, r)| *r));
        self.scratch.sort_unstable_by(f32::total_cmp);
        let pct = |s: &[f32], p: usize| s.get((s.len().max(1) - 1) * p / 100).copied().unwrap_or(0.0);
        let (late_ratio, rtt_mad_ms) = late_and_mad(&self.scratch);
        let gap_samples: Vec<u64> = self.gaps.iter().map(|(_, g)| *g).collect();
        let gap_ratio = gap_ratio_of(&gap_samples);
        let arrival_samples: Vec<u64> = self.arrival_gaps.iter().map(|(_, g)| *g).collect();
        let arrival_core_ms = arrival_core(&arrival_samples);
        let q = &mut self.quality;
        q.rtt_ms = stats.rtt_ms as f32;
        q.rttvar_ms = stats.jitter_ms as f32;
        q.rtt_p50_ms = pct(&self.scratch, 50);
        q.rtt_p95_ms = pct(&self.scratch, 95);
        q.late_ratio = late_ratio;
        q.rtt_mad_ms = rtt_mad_ms;
        q.arrival_core_ms = arrival_core_ms;
        q.transit_mad_ms = poll_corrected_mad(self.transit.iter().map(|(_, d, w)| (*d, *w)));
        q.transit_samples = u32::try_from(self.transit.len()).unwrap_or(u32::MAX);
        q.gap_ratio = gap_ratio;
        q.jitter_ms = self.jitter.jitter_ms() as f32;
        let (acked, lost) = self.out.delta();
        let out_total = acked + lost;
        let (spanned, got) = self.recv.delta();
        let recv_lost = spanned.saturating_sub(got);
        let loss_in_v = loss_in.unwrap_or(0.0).clamp(0.0, 1.0);
        q.loss_out = fraction(lost, out_total);
        q.loss_recv = fraction(recv_lost, spanned);
        q.loss_in = loss_in_v;
        // Both directions' counts are one link's evidence (ADR-10518): a short window holds
        // too few packets each way to tell 5 % from a clean link's 0.2 %, but together they do.
        // A packet that left before the peer's first acknowledgment and never arrived lost a
        // start-up race, not to the path: the grade leaves it out (ADR-10518).
        let (acked_g, lost_g) = self.out_graded.delta();
        let out_total_g = acked_g + lost_g;
        let pooled = pooled_loss_confident(
            lost_g.min(out_total_g) + recv_lost.min(spanned),
            out_total_g + spanned,
        );
        let graded = |lost: u64, total: u64| {
            let own = graded_fraction(lost, total);
            if pooled {
                own.max(pooled_fraction(lost, total))
            } else {
                own
            }
        };
        self.graded_loss = Some((
            graded(lost_g, out_total_g),
            graded_loss_in(loss_in_v),
            graded(recv_lost, spanned),
        ));
        q.sent_bps = (stats.send_kbps * 125.0).round().clamp(0.0, f64::from(u32::MAX)) as u32;
        // The rate controller's view of the path (spec 120 § 4.2, ADR-8889).
        q.queue_delay_ms = stats.queue_delay_ms as f32;
        q.send_allowance_bps = stats.send_allowance_bps;
        if let Some(i) = inputs {
            self.late.push(now, i.server_tick, i.late);
            self.missing.push(now, i.server_tick, i.missing);
            self.graded_missing_window
                .push(now, i.server_tick, i.graded_missing);
            let (ticks, late) = self.late.delta();
            let (_, missing) = self.missing.delta();
            let (_, graded_missing) = self.graded_missing_window.delta();
            let frac = |n: u64| {
                if ticks < MIN_INPUT_TICKS {
                    0.0
                } else {
                    (n.min(ticks) as f64 / ticks as f64) as f32
                }
            };
            q.inputs_late = frac(late);
            q.inputs_missing = frac(missing);
            let idle = self
                .input_idle_at
                .is_some_and(|t| now.saturating_sub(t) < QUALITY_WINDOW_MS);
            self.graded_missing = Some(if idle { 0.0 } else { frac(graded_missing) });
            q.input_margin_p5 = i.margin_p5.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        }
        // A silent link is the silence policy's to judge (`Interrupted` after `interrupt_ms`): what
        // the windows show while nothing arrives is the outage, not the link, so no grade moves.
        let silent = stats.packets_received == self.last_received;
        self.last_received = stats.packets_received;
        if q.interrupted || self.settle_until.is_some() || silent {
            self.pending = None;
            return None;
        }
        self.regrade(now)
    }

    fn regrade(&mut self, now: u64) -> Option<GradeChange> {
        let mut view = self.quality;
        if let Some((out, inn, recv)) = self.graded_loss {
            view.loss_out = out;
            view.loss_in = inn;
            view.loss_recv = recv;
        }
        if let Some(missing) = self.graded_missing {
            view.inputs_missing = missing;
        }
        let shown = view.grade;
        // A Schmitt trigger per grade boundary: `strict` crosses at the limits, `banded` at
        // RECOVER_MARGIN of them, so `strict <= banded`. A degrade starts when `strict` passes the
        // shown grade and keeps its timer while `held` stays past it; a recovery starts when
        // `banded` is better than the shown grade and keeps its timer while it stays better.
        // `held` keeps the band for the counted signals (a loss rate wobbling on its limit) but
        // not for the spread signals (ADR-10518): a deviation or a ratio is a window statistic
        // that sits in the band on a clean link, so a spike past the limit that falls back
        // under it does not show.
        let grade_at = |counted: f32, spread: f32| {
            if view.within_split(&GOOD_LIMITS, counted, spread) {
                LinkGrade::Good
            } else if view.within_split(&FAIR_LIMITS, counted, spread) {
                LinkGrade::Fair
            } else {
                LinkGrade::Poor
            }
        };
        let strict = view.instant_grade();
        let banded = grade_at(RECOVER_MARGIN, RECOVER_MARGIN);
        let held = grade_at(RECOVER_MARGIN, 1.0);
        let pending = self
            .pending
            .filter(|(g, _)| if *g > shown { held > shown } else { banded < shown });
        // A degrade shows the strict grade, or one step worse than the shown one while the signals
        // sit in the band past its limit.
        let one_worse = match shown {
            LinkGrade::Good => LinkGrade::Fair,
            _ => LinkGrade::Poor,
        };
        let (candidate, since) = match pending {
            Some((g, since)) if g > shown => (strict.max(one_worse).min(held), since),
            Some((_, since)) => (banded, since),
            None if strict > shown => (strict, now),
            None if banded < shown => (banded, now),
            None => {
                self.pending = None;
                return None;
            }
        };
        self.pending = Some((candidate, since));
        let hold = if candidate > shown {
            DEGRADE_HOLD_MS
        } else {
            RECOVER_HOLD_MS
        };
        if now.saturating_sub(since) < hold {
            return None;
        }
        self.pending = None;
        self.quality.grade = candidate;
        Some(GradeChange {
            from: shown,
            to: candidate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(rtt_p95_ms: f32, loss: f32, missing: f32) -> PeerQuality {
        PeerQuality {
            rtt_p95_ms,
            loss_out: loss,
            inputs_missing: missing,
            ..PeerQuality::default()
        }
    }

    #[test]
    fn grade_thresholds_are_the_spec_rows() {
        assert_eq!(q(149.0, 0.019, 0.004).instant_grade(), LinkGrade::Good);
        assert_eq!(q(150.0, 0.0, 0.0).instant_grade(), LinkGrade::Fair);
        assert_eq!(q(0.0, 0.02, 0.0).instant_grade(), LinkGrade::Fair);
        assert_eq!(q(0.0, 0.0, 0.005).instant_grade(), LinkGrade::Fair);
        assert_eq!(q(299.0, 0.049, 0.019).instant_grade(), LinkGrade::Fair);
        assert_eq!(q(300.0, 0.0, 0.0).instant_grade(), LinkGrade::Poor);
        assert_eq!(q(0.0, 0.05, 0.0).instant_grade(), LinkGrade::Poor);
        assert_eq!(q(0.0, 0.0, 0.02).instant_grade(), LinkGrade::Poor);
        // The worst direction counts.
        let mut two_way = q(0.0, 0.0, 0.0);
        two_way.loss_recv = 0.06;
        assert_eq!(two_way.instant_grade(), LinkGrade::Poor);
        two_way.loss_recv = 0.0;
        two_way.loss_in = 0.03;
        assert_eq!(two_way.instant_grade(), LinkGrade::Fair);
    }

    #[test]
    fn grades_order_best_to_worst_and_name_lowercase() {
        assert!(LinkGrade::Good < LinkGrade::Fair && LinkGrade::Fair < LinkGrade::Poor);
        assert!(LinkGrade::Poor < LinkGrade::Interrupted);
        for g in [
            LinkGrade::Good,
            LinkGrade::Fair,
            LinkGrade::Poor,
            LinkGrade::Interrupted,
        ] {
            // The serde name is the lowercase name the agent protocol shows.
            let text = ron::to_string(&g).expect("ron");
            assert_eq!(text.to_lowercase(), g.as_str(), "{text}");
            assert_eq!(g.to_string(), g.as_str());
        }
    }

    #[test]
    fn interarrival_jitter_follows_rfc_3550() {
        // Constant transit: no jitter.
        let mut j = InterarrivalJitter::default();
        for i in 0..100u32 {
            j.on_arrival(i * 20, u64::from(i * 20) + 50);
        }
        assert_eq!(j.jitter_ms(), 0.0);
        assert_eq!(j.samples(), 99);
        // Transit alternating 50/60 ms: |D| = 10 every time, so J converges to 10.
        let mut j = InterarrivalJitter::default();
        for i in 0..400u32 {
            let transit = if i % 2 == 0 { 50 } else { 60 };
            j.on_arrival(i * 20, u64::from(i * 20 + transit));
        }
        assert!((j.jitter_ms() - 10.0).abs() < 0.01, "{}", j.jitter_ms());
        // One step of 16 ms from zero moves J by exactly 1 ms (gain 1/16).
        let mut j = InterarrivalJitter::default();
        j.on_arrival(0, 100);
        j.on_arrival(20, 136);
        assert!((j.jitter_ms() - 1.0).abs() < 1e-9);
        // The sender clock wraps: transit stays constant across the wrap.
        let mut j = InterarrivalJitter::default();
        for i in 0..10u32 {
            let sent = (u32::MAX - 50).wrapping_add(i * 20);
            j.on_arrival(sent, 1_000 + u64::from(i) * 20);
        }
        assert_eq!(j.jitter_ms(), 0.0);
        // A reordered arrival uses arrival order: transit 50, 70, 50 gives |D| 20 then 20.
        let mut j = InterarrivalJitter::default();
        j.on_arrival(40, 90);
        j.on_arrival(20, 90);
        j.on_arrival(60, 110);
        let expected = 20.0 / 16.0 + (20.0 - 20.0 / 16.0) / 16.0;
        assert!((j.jitter_ms() - expected).abs() < 1e-9);
    }

    #[test]
    fn packet_number_progress_unwraps_and_ignores_resets() {
        let mut s = SeqProgress::default();
        assert_eq!(s.update(None), 0);
        assert_eq!(s.update(Some(65_500)), 0);
        // Across the wrap: 65_500 -> 64 spans 100 numbers.
        assert_eq!(s.update(Some(64)), 100);
        // An older number (reordered) is not progress.
        assert_eq!(s.update(Some(10)), 100);
        // Half the space or more is a reset, not progress.
        assert_eq!(s.update(Some(40_000)), 100);
        assert_eq!(s.update(Some(74)), 110);
    }

    #[test]
    fn counter_windows_cover_ten_seconds() {
        let mut w = CounterWindow::default();
        for t in 0..=80u64 {
            // 4 per sample of 250 ms, 1 of them lost.
            w.push(t * 250, t * 3, t);
        }
        // 20 s pushed; the window spans the last 10 s (40 samples).
        assert_eq!(w.delta(), (120, 40));
        assert!((fraction(40, 160) - 0.25).abs() < 1e-6);
        assert_eq!(fraction(10, MIN_LOSS_PACKETS - 1), 0.0, "too few packets");
    }

    /// ADR-8889: one lost packet among the fewest packets that count is under the `Good` band,
    /// and among one packet fewer it would not be (the minimum is the smallest such count).
    #[test]
    fn one_loss_never_reads_past_the_good_band() {
        let band = GOOD_LIMITS.loss * RECOVER_MARGIN;
        assert!(fraction(1, MIN_LOSS_PACKETS) < band);
        assert!(1.0 / (MIN_LOSS_PACKETS - 1) as f32 >= band);
    }

    /// Drives `regrade` from hand-set signals.
    fn tracker_with(signals: PeerQuality, grade: LinkGrade) -> QualityTracker {
        QualityTracker {
            quality: PeerQuality { grade, ..signals },
            ..QualityTracker::default()
        }
    }

    #[test]
    fn a_worse_grade_shows_after_the_degrade_hold() {
        let mut t = tracker_with(q(0.0, 0.03, 0.0), LinkGrade::Good);
        assert_eq!(t.regrade(0), None);
        assert_eq!(t.regrade(DEGRADE_HOLD_MS - 1), None);
        assert_eq!(
            t.regrade(DEGRADE_HOLD_MS),
            Some(GradeChange {
                from: LinkGrade::Good,
                to: LinkGrade::Fair
            })
        );
        // A spike shorter than the hold never shows: dropping under the band cancels it.
        let h = DEGRADE_HOLD_MS;
        let mut t = tracker_with(q(0.0, 0.03, 0.0), LinkGrade::Good);
        assert_eq!(t.regrade(0), None);
        t.quality.loss_out = 0.0;
        assert_eq!(t.regrade(h / 2), None);
        t.quality.loss_out = 0.03;
        assert_eq!(t.regrade(h / 2 + 10), None);
        assert_eq!(t.regrade(h + 10), None, "the hold restarted at h/2 + 10");
        assert!(t.regrade(h / 2 + 10 + h).is_some());
        // Wobbling on the limit inside the band (1.5-2 %) keeps the degrade's timer.
        let mut t = tracker_with(q(0.0, 0.021, 0.0), LinkGrade::Good);
        assert_eq!(t.regrade(0), None);
        t.quality.loss_out = 0.017;
        assert_eq!(t.regrade(DEGRADE_HOLD_MS / 2), None);
        assert_eq!(t.regrade(DEGRADE_HOLD_MS).map(|c| c.to), Some(LinkGrade::Fair));
        // A degrade shows the strict grade at the end of the hold: a spike to Poor that falls back
        // to Fair shows Fair; one that stays Poor shows Poor.
        let mut t = tracker_with(q(0.0, 0.08, 0.0), LinkGrade::Good);
        assert_eq!(t.regrade(0), None);
        t.quality.loss_out = 0.03;
        assert_eq!(t.regrade(DEGRADE_HOLD_MS).map(|c| c.to), Some(LinkGrade::Fair));
        let mut t = tracker_with(q(0.0, 0.03, 0.0), LinkGrade::Good);
        assert_eq!(t.regrade(0), None);
        t.quality.loss_out = 0.08;
        assert_eq!(t.regrade(DEGRADE_HOLD_MS).map(|c| c.to), Some(LinkGrade::Poor));
    }

    #[test]
    fn a_better_grade_needs_the_margin_and_the_recover_hold() {
        // Loss 1.8 %: under the Good limit but over 75 % of it, so Fair stays.
        let mut t = tracker_with(q(0.0, 0.018, 0.0), LinkGrade::Fair);
        for ms in (0..10_000).step_by(250) {
            assert_eq!(t.regrade(ms), None);
        }
        // 1 %: Good after two seconds.
        t.quality.loss_out = 0.01;
        assert_eq!(t.regrade(10_000), None);
        assert_eq!(t.regrade(10_000 + RECOVER_HOLD_MS - 1), None);
        assert_eq!(
            t.regrade(10_000 + RECOVER_HOLD_MS),
            Some(GradeChange {
                from: LinkGrade::Fair,
                to: LinkGrade::Good
            })
        );
        // Poor to Fair when only Fair's margin is met.
        let mut t = tracker_with(q(200.0, 0.0, 0.0), LinkGrade::Poor);
        assert_eq!(t.regrade(0), None);
        assert_eq!(t.regrade(RECOVER_HOLD_MS).map(|c| c.to), Some(LinkGrade::Fair));
    }

    #[test]
    fn interruption_shows_at_once_and_restores_the_grade_before_it() {
        let mut t = tracker_with(q(0.0, 0.03, 0.0), LinkGrade::Fair);
        assert_eq!(
            t.set_interrupted(true, 5),
            Some(GradeChange {
                from: LinkGrade::Fair,
                to: LinkGrade::Interrupted
            })
        );
        assert_eq!(t.set_interrupted(true, 6), None, "once per outage");
        assert_eq!(
            t.set_interrupted(false, 3_000),
            Some(GradeChange {
                from: LinkGrade::Interrupted,
                to: LinkGrade::Fair
            })
        );
        assert_eq!(t.quality().grade, LinkGrade::Fair);
        assert_eq!(t.settle_until, Some(3_000 + RESTORE_SETTLE_MS));
    }

    /// ADR-10450: the Wilson bound at z = 2, and a few late samples publishing nothing.
    #[test]
    fn wilson_lower_bound_hides_a_few_late_samples() {
        assert_eq!(wilson_lower(0, 100), 0.0);
        assert_eq!(wilson_lower(5, 0), 0.0);
        // All successes: (1) / (1 + 4/n) = n / (n + 4).
        let all = wilson_lower(100, 100);
        assert!((all - 100.0 / 104.0).abs() < 1e-5, "{all}");
        // One loss among the loss-window minimum stays under the Good loss band, and so does
        // its lower bound: the delivery gate is at least that strict.
        assert!(wilson_lower(1, MIN_LOSS_PACKETS) < GOOD_LIMITS.loss * RECOVER_MARGIN);
        // The report keeps the raw ratio. The grade hides two losses in 86 packets (the
        // good-wifi shape that reads about 2.3 %) and three losses at the floor. A 15 % loss
        // and a steady 3 % over a full window grade on the raw ratio.
        assert!((fraction(2, 86) - 2.0 / 86.0).abs() < 1e-6);
        assert_eq!(graded_fraction(2, 86), 0.0);
        assert_eq!(graded_fraction(3, MIN_LOSS_PACKETS), 0.0);
        let heavy = graded_fraction(30, 200);
        assert!((heavy - 0.15).abs() < 1e-5, "{heavy}");
        let steady = graded_fraction(19, 625);
        assert!((steady - 19.0 / 625.0).abs() < 1e-5, "{steady}");
        // The echoed 2.25 % from a short peer window does not grade. 15 % and 1 % do.
        assert_eq!(graded_loss_in(0.0225), 0.0);
        assert!((graded_loss_in(0.15) - 0.15).abs() < 1e-6);
        assert!((graded_loss_in(0.01) - 0.01).abs() < 1e-6);
        // One late sample in a full window does not clear 75 % of the 20 % late limit.
        assert_eq!(gated_fraction(1, 40, GOOD_LIMITS.late_ratio), 0.0);
        // A short window never publishes, however bad it looks.
        assert_eq!(
            gated_fraction(15, MIN_DELIVERY_SAMPLES - 1, GOOD_LIMITS.late_ratio),
            0.0
        );
        // Half of 32 samples late: the lower bound clears, and the published ratio is the raw one.
        let half = gated_fraction(16, 32, GOOD_LIMITS.late_ratio);
        assert!((half - 0.5).abs() < 1e-5, "{half}");
    }

    /// ADR-10450: a steady wide round-trip distribution grades; a clean one, and one outlier, do not.
    #[test]
    fn delivery_evidence_needs_a_sustained_spread() {
        let clean: Vec<f32> = (0..64).map(|i| 12.0 + (i % 5) as f32).collect();
        let (late, mad) = late_and_mad(&clean);
        assert_eq!(late, 0.0, "clean late {late}");
        assert!(mad < GOOD_LIMITS.rtt_mad_ms, "clean mad {mad}");
        let mut one = vec![12.0_f32; 40];
        one[0] = 80.0;
        let (late, mad) = late_and_mad(&one);
        assert_eq!(late, 0.0, "one late ack publishes nothing");
        assert!(mad < GOOD_LIMITS.rtt_mad_ms, "one outlier mad {mad}");
        // Alternating 20 and 60 ms: half the samples sit 40 ms over the minimum, deviation 20 ms.
        let wide: Vec<f32> = (0..32).map(|i| if i % 2 == 0 { 20.0 } else { 60.0 }).collect();
        let (late, mad) = late_and_mad(&wide);
        assert!(late > GOOD_LIMITS.late_ratio, "wide late {late}");
        assert!(mad > FAIR_LIMITS.rtt_mad_ms, "wide mad {mad}");
        assert_eq!(q(0.0, 0.0, 0.0).instant_grade(), LinkGrade::Good);
        // The late ratio alone, with the deviation still inside `Fair`, is `Fair`.
        let mut wide_q = q(40.0, 0.0, 0.0);
        wide_q.late_ratio = late;
        wide_q.rtt_mad_ms = 8.0;
        assert_eq!(wide_q.instant_grade(), LinkGrade::Fair);
        wide_q.late_ratio = 0.7;
        assert_eq!(wide_q.instant_grade(), LinkGrade::Poor);
        wide_q.late_ratio = 0.0;
        wide_q.rtt_mad_ms = mad;
        assert_eq!(wide_q.instant_grade(), LinkGrade::Poor);
        // Gaps of a regular stamp, plus one double interval, stay under the bound.
        let mut gaps = vec![250_u64; 40];
        gaps[3] = 500;
        assert_eq!(gap_ratio_of(&gaps), 0.0);
        // A third of the gaps run long: that publishes.
        let bursty: Vec<u64> = (0..48).map(|i| if i % 3 == 0 { 400 } else { 250 }).collect();
        let gaps = gap_ratio_of(&bursty);
        assert!(gaps > GOOD_LIMITS.gap_ratio, "{gaps}");
    }

    /// ADR-10450: the arrival core is the width of the dense half, not the mean. A steady
    /// stream, a same-flush pair beside it, and one silence hole stay under `Good`. A spread
    /// with no dense half does not stay under `Fair`.
    #[test]
    fn arrival_spread_needs_a_sustained_jitter() {
        let steady = vec![16_u64; 64];
        let core = arrival_core(&steady);
        assert!(core < GOOD_LIMITS.arrival_core_ms, "steady {core}");
        let mild: Vec<u64> = (0..64).map(|i| if i % 2 == 0 { 14 } else { 18 }).collect();
        let core = arrival_core(&mild);
        assert!(core < GOOD_LIMITS.arrival_core_ms, "mild {core}");
        // Two tight modes: the half sits on one of them. That is the clean send pattern.
        let pairs: Vec<u64> = (0..64).map(|i| if i % 2 == 0 { 2 } else { 14 }).collect();
        let core = arrival_core(&pairs);
        assert!(core < GOOD_LIMITS.arrival_core_ms, "pairs {core}");
        let mut hole = vec![16_u64; 64];
        hole[3] = 400;
        let core = arrival_core(&hole);
        assert!(core < GOOD_LIMITS.arrival_core_ms, "hole {core}");
        assert_eq!(arrival_core(&vec![16_u64; ARRIVAL_CORE_SAMPLES - 1]), 0.0);
        // No dense half: 64 distinct gaps. The shortest half is 31 ms, past `Fair`.
        let wide: Vec<u64> = (0..64).collect();
        let core = arrival_core(&wide);
        assert!(core >= FAIR_LIMITS.arrival_core_ms, "wide {core}");
        let mut signals = q(40.0, 0.0, 0.0);
        signals.arrival_core_ms = 12.0;
        assert_eq!(signals.instant_grade(), LinkGrade::Fair);
        signals.arrival_core_ms = 24.0;
        assert_eq!(signals.instant_grade(), LinkGrade::Poor);
    }

    #[test]
    fn a_confident_late_ratio_shows_after_the_degrade_hold() {
        let mut signals = q(40.0, 0.0, 0.0);
        signals.late_ratio = 0.40;
        let mut t = tracker_with(signals, LinkGrade::Good);
        assert_eq!(t.regrade(0), None);
        assert_eq!(t.regrade(DEGRADE_HOLD_MS - 1), None);
        assert_eq!(t.regrade(DEGRADE_HOLD_MS).map(|c| c.to), Some(LinkGrade::Fair));
        // Dropping back under the band cancels the hold.
        let mut t = tracker_with(signals, LinkGrade::Good);
        assert_eq!(t.regrade(0), None);
        t.quality.late_ratio = 0.0;
        assert_eq!(t.regrade(DEGRADE_HOLD_MS), None);
        assert_eq!(t.quality().grade, LinkGrade::Good);
    }

    /// A steady 600 ms round trip is distance, not an impaired link. Spec 120 § 1.1 promises
    /// play through 650 ms RTT. Spread, loss and missing inputs are all zero here.
    #[test]
    fn a_steady_six_hundred_ms_round_trip_stays_good() {
        let mut signals = q(600.0, 0.0, 0.0);
        signals.rtt_ms = 600.0;
        signals.rtt_p50_ms = 600.0;
        assert_eq!(
            signals.instant_grade(),
            LinkGrade::Good,
            "p95 alone graded a steady 600 ms path {signals:?}"
        );
    }

    /// The per-peer round-trip buffer drops the oldest sample at [`MAX_RTT_SAMPLES`], inside
    /// one 10 s window. Eight batches of 256 samples are 2,048 observations; only the newest
    /// 1,024 may remain, so the early 80 ms samples must be gone.
    #[test]
    fn rtt_samples_are_capped_per_peer() {
        use crate::connection::{Connection, LinkConfig};

        let mut conn = Connection::new(LinkConfig::default());
        let mut tracker = QualityTracker::default();
        let mut now = 0u64;
        for batch in 0..8 {
            let sample = if batch < 4 { 80.0 } else { 12.0 };
            for _ in 0..256 {
                conn.testing_push_rtt(sample);
            }
            tracker.sample(now, &mut conn, None, None);
            now += QUALITY_SAMPLE_MS;
        }
        let p95 = tracker.quality().rtt_p95_ms;
        assert!(
            (p95 - 12.0).abs() < 0.01,
            "round-trip buffer kept samples past {MAX_RTT_SAMPLES}: p95 {p95}"
        );
    }

    /// A spike past the Good arrival-core bar starts the degrade hold. Falling back under the
    /// bar, but not under 75 % of it, must cancel that hold: the shown grade stays `Good`
    /// because `instant_grade` is `Good` (before ADR-10518 the hold kept running and the shown
    /// grade became `Fair`).
    #[test]
    fn an_in_band_arrival_core_does_not_latch_fair() {
        let mut signals = q(20.0, 0.0, 0.0);
        signals.arrival_core_ms = 13.0;
        let mut t = tracker_with(signals, LinkGrade::Good);
        assert_eq!(t.regrade(0), None, "the spike only starts the hold");
        t.quality.arrival_core_ms = 10.0;
        assert_eq!(
            t.quality.instant_grade(),
            LinkGrade::Good,
            "10 ms is under the 12 ms bar"
        );
        assert_eq!(
            t.regrade(DEGRADE_HOLD_MS),
            None,
            "core back inside Good must not show Fair: {:?}",
            t.quality()
        );
        assert_eq!(t.quality().grade, LinkGrade::Good);
    }

    /// ADR-10518: the RTT bars read the tail over the median. A steady path inside spec 120
    /// § 1.1's 650 ms is `Good`; the envelope's edge is `Fair`; a tail of 150 ms over a short
    /// median is `Fair` as before.
    #[test]
    fn the_rtt_bars_read_the_tail_over_a_steady_median() {
        let steady = |ms: f32| PeerQuality {
            rtt_p50_ms: ms,
            rtt_p95_ms: ms + 1.0,
            ..PeerQuality::default()
        };
        assert_eq!(steady(600.0).instant_grade(), LinkGrade::Good);
        assert_eq!(
            steady(649.0).instant_grade(),
            LinkGrade::Fair,
            "{}",
            steady(649.0).rtt_excess_ms()
        );
        assert_eq!(steady(648.0).instant_grade(), LinkGrade::Good);
        assert_eq!(steady(800.0).instant_grade(), LinkGrade::Poor);
        let tail = PeerQuality {
            rtt_p50_ms: 40.0,
            rtt_p95_ms: 190.0,
            ..PeerQuality::default()
        };
        assert_eq!(tail.rtt_excess_ms(), 150.0);
        assert_eq!(tail.instant_grade(), LinkGrade::Fair);
    }

    /// ADR-10518: the two directions' losses add up. Two and four losses in about 90 packets
    /// each way (the 5 % shape at 3 s) are past a clean link's 0.5 % together; two losses in
    /// 170 packets (good-wifi at its worst early) are not.
    #[test]
    fn pooled_loss_evidence_needs_both_directions_to_add_up() {
        assert!(pooled_loss_confident(6, 173));
        assert!(pooled_loss_confident(3, 170));
        assert!(!pooled_loss_confident(2, 170));
        assert!(
            !pooled_loss_confident(2, 40),
            "fewer than three losses never count"
        );
        // A full window of a clean link: 0.3 % over 600 packets is not evidence.
        assert!(!pooled_loss_confident(2, 600));
        assert!(!pooled_loss_confident(4, 600));
    }

    /// ADR-10518: the transit deviation stands for the round-trip deviation and the arrival
    /// core once the window has enough transit samples, so a host's poll wait or a sender's
    /// schedule does not grade; without transit samples they still do.
    #[test]
    fn transit_deviation_replaces_the_host_bound_spreads() {
        let mut signals = q(20.0, 0.0, 0.0);
        signals.rtt_mad_ms = 7.0;
        signals.arrival_core_ms = 17.0;
        assert_eq!(
            signals.instant_grade(),
            LinkGrade::Fair,
            "no transit samples: the old spreads grade"
        );
        signals.transit_samples = MIN_DELIVERY_SAMPLES as u32;
        signals.transit_mad_ms = 2.0;
        assert_eq!(signals.instant_grade(), LinkGrade::Good);
        signals.transit_mad_ms = GOOD_LIMITS.transit_mad_ms;
        assert_eq!(signals.instant_grade(), LinkGrade::Fair);
        signals.transit_mad_ms = FAIR_LIMITS.transit_mad_ms;
        assert_eq!(signals.instant_grade(), LinkGrade::Poor);
    }

    /// ADR-10518: a client that was idle in the window grades no missing inputs; the reported
    /// fraction stays what the server counted.
    #[test]
    fn an_idle_client_grades_no_missing_inputs() {
        use crate::connection::{Connection, LinkConfig};

        let mut conn = Connection::new(LinkConfig::default());
        let mut t = QualityTracker::default();
        let totals = |tick: u64, missing: u64| InputTotals {
            server_tick: tick,
            missing,
            graded_missing: missing,
            ..InputTotals::default()
        };
        t.sample(0, &mut conn, Some(totals(0, 0)), None);
        t.note_input_idle(100);
        t.sample(QUALITY_SAMPLE_MS, &mut conn, Some(totals(60, 20)), None);
        assert!(t.quality().inputs_missing > 0.3, "{:?}", t.quality());
        assert_eq!(t.graded_missing, Some(0.0));
        // Ten seconds after the last idle note, the server's count grades again.
        let later = 100 + QUALITY_WINDOW_MS;
        t.sample(later, &mut conn, Some(totals(400, 40)), None);
        assert!(
            t.graded_missing.is_some_and(|m| m > 0.0),
            "{:?}",
            t.graded_missing
        );
    }

    /// ADR-10518: the poll wait comes out of the transit deviation. A host that reads its
    /// socket every 33 ms sees each packet up to 33 ms late; that grid alone reads under 3 ms (sampling noise of the variance). A
    /// 0-30 ms path jitter read every 1 ms keeps its deviation, and so does one read every
    /// 33 ms.
    #[test]
    fn the_poll_grid_comes_out_of_the_transit_deviation() {
        let mut rng = 0x2545_f491_4f6c_dd1d_u64;
        let mut uniform = |span: f64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng >> 11) as f64 / (1u64 << 53) as f64 * span
        };
        let grid: Vec<(f64, f64)> = (0..400).map(|_| (uniform(33.0), 33.0)).collect();
        let core = poll_corrected_mad(grid.iter().copied());
        assert!(core < 3.0, "a 30 Hz poll grid read {core}");
        let fine: Vec<(f64, f64)> = (0..400).map(|_| (uniform(30.0) + uniform(1.0), 1.0)).collect();
        let core = poll_corrected_mad(fine.iter().copied());
        assert!(
            (6.5..8.5).contains(&core),
            "path jitter at a 1 ms poll read {core}"
        );
        let both: Vec<(f64, f64)> = (0..400).map(|_| (uniform(30.0) + uniform(33.0), 33.0)).collect();
        let core = poll_corrected_mad(both.iter().copied());
        assert!(
            core > GOOD_LIMITS.transit_mad_ms,
            "path jitter at a 30 Hz poll read {core}"
        );
        // A poll synchronized with the sender: every packet waits the whole 12-20 ms poll.
        let synced: Vec<(f64, f64)> = (0..400)
            .map(|_| {
                let p = 12.0 + uniform(8.0).floor();
                (p, p)
            })
            .collect();
        assert_eq!(poll_corrected_mad(synced.iter().copied()), 0.0);
        assert_eq!(
            poll_corrected_mad(fine[..15].iter().copied()),
            0.0,
            "below the sample floor"
        );
    }

    /// Clock-stamp gaps have to share the round-trip cap. A peer can put a stamp on every
    /// datagram; the 10 s window alone then holds as many gaps as that peer can send.
    #[test]
    fn stamp_gaps_are_capped_per_peer() {
        let mut tracker = QualityTracker::default();
        for i in 0..5_000u64 {
            tracker.on_stamp(i as u32, i / 4);
        }
        assert!(
            tracker.gaps.len() <= MAX_RTT_SAMPLES,
            "stamp gaps held {} samples in one window; cap is {MAX_RTT_SAMPLES}",
            tracker.gaps.len()
        );
    }
}
