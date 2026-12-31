// SPDX-License-Identifier: MPL-2.0
//! The input ticks a client hands to the game, each marked when the game had it before
//! (ADR-20133).
//!
//! After the tick estimate steps back, `NetClient` hands out ticks it already returned, for fresh
//! inputs (ADR-16146). The client remembers which ticks went out on the connection, so
//! [`DueTick::redelivered`] tells such a repeat from a tick the game sees for the first time.

use std::ops::Range;

/// Spans [`DeliveredTicks`] keeps apart. Ticks go out in order, so one span covers a connection
/// until the clock steps back below its first tick; each further such step adds one.
const MAX_SPANS: usize = 4;

/// An input tick due now ([`NetClient::due_ticks`](crate::NetClient::due_ticks)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DueTick {
    /// The server tick to sample and send an input for.
    pub tick: u64,
    /// The game had this tick from this connection already: the client's clock stepped back or
    /// re-anchored to or before it (option
    /// [`restamp_after_clock_step`](crate::ClientConfig::restamp_after_clock_step)). Send its input
    /// like any other, but skip what the game does once per tick. Always `false` with that option off.
    pub redelivered: bool,
}

/// The due ticks of one [`NetClient::due_ticks`](crate::NetClient::due_ticks) call, in order.
#[derive(Debug, Clone)]
pub struct DueTicks {
    ticks: Range<u64>,
    /// The ticks delivered before this call.
    before: DeliveredTicks,
}

impl DueTicks {
    pub(crate) fn new(ticks: Range<u64>, before: DeliveredTicks) -> Self {
        Self { ticks, before }
    }

    /// No tick is left.
    pub fn is_empty(&self) -> bool {
        self.ticks.is_empty()
    }
}

impl Iterator for DueTicks {
    type Item = DueTick;

    fn next(&mut self) -> Option<DueTick> {
        let tick = self.ticks.next()?;
        Some(DueTick {
            tick,
            redelivered: self.before.contains(tick),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.ticks.size_hint()
    }
}

/// The ticks handed out so far, as disjoint spans in ascending order. Fixed size: a server that
/// keeps moving the clock back cannot grow it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DeliveredTicks {
    /// Half-open `(start, end)` spans; the first `len` are in use.
    spans: [(u64, u64); MAX_SPANS],
    len: usize,
}

impl DeliveredTicks {
    fn spans(&self) -> &[(u64, u64)] {
        &self.spans[..self.len]
    }

    /// Whether `tick` was handed out.
    pub(crate) fn contains(&self, tick: u64) -> bool {
        self.spans().iter().any(|&(s, e)| (s..e).contains(&tick))
    }

    /// Records `ticks` as handed out and returns how many of them had been before.
    ///
    /// With every span in use the two highest join, gap included: a tick in that gap then reads
    /// as redelivered, so a game never applies a tick twice.
    pub(crate) fn insert(&mut self, ticks: &Range<u64>) -> u64 {
        if ticks.is_empty() {
            return 0;
        }
        let mut again = 0;
        let mut new = (ticks.start, ticks.end);
        // One more than fits, for the new span before the two highest join.
        let mut out = [(0, 0); MAX_SPANS + 1];
        let mut n = 0;
        for &(s, e) in self.spans() {
            again += e.min(ticks.end).saturating_sub(s.max(ticks.start));
            // Overlapping or adjacent spans become one with the new span.
            if s <= new.1 && new.0 <= e {
                new = (s.min(new.0), e.max(new.1));
            } else {
                out[n] = (s, e);
                n += 1;
            }
        }
        out[n] = new;
        n += 1;
        out[..n].sort_unstable();
        if n > MAX_SPANS {
            out[MAX_SPANS - 1].1 = out[MAX_SPANS].1;
            n = MAX_SPANS;
        }
        self.spans.copy_from_slice(&out[..MAX_SPANS]);
        self.len = n;
        again
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_back_marks_only_the_ticks_that_went_out() {
        let mut d = DeliveredTicks::default();
        assert_eq!(d.insert(&(100..110)), 0);
        assert_eq!(d.insert(&(110..112)), 0);
        assert_eq!(d.spans(), [(100, 112)]);
        // Back below the first tick: 95..100 never went out.
        let flags: Vec<_> = DueTicks::new(95..102, d).map(|t| t.redelivered).collect();
        assert_eq!(flags, [false, false, false, false, false, true, true]);
        assert_eq!(d.insert(&(95..102)), 2);
        assert_eq!(d.spans(), [(95, 112)]);
        assert_eq!(d.insert(&(102..113)), 10);
        assert!(d.contains(112) && !d.contains(113));
    }

    #[test]
    fn an_empty_range_records_nothing() {
        let mut d = DeliveredTicks::default();
        assert_eq!(d.insert(&(5..5)), 0);
        assert!(d.spans().is_empty() && DueTicks::new(5..5, d).is_empty());
    }

    /// Against a plain set, over steps back and forth: exact while the spans fit, and past them a
    /// delivered tick still never reads as fresh.
    #[test]
    fn a_delivered_tick_never_reads_as_fresh() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..200 {
            let mut d = DeliveredTicks::default();
            let mut set = std::collections::BTreeSet::new();
            let mut joined = false;
            for _ in 0..40 {
                let start = next(400);
                let ticks = start..start + next(12);
                let known = ticks.clone().filter(|t| set.contains(t)).count() as u64;
                let again = d.insert(&ticks);
                assert!(again >= known && (joined || again == known));
                set.extend(ticks);
                let spans = set.iter().filter(|t| !set.contains(&(**t + 1))).count();
                joined |= spans > MAX_SPANS;
                for t in 0..420 {
                    assert!(d.contains(t) || !set.contains(&t), "tick {t} was delivered");
                    assert!(joined || d.contains(t) == set.contains(&t), "tick {t}");
                }
            }
        }
    }
}
