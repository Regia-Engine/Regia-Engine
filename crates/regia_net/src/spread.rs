// SPDX-License-Identifier: MPL-2.0
//! Spreading a poll's unreliable datagrams across their lifetime (ADR-12283).
//!
//! A host that flushes once a tick sends every unreliable datagram of the tick back to back. At
//! a drop-tail bottleneck that another flow keeps nearly full, the first datagram of the burst
//! takes whatever room the queue had and the ones right behind it find none, so the trailing
//! datagrams are lost far more often than the first, and a tick whose first datagram does not
//! fit usually loses all of them. Random loss does not depend on a datagram's place in its
//! burst. The connection therefore keeps the outcomes of the first ordinary unreliable datagram
//! of each poll ([`BurstPlace::Lead`]) and of the ones behind it in the same poll
//! ([`BurstPlace::Trail`]). When the trailing datagrams lose clearly more (at least
//! [`SPREAD_ENTER_GAP`] more, and [`SPREAD_ENTER_Z`] standard errors of a pooled two-proportion
//! test, so that random loss over a short window does not pass by chance), it sends one such
//! datagram per poll and holds the rest for releases spaced evenly over what is left of their
//! lifetime. A host that polls again at
//! `Connection::spread_release_ms` then puts each one into the queue at a different moment, where
//! the room it finds no longer depends on the datagram before it (the pacing argument of RFC 9002
//! § 7.7: a burst sent without delay causes short-term congestion and losses).
//!
//! While spreading, every [`SPREAD_PROBE_EVERY`]-th burst still leaves back to back, so the
//! comparison stays current; spreading stops once the trailing datagrams lose less than
//! [`SPREAD_EXIT_GAP`] more than the leading ones. Spreading is off unless the endpoint says it
//! polls at `Connection::spread_release_ms` (`Connection::set_spread_unreliable`): one that polls
//! once a tick would let the held datagrams expire.

use std::collections::VecDeque;

/// Outcomes kept per place, newest last.
pub(crate) const SPREAD_WINDOW: usize = 256;
/// Outcomes each place needs before the comparison decides anything.
pub(crate) const SPREAD_MIN_SAMPLES: usize = 128;
/// Trailing loss minus leading loss (fractions) at which spreading starts.
pub(crate) const SPREAD_ENTER_GAP: f64 = 0.15;
/// The gap must also be this many standard errors of the pooled two-proportion test.
pub(crate) const SPREAD_ENTER_Z: f64 = 3.5;
/// Trailing loss minus leading loss (fractions) under which spreading stops.
pub(crate) const SPREAD_EXIT_GAP: f64 = 0.05;
/// While spreading, one burst in this many still leaves back to back, as a probe.
pub(crate) const SPREAD_PROBE_EVERY: u32 = 16;

/// Outcomes kept per packet-size class for the per-size repair loss observer (ADR-15593).
pub(crate) const SIZE_LOSS_WINDOW: usize = 64;
/// Minimum verdicts required in both size buckets before declaring loss size-blind.
pub(crate) const SIZE_LOSS_MIN_SAMPLES: usize = 16;
/// Maximum excess loss rate of large packets over small packets allowed for size-blind loss.
pub(crate) const SIZE_BLIND_MAX_GAP: f64 = 0.08;
/// Small-packet loss rate must stay below this threshold before sending a second half repair.
pub(crate) const SIZE_BLIND_MAX_SMALL_LOSS: f64 = 0.50;

/// Payload size class of a sent ack-eliciting packet for per-size loss tracking (ADR-15593).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PacketSizeClass {
    /// Control, keepalive, or tiny packets excluded from half-vs-full loss comparison.
    #[default]
    Ignore,
    /// Half-packet-scale payload (`> REDUNDANT_COPY_MAX_BYTES` and `<= budget / 2`).
    Small,
    /// Full-packet-scale payload (`> budget / 2`).
    Large,
}

/// Rolling per-size loss observer (ADR-15593): compares loss on half-size packets against
/// full-size packets on the same path so a spread poll sends a second half-size repair packet
/// only when loss is proven size-blind (not byte-queue biased).
#[derive(Debug, Default)]
pub(crate) struct RepairSizeLoss {
    small: Outcomes,
    large: Outcomes,
}

impl RepairSizeLoss {
    /// Records the delivery or loss verdict for a packet of `class`.
    pub(crate) fn note(&mut self, class: PacketSizeClass, lost: bool) {
        match class {
            PacketSizeClass::Small => self.small.push_bounded(lost, SIZE_LOSS_WINDOW),
            PacketSizeClass::Large => self.large.push_bounded(lost, SIZE_LOSS_WINDOW),
            PacketSizeClass::Ignore => {}
        }
    }

    /// True when both size classes have enough samples, small packets are actually getting
    /// through, and large packets are not losing significantly more than small packets.
    pub(crate) fn size_blind(&self) -> bool {
        if self.small.len() < SIZE_LOSS_MIN_SAMPLES || self.large.len() < SIZE_LOSS_MIN_SAMPLES {
            return false;
        }
        let small_loss = self.small.rate();
        let large_loss = self.large.rate();
        small_loss < SIZE_BLIND_MAX_SMALL_LOSS && (large_loss - small_loss) <= SIZE_BLIND_MAX_GAP
    }
}

/// Where a sent packet's ordinary unreliable data stood in its poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum BurstPlace {
    /// It carried no ordinary unreliable data.
    #[default]
    None,
    /// The first packet of its poll with ordinary unreliable data.
    Lead,
    /// A later packet of the same poll with ordinary unreliable data.
    Trail,
    /// The first packet of a poll that released held data.
    Spread,
}

/// A window of loss outcomes.
#[derive(Debug, Default)]
struct Outcomes {
    ring: VecDeque<bool>,
    lost: usize,
}

impl Outcomes {
    fn push(&mut self, lost: bool) {
        self.push_bounded(lost, SPREAD_WINDOW);
    }

    fn push_bounded(&mut self, lost: bool, window: usize) {
        if self.ring.len() >= window
            && let Some(old) = self.ring.pop_front()
        {
            self.lost -= usize::from(old);
        }
        self.ring.push_back(lost);
        self.lost += usize::from(lost);
    }

    fn len(&self) -> usize {
        self.ring.len()
    }

    fn rate(&self) -> f64 {
        if self.ring.is_empty() {
            0.0
        } else {
            self.lost as f64 / self.ring.len() as f64
        }
    }
}

/// The spreading state of one connection.
#[derive(Debug, Default)]
pub(crate) struct BurstSpread {
    /// The endpoint polls again at the connection's `spread_release_ms`.
    enabled: bool,
    lead: Outcomes,
    trail: Outcomes,
    /// The trailing datagrams of a burst lose clearly more than the leading one.
    active: bool,
    /// Bursts seen while active (the probe count).
    bursts: u32,
    /// When the held ordinary unreliable data may leave.
    release_ms: Option<u64>,
}

impl BurstSpread {
    /// Turns spreading on or off; off forgets any release.
    pub(crate) fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        if !on {
            self.release_ms = None;
        }
    }

    /// True when the endpoint polls at `spread_release_ms`.
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// True while the comparison says bursts lose their tail.
    pub(crate) fn active(&self) -> bool {
        self.active
    }

    /// Records the verdict on a packet that left at `place`.
    pub(crate) fn note(&mut self, place: BurstPlace, lost: bool) {
        match place {
            BurstPlace::Lead => self.lead.push(lost),
            BurstPlace::Trail => self.trail.push(lost),
            BurstPlace::None | BurstPlace::Spread => return,
        }
        if self.lead.len() < SPREAD_MIN_SAMPLES || self.trail.len() < SPREAD_MIN_SAMPLES {
            return;
        }
        let gap = self.trail.rate() - self.lead.rate();
        if !self.active && gap >= SPREAD_ENTER_GAP && self.z() >= SPREAD_ENTER_Z {
            self.active = true;
            self.bursts = 0;
        } else if self.active && gap < SPREAD_EXIT_GAP {
            self.active = false;
            self.release_ms = None;
        }
    }

    /// The gap between the trailing and the leading loss in standard errors of the pooled
    /// two-proportion test (0 when every outcome is the same).
    fn z(&self) -> f64 {
        let (nl, nt) = (self.lead.len() as f64, self.trail.len() as f64);
        let pooled = (self.lead.lost + self.trail.lost) as f64 / (nl + nt);
        let se = (pooled * (1.0 - pooled) * (1.0 / nl + 1.0 / nt)).sqrt();
        if se > 0.0 {
            (self.trail.rate() - self.lead.rate()) / se
        } else {
            0.0
        }
    }

    /// When the held data may leave, if any is held.
    pub(crate) fn release_ms(&self) -> Option<u64> {
        self.release_ms
    }

    /// True when held data may not leave at `now_ms` yet.
    pub(crate) fn holding(&self, now_ms: u64) -> bool {
        self.release_ms.is_some_and(|r| now_ms < r)
    }

    /// At the start of a poll: true when held data is due now (the release is then spent).
    pub(crate) fn take_release(&mut self, now_ms: u64) -> bool {
        match self.release_ms {
            Some(r) if now_ms >= r => {
                self.release_ms = None;
                true
            }
            _ => false,
        }
    }

    /// A packet with ordinary unreliable data was built at `now_ms` and `packets_left` more
    /// packets' worth waits behind it, which may stay queued for `life_ms` more. `fresh` is true
    /// for a new burst (not a release of held data). True when the rest waits for a release
    /// (set here); false when it leaves in this poll.
    pub(crate) fn hold_rest(&mut self, now_ms: u64, life_ms: u64, packets_left: usize, fresh: bool) -> bool {
        if !self.enabled || !self.active || packets_left == 0 {
            return false;
        }
        if fresh {
            self.bursts = self.bursts.wrapping_add(1);
            if self.bursts.is_multiple_of(SPREAD_PROBE_EVERY) {
                return false;
            }
        }
        let slots = u64::try_from(packets_left).unwrap_or(u64::MAX).saturating_add(1);
        let spacing = life_ms / slots;
        if spacing == 0 {
            return false;
        }
        self.release_ms = Some(now_ms.saturating_add(spacing));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(s: &mut BurstSpread, n: usize, lead_lost_every: usize, trail_lost_every: usize) {
        for i in 0..n {
            s.note(BurstPlace::Lead, lead_lost_every > 0 && i % lead_lost_every == 0);
            s.note(
                BurstPlace::Trail,
                trail_lost_every > 0 && i % trail_lost_every == 0,
            );
        }
    }

    #[test]
    fn random_loss_never_spreads() {
        // The same loss at both places (one in three): no burst-position signal.
        let mut s = BurstSpread::default();
        s.set_enabled(true);
        feed(&mut s, 200, 3, 3);
        assert!(!s.active());
        assert!(!s.hold_rest(0, 33, 1, true));
    }

    #[test]
    fn random_loss_over_short_windows_never_spreads() {
        // Independent loss at the same rate for both places: the windows differ by chance only.
        // The rates of the soak's random-loss paths (3 %, 15 %); at 30 % and more a chance
        // crossing is possible and costs only the trailing datagrams' delay (ADR-12283).
        for (seed, loss_per_mille) in [(1u64, 30u64), (2, 150), (3, 150), (4, 150), (5, 30)] {
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut draw = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x % 1000 < loss_per_mille
            };
            let mut s = BurstSpread::default();
            s.set_enabled(true);
            for _ in 0..20_000 {
                let (l, t) = (draw(), draw());
                s.note(BurstPlace::Lead, l);
                s.note(BurstPlace::Trail, t);
                assert!(!s.active(), "seed {seed}, {loss_per_mille} per mille");
            }
        }
    }

    #[test]
    fn a_lossier_tail_spreads_and_probes() {
        // Leading datagrams lose one in three, trailing ones three in five.
        let mut s = BurstSpread::default();
        s.set_enabled(true);
        for i in 0..SPREAD_WINDOW {
            s.note(BurstPlace::Lead, i % 3 == 0);
            s.note(BurstPlace::Trail, i % 5 < 3);
        }
        assert!(s.active());
        // Two parts: the second leaves half the lifetime later.
        assert!(s.hold_rest(100, 33, 1, true));
        assert_eq!(s.release_ms(), Some(116));
        assert!(s.holding(115));
        assert!(!s.take_release(115));
        assert!(s.take_release(116));
        assert!(!s.holding(116));
        // Three parts: thirds of what is left.
        assert!(s.hold_rest(200, 33, 2, true));
        assert_eq!(s.release_ms(), Some(211));
        assert!(s.take_release(211));
        assert!(s.hold_rest(211, 22, 1, false));
        assert_eq!(s.release_ms(), Some(222));
        // Every SPREAD_PROBE_EVERY-th fresh burst leaves whole; releases do not count (two fresh
        // bursts so far, so the 14th and the 30th of these are the 16th and the 32nd).
        let whole: Vec<u32> = (0..(2 * SPREAD_PROBE_EVERY))
            .filter(|&k| !s.hold_rest(300 + u64::from(k) * 33, 33, 1, true))
            .collect();
        assert_eq!(whole, vec![SPREAD_PROBE_EVERY - 3, 2 * SPREAD_PROBE_EVERY - 3]);
    }

    #[test]
    fn spreading_stops_when_the_tail_recovers() {
        let mut s = BurstSpread::default();
        s.set_enabled(true);
        for i in 0..SPREAD_WINDOW {
            s.note(BurstPlace::Lead, i % 3 == 0);
            s.note(BurstPlace::Trail, i % 5 < 3);
        }
        assert!(s.active());
        // The probes' tails now lose like the leads: the window turns over and spreading ends.
        for i in 0..SPREAD_WINDOW {
            s.note(BurstPlace::Lead, i % 3 == 0);
            s.note(BurstPlace::Trail, i % 3 == 0);
        }
        assert!(!s.active());
        assert_eq!(s.release_ms(), None);
        assert!(!s.hold_rest(0, 33, 1, true));
    }

    #[test]
    fn too_few_samples_or_disabled_never_holds() {
        let mut s = BurstSpread::default();
        for i in 0..SPREAD_WINDOW {
            s.note(BurstPlace::Lead, false);
            s.note(BurstPlace::Trail, i % 2 == 0);
        }
        // The signal is there, but the host does not poll at the release.
        assert!(s.active());
        assert!(!s.hold_rest(0, 33, 1, true));
        let mut few = BurstSpread::default();
        few.set_enabled(true);
        for _ in 0..(SPREAD_MIN_SAMPLES - 1) {
            few.note(BurstPlace::Lead, false);
            few.note(BurstPlace::Trail, true);
        }
        assert!(!few.active());
        // Spread and unplaced packets are no evidence either way.
        for _ in 0..SPREAD_WINDOW {
            few.note(BurstPlace::Spread, true);
            few.note(BurstPlace::None, true);
        }
        assert!(!few.active());
    }

    #[test]
    fn a_lifetime_too_short_to_split_sends_whole() {
        let mut s = BurstSpread::default();
        s.set_enabled(true);
        for i in 0..SPREAD_WINDOW {
            s.note(BurstPlace::Lead, false);
            s.note(BurstPlace::Trail, i % 2 == 0);
        }
        assert!(!s.hold_rest(0, 1, 1, true));
        assert!(!s.hold_rest(0, 33, 0, true));
    }

    #[test]
    fn kib_reliable_fragment_repair_size_loss_observer_distinguishes_size_blind_and_biased() {
        let mut obs = RepairSizeLoss::default();
        assert!(!obs.size_blind(), "unmeasured path is not size-blind");
        // Too few samples: stays false.
        for i in 0..(SIZE_LOSS_MIN_SAMPLES - 1) {
            obs.note(PacketSizeClass::Small, i.is_multiple_of(5));
            obs.note(PacketSizeClass::Large, i.is_multiple_of(5));
        }
        assert!(!obs.size_blind());
        // Reaching minimum samples at equal 20% loss turns size_blind on.
        obs.note(PacketSizeClass::Small, false);
        obs.note(PacketSizeClass::Large, false);
        assert!(obs.size_blind());

        // Transition to size-biased loss (60% large loss, 5% small loss) rolls it back off.
        for i in 0..SIZE_LOSS_WINDOW {
            obs.note(PacketSizeClass::Small, i.is_multiple_of(20));
            obs.note(PacketSizeClass::Large, i % 5 < 3);
        }
        assert!(!obs.size_blind());

        // Complete blackhole on small packets never enables a second repair packet.
        let mut blackhole = RepairSizeLoss::default();
        for _ in 0..SIZE_LOSS_MIN_SAMPLES {
            blackhole.note(PacketSizeClass::Small, true);
            blackhole.note(PacketSizeClass::Large, true);
        }
        assert!(!blackhole.size_blind());
    }
}
