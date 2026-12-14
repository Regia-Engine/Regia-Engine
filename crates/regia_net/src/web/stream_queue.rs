// SPDX-License-Identifier: MPL-2.0
//! The send policy of a reliable, ordered stream transport (WSS): bounded, coalescing, and paced
//! by the WebSocket's `bufferedAmount`.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::WebNetError;

/// What a queued body is, which decides how the queue may treat it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WebSendClass {
    /// Ordered reliable control (session, chat, reliable messages): never dropped, never
    /// reordered; overflowing its backlog closes the session.
    Control,
    /// A state snapshot: only the newest unsent one matters, so a new one replaces it.
    Snapshot,
    /// Unreliable game events: bounded; a new event is refused when the queue is full.
    Event,
}

/// The outcome of [`StreamSendQueue::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamAdmit {
    /// Queued behind earlier bodies.
    Queued,
    /// Replaced an unsent snapshot, which will never be sealed.
    Coalesced,
}

/// Bounds of a [`StreamSendQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamQueueLimits {
    /// The WebSocket `bufferedAmount` the queue keeps the socket under, in bytes, counting the
    /// record overhead of each released body.
    pub max_buffered_amount: usize,
    /// Control bytes waiting at most; more is [`WebNetError::ControlBacklog`].
    pub max_control_bytes: usize,
    /// Events waiting at most.
    pub max_events: usize,
    /// Event bytes waiting at most.
    pub max_event_bytes: usize,
    /// Bytes sealing adds to each body (header, counter, inner kind, tag).
    pub record_overhead: usize,
}

impl Default for StreamQueueLimits {
    /// 64 KiB in the socket, 64 KiB of control, 64 events / 32 KiB, sealed-record overhead.
    fn default() -> Self {
        Self {
            max_buffered_amount: 64 * 1024,
            max_control_bytes: 64 * 1024,
            max_events: 64,
            max_event_bytes: 32 * 1024,
            record_overhead: crate::crypto::SEALED_RESERVED_HEADER_BYTES,
        }
    }
}

/// Counters of a [`StreamSendQueue`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamQueueStats {
    /// Control bodies admitted.
    pub control_admitted: u64,
    /// Control bodies refused (backlog over its cap).
    pub control_refused: u64,
    /// Snapshots admitted.
    pub snapshots_admitted: u64,
    /// Unsent snapshots replaced by a newer one (never sealed).
    pub snapshots_coalesced: u64,
    /// Events admitted.
    pub events_admitted: u64,
    /// Events refused (queue full).
    pub events_refused: u64,
    /// Bodies released for sealing.
    pub released: u64,
    /// Bytes released, overhead included.
    pub released_bytes: u64,
    /// Times the head body waited for `bufferedAmount` room (head-of-line).
    pub paced: u64,
    /// Most bytes queued at once.
    pub peak_queued_bytes: usize,
}

/// The WSS send policy (spec 141 § 7). Bodies are queued **before sealing**; [`Self::release`]
/// hands out the next body only when the socket's `bufferedAmount` plus that record stays under
/// the cap, so the caller seals (and spends a record counter on) exactly the bytes that go into
/// the socket. Order: control first (in order), then the newest snapshot, then events.
#[derive(Debug)]
pub struct StreamSendQueue {
    limits: StreamQueueLimits,
    control: VecDeque<Vec<u8>>,
    control_bytes: usize,
    snapshot: Option<Vec<u8>>,
    events: VecDeque<Vec<u8>>,
    event_bytes: usize,
    last_was_snapshot: bool,
    stats: StreamQueueStats,
}

impl StreamSendQueue {
    /// An empty queue.
    pub fn new(limits: StreamQueueLimits) -> Self {
        Self {
            limits,
            control: VecDeque::new(),
            control_bytes: 0,
            snapshot: None,
            events: VecDeque::new(),
            event_bytes: 0,
            last_was_snapshot: false,
            stats: StreamQueueStats::default(),
        }
    }

    /// Always true: a stream transport has no unreliable lane. Session policy reads this to lower
    /// the snapshot rate and report degraded latency.
    pub fn reliable_only(&self) -> bool {
        true
    }

    /// The snapshot interval for this transport: twice `base_ticks` (half the rate), so a
    /// head-of-line stall delays fewer stale snapshots.
    pub fn snapshot_interval_ticks(&self, base_ticks: u32) -> u32 {
        base_ticks.saturating_mul(2).max(1)
    }

    /// Queues `body` as `class`.
    pub fn push(&mut self, class: WebSendClass, body: Vec<u8>) -> Result<StreamAdmit, WebNetError> {
        let record = body.len() + self.limits.record_overhead;
        if record > self.limits.max_buffered_amount {
            if class == WebSendClass::Control {
                self.stats.control_refused += 1;
            }
            return Err(WebNetError::Oversize {
                len: record,
                budget: self.limits.max_buffered_amount,
            });
        }
        let admit = match class {
            WebSendClass::Control => {
                if self.control_bytes + body.len() > self.limits.max_control_bytes {
                    self.stats.control_refused += 1;
                    return Err(WebNetError::ControlBacklog);
                }
                self.control_bytes += body.len();
                self.control.push_back(body);
                self.stats.control_admitted += 1;
                StreamAdmit::Queued
            }
            WebSendClass::Snapshot => {
                self.stats.snapshots_admitted += 1;
                if self.snapshot.replace(body).is_some() {
                    self.stats.snapshots_coalesced += 1;
                    StreamAdmit::Coalesced
                } else {
                    StreamAdmit::Queued
                }
            }
            WebSendClass::Event => {
                if self.events.len() >= self.limits.max_events
                    || self.event_bytes + body.len() > self.limits.max_event_bytes
                {
                    self.stats.events_refused += 1;
                    return Err(WebNetError::EventQueueFull);
                }
                self.event_bytes += body.len();
                self.events.push_back(body);
                self.stats.events_admitted += 1;
                StreamAdmit::Queued
            }
        };
        self.stats.peak_queued_bytes = self.stats.peak_queued_bytes.max(self.queued_bytes());
        Ok(admit)
    }

    /// The next body to seal and send, if the socket's current `buffered_amount` leaves room for
    /// it. `None` either because nothing waits or because the head waits for room; the head is
    /// never skipped, so control keeps its order. Control goes first; after a snapshot, a waiting
    /// event goes before the next snapshot, so a snapshot every tick cannot starve events.
    pub fn release(&mut self, buffered_amount: usize) -> Option<(WebSendClass, Vec<u8>)> {
        let event_turn = self.last_was_snapshot || self.snapshot.is_none();
        let (class, len) = if let Some(front) = self.control.front() {
            (WebSendClass::Control, front.len())
        } else if let (true, Some(front)) = (event_turn, self.events.front()) {
            (WebSendClass::Event, front.len())
        } else if let Some(snapshot) = &self.snapshot {
            (WebSendClass::Snapshot, snapshot.len())
        } else {
            return None;
        };
        let record = len + self.limits.record_overhead;
        if buffered_amount.saturating_add(record) > self.limits.max_buffered_amount {
            self.stats.paced += 1;
            return None;
        }
        let body = match class {
            WebSendClass::Control => {
                let body = self.control.pop_front()?;
                self.control_bytes -= body.len();
                body
            }
            WebSendClass::Snapshot => self.snapshot.take()?,
            WebSendClass::Event => {
                let body = self.events.pop_front()?;
                self.event_bytes -= body.len();
                body
            }
        };
        // Control does not take a turn: it always goes first.
        if class != WebSendClass::Control {
            self.last_was_snapshot = class == WebSendClass::Snapshot;
        }
        self.stats.released += 1;
        self.stats.released_bytes += record as u64;
        Some((class, body))
    }

    /// Bytes waiting (before overhead).
    pub fn queued_bytes(&self) -> usize {
        self.control_bytes + self.snapshot.as_ref().map_or(0, Vec::len) + self.event_bytes
    }

    /// Counters.
    pub fn stats(&self) -> StreamQueueStats {
        self.stats
    }

    /// The limits.
    pub fn limits(&self) -> StreamQueueLimits {
        self.limits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> StreamSendQueue {
        StreamSendQueue::new(StreamQueueLimits {
            max_buffered_amount: 1 << 16,
            max_control_bytes: 1 << 12,
            max_events: 8,
            max_event_bytes: 1 << 12,
            record_overhead: 34,
        })
    }

    #[test]
    fn a_snapshot_every_tick_does_not_starve_events() {
        let mut q = queue();
        q.push(WebSendClass::Event, vec![1]).expect("event");
        q.push(WebSendClass::Event, vec![2]).expect("event");
        let mut order = Vec::new();
        for tick in 0..4u8 {
            q.push(WebSendClass::Snapshot, vec![10 + tick]).expect("snapshot");
            q.push(WebSendClass::Control, vec![20 + tick]).expect("control");
            // One release per class slot the socket has room for this tick.
            for _ in 0..2 {
                if let Some((class, body)) = q.release(0) {
                    order.push((class, body[0]));
                }
            }
        }
        while let Some((class, body)) = q.release(0) {
            order.push((class, body[0]));
        }
        use WebSendClass::{Control, Event, Snapshot};
        assert_eq!(
            order,
            vec![
                (Control, 20),
                (Snapshot, 10),
                (Control, 21),
                (Event, 1),
                (Control, 22),
                // 11 was never released: 12 replaced it (coalesced).
                (Snapshot, 12),
                (Control, 23),
                (Event, 2),
                (Snapshot, 13),
            ],
            "control first and in order, then events and the newest snapshot take turns"
        );
        assert_eq!(q.queued_bytes(), 0);
    }
}
