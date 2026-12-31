// SPDX-License-Identifier: MPL-2.0
//! Per-level visibility for match start. The barrier only answers a question. It never starts
//! gameplay, pauses the network clock or holds up the snapshots a client needs to draw a frame.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::{NetPlayerId, PeerId};
use serde::Serialize;

/// Maximum wait after level activation unless the host selects another timeout.
pub const DEFAULT_PRESENTATION_TIMEOUT_MS: u64 = 20_000;

/// The first session protocol that can report an uncovered frame.
pub(crate) const PRESENTATION_PROTOCOL: u32 = 6;

/// Negotiated extension in a welcome or an endpoint handshake.
pub(crate) const MARKER: [u8; 4] = *b"PR01";

/// Consume only the allocated extension. The enclosing decoder rejects other trailing bytes.
pub(crate) fn read_marker(r: &mut crate::wire::WireReader<'_>) -> Result<bool, crate::wire::WireError> {
    if r.remaining() != MARKER.len() {
        return Ok(false);
    }
    if r.array::<4>()? != MARKER {
        return Err(crate::wire::WireError::Invalid("presentation extension"));
    }
    Ok(true)
}

/// A reliable endpoint control message is an invitation downstream and a report upstream.
pub(crate) const LANE_PRESENTATION: u8 = 8;
pub(crate) const CONTROL: crate::connection::Channel =
    crate::connection::Channel::Stream(crate::connection::StreamId::CONTROL);

pub(crate) fn packet(travel_id: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(5);
    bytes.push(LANE_PRESENTATION);
    bytes.extend_from_slice(&travel_id.to_le_bytes());
    bytes
}

// Both fixed-size request formats reserve enough padding for the marker at compile time.
pub(crate) fn advertise(mut datagram: Vec<u8>) -> Vec<u8> {
    let offset = datagram.len() - MARKER.len();
    datagram[offset..].copy_from_slice(&MARKER);
    datagram
}

/// The outcome of a match-start poll, with seats ordered by peer and local index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PresentationBarrier {
    /// All connected players can see this level, or there are no players to wait for.
    Ready,
    /// Leave the countdown unstarted and poll again while continuing to pump both endpoints.
    Waiting(Vec<NetPlayerId>),
    /// Start anyway. These seats missed the deadline, even if they have since reported.
    TimedOut(Vec<NetPlayerId>),
}

/// How the barrier opened for this travel.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PresentationOpening {
    /// Every connected player was ready.
    Ready,
    /// At least one connected player missed the deadline.
    Timeout,
}

/// The current state of one connected player. Local seats share their peer's view.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct PresentationSeat {
    /// The connection the server admitted.
    pub peer: PeerId,
    /// Local player index (zero on a game-owned endpoint).
    pub local: u8,
    /// True after a report for this travel or if the peer predates the report.
    pub ready: bool,
    /// The peer is exempt because it did not negotiate presentation reports.
    pub legacy: bool,
}

/// A read-only view. Taking this snapshot cannot open or re-arm the barrier.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PresentationStatus {
    /// The current level instance, including repeat loads of the same map.
    pub travel_id: u32,
    /// Milliseconds since activation, frozen on opening.
    pub elapsed_ms: u64,
    /// Configured wait in server milliseconds.
    pub timeout_ms: u64,
    /// The latched reason, absent until a game poll opens the barrier.
    pub opened_by: Option<PresentationOpening>,
    /// Live player seats, in network id order.
    pub seats: Vec<PresentationSeat>,
    /// The timeout decision's original missing seats.
    pub late_seats: Vec<NetPlayerId>,
}

#[derive(Clone, Copy, Debug)]
struct Seat {
    legacy: bool,
    reported_ms: Option<u64>,
}

#[derive(Debug)]
pub(crate) struct Presentation {
    pub(crate) travel_id: u32,
    active_ms: u64,
    activated: bool,
    pub(crate) timeout_ms: u64,
    seats: BTreeMap<NetPlayerId, Seat>,
    opened: Option<(u64, PresentationBarrier)>,
}

impl Presentation {
    pub(crate) fn new(travel_id: u32, now_ms: u64) -> Self {
        Self {
            travel_id,
            active_ms: now_ms,
            activated: false,
            timeout_ms: DEFAULT_PRESENTATION_TIMEOUT_MS,
            seats: BTreeMap::new(),
            opened: None,
        }
    }

    pub(crate) fn travel(&mut self, id: u32, now_ms: u64) {
        if self.travel_id == id {
            return;
        }
        self.travel_id = id;
        self.active_ms = now_ms;
        self.activated = false;
        self.opened = None;
        for seat in self.seats.values_mut() {
            seat.reported_ms = None;
        }
    }

    // The session core assumes synchronous loads. An asynchronous level driver can replace
    // that provisional timestamp once, without losing reports from faster clients.
    pub(crate) fn activate(&mut self, id: u32, now_ms: u64) -> bool {
        if id != self.travel_id || self.activated || self.opened.is_some() {
            return false;
        }
        self.active_ms = now_ms;
        self.activated = true;
        true
    }

    pub(crate) fn join(&mut self, player: NetPlayerId, capable: bool) {
        self.seats.insert(
            player,
            Seat {
                legacy: !capable,
                reported_ms: None,
            },
        );
    }

    pub(crate) fn leave(&mut self, player: NetPlayerId) {
        self.seats.remove(&player);
    }

    pub(crate) fn disconnect(&mut self, peer: PeerId) {
        // Churn on a crowded server should touch only this connection's possible seats.
        for local in 0..crate::model::MAX_LOCAL_PLAYERS {
            self.leave(NetPlayerId { peer, local });
        }
    }

    pub(crate) fn report(&mut self, peer: PeerId, id: u32, now_ms: u64) {
        if id != self.travel_id {
            return;
        }
        let first = NetPlayerId { peer, local: 0 };
        let last = NetPlayerId { peer, local: u8::MAX };
        for (_, seat) in self.seats.range_mut(first..=last) {
            seat.reported_ms.get_or_insert(now_ms);
        }
    }

    pub(crate) fn pending(&self) -> Option<u32> {
        self.opened.is_none().then_some(self.travel_id)
    }

    pub(crate) fn poll(&mut self, now_ms: u64) -> PresentationBarrier {
        if let Some((_, outcome)) = &self.opened {
            return outcome.clone();
        }
        let _span =
            tracing::trace_span!("regia_net::presentation_barrier", seats = self.seats.len()).entered();
        let elapsed = now_ms.saturating_sub(self.active_ms);
        let missing: Vec<_> = self
            .seats
            .iter()
            .filter_map(|(&id, seat)| {
                let on_time = seat.legacy
                    || seat
                        .reported_ms
                        .is_some_and(|at| at <= self.active_ms || at - self.active_ms < self.timeout_ms);
                (!on_time).then_some(id)
            })
            .collect();
        let outcome = if missing.is_empty() {
            PresentationBarrier::Ready
        } else if elapsed >= self.timeout_ms {
            PresentationBarrier::TimedOut(missing)
        } else {
            return PresentationBarrier::Waiting(missing);
        };
        self.opened = Some((elapsed.min(self.timeout_ms), outcome.clone()));
        outcome
    }

    pub(crate) fn status(&self, now_ms: u64) -> PresentationStatus {
        let (elapsed_ms, opened_by, late_seats) = match &self.opened {
            Some((ms, PresentationBarrier::TimedOut(late))) => {
                (*ms, Some(PresentationOpening::Timeout), late.clone())
            }
            Some((ms, _)) => (*ms, Some(PresentationOpening::Ready), Vec::new()),
            None => (now_ms.saturating_sub(self.active_ms), None, Vec::new()),
        };
        PresentationStatus {
            travel_id: self.travel_id,
            elapsed_ms,
            timeout_ms: self.timeout_ms,
            opened_by,
            seats: self
                .seats
                .iter()
                .map(|(id, seat)| PresentationSeat {
                    peer: id.peer,
                    local: id.local,
                    ready: seat.legacy || seat.reported_ms.is_some(),
                    legacy: seat.legacy,
                })
                .collect(),
            late_seats,
        }
    }
}

/// An endpoint's match-start handle. Keep a clone with the match rules if they run separately
/// from the socket. The endpoint advances the clock and supplies the connected player set.
#[derive(Clone, Debug)]
pub struct PresentationGate(Arc<Mutex<EndpointGate>>);

#[derive(Debug)]
pub(crate) struct EndpointGate {
    pub(crate) level: Presentation,
    pub(crate) now_ms: u64,
}

impl PresentationGate {
    pub(crate) fn new(level: Presentation, now_ms: u64) -> Self {
        Self(Arc::new(Mutex::new(EndpointGate { level, now_ms })))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, EndpointGate> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Checks the current level and latches a successful or timed-out opening until travel.
    pub fn poll(&self) -> PresentationBarrier {
        let mut gate = self.lock();
        let now = gate.now_ms;
        gate.level.poll(now)
    }

    /// Sets the maximum wait from activation. Zero opens immediately on the next poll.
    pub fn set_timeout_ms(&self, timeout_ms: u64) {
        self.lock().level.timeout_ms = timeout_ms;
    }

    /// Observes the barrier without making a start decision.
    #[must_use]
    pub fn status(&self) -> PresentationStatus {
        let gate = self.lock();
        gate.level.status(gate.now_ms)
    }
}
