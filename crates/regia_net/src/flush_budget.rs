// SPDX-License-Identifier: MPL-2.0
//! A server-wide cap on what one flush hands the socket (ADR-16964).
//!
//! A server that sends every client its update in the same tick writes the whole fan-out into the
//! kernel's send buffer back to back. When the fan-out is larger than the buffer, the tail is
//! refused or dropped, and the peers served last lose the most. [`FlushBudget`] cuts the fan-out
//! into windows: at most [`FlushBudget::bytes_per_window`] bytes leave per
//! [`FlushBudget::window_ms`], shared evenly between the peers, and what does not fit is carried
//! over to the next window. Nothing is dropped: a packet that has to wait is not built (or its
//! packet number is not spent), so its data stays in the connection's own queues.
//!
//! The order is fixed by the server's peer order and by who waited: the peers put off in one window
//! are served first in the next. No hash order takes part, so the same traffic gives the same
//! datagrams in the same order.
//!
//! The budget counts UDP payload bytes of connected traffic. Handshake answers and the simulated
//! link conditioner's late releases are outside it.

use serde::{Deserialize, Serialize};

use crate::session::PeerId;
use crate::socket::MAX_DATAGRAM_BYTES;

/// How much a server's peers together may send per window (`ServerConfig::flush_budget`). Off by
/// default: every flush then sends all that is due, as a server without this setting does.
///
/// What a window could not carry leaves in the next one. The host sends it by calling
/// [`NetServer::release_spread`](crate::NetServer::release_spread) at
/// [`NetServer::next_spread_release_ms`](crate::NetServer::next_spread_release_ms), as the
/// dedicated server host does between its ticks, or at its next flush. A host that only flushes
/// once per tick therefore sends one budget per tick, whatever [`Self::window_ms`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FlushBudget {
    /// Most UDP payload bytes all peers together send in one window; `0` (the default) sets no
    /// limit. A value below one datagram ([`MAX_DATAGRAM_BYTES`]) counts as one datagram, so a
    /// waiting packet always leaves in the end.
    pub bytes_per_window: usize,
    /// The window's length in milliseconds (default 5); `0` counts as 1. The next window starts
    /// at the first send after this one ended.
    pub window_ms: u64,
}

impl Default for FlushBudget {
    fn default() -> Self {
        Self {
            bytes_per_window: 0,
            window_ms: 5,
        }
    }
}

impl FlushBudget {
    /// The bytes one window may carry, or `None` with the budget off.
    pub fn limit(&self) -> Option<usize> {
        (self.bytes_per_window > 0).then(|| self.bytes_per_window.max(MAX_DATAGRAM_BYTES))
    }
}

/// The flush budget as `net.status` reports it for a server (`flush_budget`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushBudgetStatus {
    /// The bytes one window may carry ([`FlushBudget::limit`]).
    pub bytes_per_window: usize,
    /// The window's length, milliseconds.
    pub window_ms: u64,
    /// Bytes the current (or latest) window has carried.
    pub window_bytes: usize,
    /// The most any window carried.
    pub peak_window_bytes: usize,
    /// Peers put off to the next window now.
    pub waiting_peers: usize,
    /// Times a peer was put off to the next window, since the server started.
    pub deferrals: u64,
}

/// What the budget has spent in the current window, and who waits for the next one.
#[derive(Debug, Default)]
pub(crate) struct FlushMeter {
    window_start_ms: Option<u64>,
    spent: usize,
    peak: usize,
    waiting: Vec<PeerId>,
    deferrals: u64,
}

impl FlushMeter {
    /// Starts a new window when the current one has ended at `now_ms`.
    pub(crate) fn roll(&mut self, now_ms: u64, policy: &FlushBudget) {
        if self.window_end_ms(policy).is_none_or(|end| now_ms >= end) {
            self.window_start_ms = Some(now_ms);
            self.spent = 0;
        }
    }

    fn window_end_ms(&self, policy: &FlushBudget) -> Option<u64> {
        Some(self.window_start_ms?.saturating_add(policy.window_ms.max(1)))
    }

    /// Bytes the current window still carries.
    pub(crate) fn left(&self, limit: usize) -> usize {
        limit.saturating_sub(self.spent)
    }

    /// Charges `bytes` that left in the current window.
    pub(crate) fn charge(&mut self, bytes: usize) {
        self.spent = self.spent.saturating_add(bytes);
        self.peak = self.peak.max(self.spent);
    }

    /// The peers put off before, in the order they are to be served; the meter forgets them.
    pub(crate) fn take_waiting(&mut self) -> Vec<PeerId> {
        std::mem::take(&mut self.waiting)
    }

    /// The peers put off before, in the order they are to be served.
    pub(crate) fn waiting(&self) -> &[PeerId] {
        &self.waiting
    }

    /// Records the peers put off to the next window, in the order it serves them.
    pub(crate) fn put_off(&mut self, peers: Vec<PeerId>) {
        self.deferrals += peers.len() as u64;
        self.waiting = peers;
    }

    /// When the next window may send what waits; `None` when nobody waits.
    pub(crate) fn release_ms(&self, policy: &FlushBudget) -> Option<u64> {
        (!self.waiting.is_empty())
            .then(|| self.window_end_ms(policy))
            .flatten()
    }

    /// The meter as the status reports it under `policy`; `None` with the budget off.
    pub(crate) fn status(&self, policy: &FlushBudget) -> Option<FlushBudgetStatus> {
        Some(FlushBudgetStatus {
            bytes_per_window: policy.limit()?,
            window_ms: policy.window_ms.max(1),
            window_bytes: self.spent,
            peak_window_bytes: self.peak,
            waiting_peers: self.waiting.len(),
            deferrals: self.deferrals,
        })
    }
}

/// One peer's part of the current window while its connection is polled.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Allowance {
    /// Bytes this poll may still send.
    left: usize,
    /// Bytes this poll sent.
    pub(crate) sent: usize,
    /// A packet was refused because it did not fit.
    pub(crate) deferred: bool,
}

impl Allowance {
    pub(crate) fn new(bytes: usize) -> Self {
        Self {
            left: bytes,
            sent: 0,
            deferred: false,
        }
    }

    /// Whether `bytes` more fit.
    pub(crate) fn covers(&self, bytes: usize) -> bool {
        bytes <= self.left
    }

    /// Takes `bytes` that left out of the allowance.
    pub(crate) fn take(&mut self, bytes: usize) {
        self.left = self.left.saturating_sub(bytes);
        self.sent = self.sent.saturating_add(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_off_and_a_tiny_budget_still_carries_a_datagram() {
        assert_eq!(FlushBudget::default().limit(), None);
        assert_eq!(FlushMeter::default().status(&FlushBudget::default()), None);
        let tiny = FlushBudget {
            bytes_per_window: 1,
            window_ms: 0,
        };
        assert_eq!(tiny.limit(), Some(MAX_DATAGRAM_BYTES));
    }

    #[test]
    fn a_window_refills_only_once_it_has_ended() {
        let policy = FlushBudget {
            bytes_per_window: 10_000,
            window_ms: 5,
        };
        let mut meter = FlushMeter::default();
        meter.roll(100, &policy);
        meter.charge(9_000);
        assert_eq!(meter.left(10_000), 1_000);
        meter.roll(104, &policy);
        assert_eq!(meter.left(10_000), 1_000, "the window is still open");
        assert_eq!(meter.release_ms(&policy), None, "nobody waits");
        meter.put_off(vec![PeerId(3), PeerId(1)]);
        assert_eq!(meter.release_ms(&policy), Some(105));
        meter.roll(105, &policy);
        assert_eq!(meter.left(10_000), 10_000);
        assert_eq!(meter.take_waiting(), [PeerId(3), PeerId(1)]);
        assert_eq!(meter.release_ms(&policy), None);
        let status = meter.status(&policy).expect("the budget is on");
        assert_eq!((status.peak_window_bytes, status.deferrals), (9_000, 2));
    }

    #[test]
    fn the_policy_survives_a_serde_round_trip_and_fills_absent_fields() {
        let policy = FlushBudget {
            bytes_per_window: 256 * 1024,
            window_ms: 4,
        };
        let text = ron::to_string(&policy).expect("the policy serializes");
        assert_eq!(ron::from_str::<FlushBudget>(&text).expect("and parses"), policy);
        let partial: FlushBudget = ron::from_str("(bytes_per_window: 65536)").expect("one field is enough");
        assert_eq!(partial.window_ms, FlushBudget::default().window_ms);
    }
}
