// SPDX-License-Identifier: MPL-2.0
//! One shared predicted base for every seat, with each seat's differences kept as data (ADR-16965).
//!
//! A predictive state delta is encoded against what its receiver will have computed: the last state it
//! holds, stepped to now. A server that keeps one such state per seat steps one world per seat. Here the
//! game steps **one** public state per send, whatever the seat count, and Regia derives each seat's delta
//! from it.
//!
//! **Public and private ranges.** State is keyed byte ranges ([`crate::range_delta`]). Kinds below
//! [`SharedBaseConfig::private_from_kind`] are *public*: every seat sees them, and they are the only input
//! of the shared step. Kinds from it on are *private*: each range has a 64-bit visibility mask, each seat
//! a 64-bit view mask, and a seat sees the range when the two share a bit. Private ranges are never
//! stepped, because a receiver cannot reproduce a step whose input it does not hold.
//!
//! **A send**, on the server ([`SharedBase`]):
//! 1. [`SharedBase::begin`] picks the anchor (the frame most seats acknowledged, the newest among equals)
//!    and returns its public state. The game steps that state to the send tick, once.
//! 2. The game fills a [`SharedTarget`] with the true state and marks what its byte budget defers
//!    ([`SharedBase::defer_all`], [`SharedBase::defer`]).
//! 3. [`SharedBase::send`] encodes one delta per seat; [`SharedBase::delta`] returns it.
//! 4. [`SharedBase::ack`] records what a seat received.
//!
//! The receiver runs the same step in [`SharedBaseMirror`].
//!
//! **Privacy.** A seat's packet is a function of the public state, the private ranges its mask shows it,
//! its own deferrals and acknowledgements, and which seats share its anchor and defer public ranges. No
//! byte, key, count, length or fingerprint of a range hidden from the seat enters it.
//!
//! **Determinism.** Seats are encoded in [`PeerId`] order as independent jobs, so the bytes do not depend
//! on the worker count. There is no hash-map iteration, no float and no clock in any output.

use std::collections::VecDeque;

use crate::model::NetTick;
use crate::range_delta::{
    DEFAULT_MAX_SNAPSHOT_BYTES, DeltaTarget, RangeDeltaConfig, RangeDeltaEncoder, RangeDeltaError,
    RangeDeltaStats, RangeKey, RangeSnapshot, RangeView, RangeWalk, TargetCursor, TargetRange,
};
use crate::session::PeerId;

mod mirror;
mod stats;

pub use mirror::SharedBaseMirror;
pub use stats::{NetSharedBaseStats, SharedBaseStats, SharedBaseStatsEntry, SharedSeatStats};

/// Default number of sent frames kept for acknowledgement.
pub const DEFAULT_HISTORY: usize = 32;

/// Default age limit of the anchor, in ticks.
pub const DEFAULT_MAX_LAG_TICKS: u32 = 30;

/// Configuration shared by the server and receiver halves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedBaseConfig {
    /// The first private kind. Lower kinds are public. Both halves must agree on it.
    pub private_from_kind: u32,
    /// How many sent frames are kept (at least 1). It must cover the sends made during one round trip, or
    /// no acknowledged frame survives and every seat gets full snapshots.
    pub history: usize,
    /// The oldest frame the anchor may be, in ticks before the send. It bounds the steps one slow seat can
    /// cost everyone; a seat that acknowledged nothing newer gets a full snapshot instead.
    pub max_lag_ticks: u32,
    /// The delta encoder's configuration. Its snapshot cap bounds each seat's own view.
    pub delta: RangeDeltaConfig,
    /// The cap on the private ranges of all seats together, in bytes.
    pub max_private_bytes: usize,
}

impl SharedBaseConfig {
    /// The defaults, with kinds from `private_from_kind` on private.
    pub fn new(private_from_kind: u32) -> Self {
        Self {
            private_from_kind,
            history: DEFAULT_HISTORY,
            max_lag_ticks: DEFAULT_MAX_LAG_TICKS,
            delta: RangeDeltaConfig::default(),
            max_private_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
        }
    }

    fn is_private(&self, key: RangeKey) -> bool {
        key.kind >= self.private_from_kind
    }
}

/// Why a shared base call was refused. A refused call changes no frame, acknowledgement or deferral.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SharedBaseError {
    /// The tick is not after the newest frame's.
    #[error("tick {tick} is not after the newest frame, tick {newest}")]
    TickOrder {
        /// The refused tick.
        tick: u32,
        /// The newest frame's tick.
        newest: u32,
    },
    /// [`SharedBase::send`] without a [`SharedBase::begin`] before it.
    #[error("send needs a begin before it")]
    NotBegun,
    /// There is a base to predict from, and no prediction was passed.
    #[error("the base at tick {base_tick} needs a prediction")]
    PredictionMissing {
        /// The base's tick.
        base_tick: u32,
    },
    /// A prediction was passed, and there is no base it could come from.
    #[error("a prediction without a base")]
    PredictionWithoutBase,
    /// A private range where only public ones belong (a public push, a prediction, a carried key).
    #[error("range {key:?} is private: it may not be pushed as public, predicted or carried")]
    PrivateKey {
        /// The refused key.
        key: RangeKey,
    },
    /// A public range was given a visibility mask.
    #[error("range {key:?} is public: every seat sees it, so it takes no mask")]
    PublicKey {
        /// The refused key.
        key: RangeKey,
    },
    /// The target was built with another public/private split.
    #[error("the target splits private kinds from {got}, the shared base from {expected}")]
    SplitMismatch {
        /// The target's first private kind.
        got: u32,
        /// The shared base's first private kind.
        expected: u32,
    },
    /// A full snapshot listed carried keys, which only a prediction gives a value.
    #[error("a full snapshot carries no keys")]
    CarriedWithoutBase,
    /// The packet's base is not held by this receiver.
    #[error("the packet's base, tick {base_tick}, is not held")]
    UnknownBase {
        /// The packet's base tick.
        base_tick: u32,
    },
    /// A range, snapshot or delta was refused.
    #[error(transparent)]
    Range(#[from] RangeDeltaError),
}

/// The true state of one send: public ranges, and private ranges with their visibility masks. Clearing
/// keeps the buffers, so a target rebuilt every send allocates nothing once grown.
#[derive(Debug, Clone)]
pub struct SharedTarget {
    private_from_kind: u32,
    public: RangeSnapshot,
    private: RangeSnapshot,
    masks: Vec<u64>,
}

impl SharedTarget {
    /// An empty target for shared bases configured with `config`.
    pub fn new(config: &SharedBaseConfig) -> Self {
        Self {
            private_from_kind: config.private_from_kind,
            public: RangeSnapshot::with_max_bytes(config.delta.max_snapshot_bytes),
            private: RangeSnapshot::with_max_bytes(config.max_private_bytes),
            masks: Vec::new(),
        }
    }

    /// Removes every range, keeping the buffers.
    pub fn clear(&mut self) {
        self.public.clear();
        self.private.clear();
        self.masks.clear();
    }

    /// Appends a range every seat sees. Public keys must strictly increase.
    pub fn push_public(&mut self, key: RangeKey, bytes: &[u8]) -> Result<(), SharedBaseError> {
        if key.kind >= self.private_from_kind {
            return Err(SharedBaseError::PrivateKey { key });
        }
        Ok(self.public.push(key, bytes)?)
    }

    /// Appends a range seen only by seats whose view mask shares a bit with `mask` (0: by none). Private
    /// keys must strictly increase; public and private pushes may interleave.
    pub fn push_private(&mut self, key: RangeKey, mask: u64, bytes: &[u8]) -> Result<(), SharedBaseError> {
        if key.kind < self.private_from_kind {
            return Err(SharedBaseError::PublicKey { key });
        }
        self.private.push(key, bytes)?;
        self.masks.push(mask);
        Ok(())
    }

    /// The public ranges.
    pub fn public(&self) -> &RangeSnapshot {
        &self.public
    }

    /// The private ranges of all seats. Server-side only: never send this.
    pub fn private(&self) -> &RangeSnapshot {
        &self.private
    }
}

/// What the game steps for one send, from [`SharedBase::begin`].
#[derive(Debug, Clone, Copy)]
pub struct SharedStep<'a> {
    /// The tick of the state in `public`.
    pub base_tick: NetTick,
    /// Ticks to step it by to reach the send tick.
    pub ticks: u32,
    /// The state to step. It holds everything a receiver may use for the same step, and nothing hidden
    /// from any seat.
    pub public: &'a RangeSnapshot,
}

/// The game's step of a [`SharedStep`].
#[derive(Debug, Clone, Copy)]
pub struct SharedPrediction<'a> {
    /// The public ranges after the step.
    pub public: &'a RangeSnapshot,
    /// World steps the game ran for it (counted in [`SharedBaseStats::world_steps`]).
    pub steps: u32,
}

/// One seat's packet. The game carries all four fields to the seat in its own message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedPacket<'a> {
    /// The send's tick.
    pub tick: NetTick,
    /// The frame whose public state the receiver steps to `tick` first; `None` for a full snapshot.
    pub base_tick: Option<NetTick>,
    /// The `range-delta` v1 bytes.
    pub delta: &'a [u8],
    /// Public keys the delta corrects for this seat but not for every seat. The receiver's next shared
    /// step starts from their predicted value ([`SharedBaseMirror::apply`] sees to it).
    pub carried: &'a [RangeKey],
}

/// One seat's result of the last send.
#[derive(Debug, Clone, Copy)]
pub struct SeatDelta<'a> {
    /// The packet to send.
    pub packet: SharedPacket<'a>,
    /// The delta's contents.
    pub stats: RangeDeltaStats,
}

/// What one frame recorded for one seat.
#[derive(Debug, Clone)]
struct SeatFrame {
    peer: PeerId,
    /// The view mask the frame was encoded with.
    mask: u64,
    /// Private ranges the seat still holds at another value than the frame's (set), or not at all (hidden).
    /// Only keys visible through `mask` appear.
    held: RangeView,
    sent: bool,
    acked: bool,
}

impl Default for SeatFrame {
    fn default() -> Self {
        Self {
            peer: PeerId(0),
            mask: 0,
            held: RangeView::new(),
            sent: false,
            acked: false,
        }
    }
}

/// One send, kept until no later send can be encoded against it.
#[derive(Debug, Default)]
struct Frame {
    tick: NetTick,
    /// The public state every seat that acknowledged this frame steps from.
    public: RangeSnapshot,
    private: RangeSnapshot,
    masks: Vec<u64>,
    /// In peer order.
    seats: Vec<SeatFrame>,
}

impl Frame {
    fn seat(&self, peer: PeerId) -> Option<&SeatFrame> {
        let index = self.seats.binary_search_by_key(&peer, |s| s.peer).ok()?;
        self.seats.get(index)
    }

    fn seat_mut(&mut self, peer: PeerId) -> Option<&mut SeatFrame> {
        let index = self.seats.binary_search_by_key(&peer, |s| s.peer).ok()?;
        self.seats.get_mut(index)
    }

    fn acks(&self) -> usize {
        self.seats.iter().filter(|s| s.acked).count()
    }

    /// The private range keyed `key` as `seat` holds it at this frame.
    fn held_range<'a>(&'a self, seat: &'a SeatFrame, key: RangeKey) -> Option<TargetRange<'a>> {
        let index = self.private.index_of(key)?;
        if !visible(&self.masks, index, seat.mask) {
            return None;
        }
        match seat.held.find(key) {
            Some(held) => held,
            None => self.private.at(index),
        }
    }

    /// Everything `seat` holds at this frame, over the public ranges `public`.
    fn walk<'a>(&'a self, public: TargetCursor<'a>, seat: &'a SeatFrame) -> SeatWalk<'a> {
        SeatWalk {
            public,
            private: &self.private,
            masks: &self.masks,
            mask: seat.mask,
            held: &seat.held,
            i: 0,
            j: 0,
        }
    }
}

/// Whether range `index` is visible to a seat with view mask `mask`.
fn visible(masks: &[u64], index: usize, mask: u64) -> bool {
    masks.get(index).is_some_and(|m| m & mask != 0)
}

/// One seat's view as a walk: the public ranges, then the private ranges its mask shows it, with the
/// ranges it holds at another value replaced. Every private kind is above every public one, so the keys
/// strictly increase. A hidden range is skipped before anything about it is read.
struct SeatWalk<'a> {
    public: TargetCursor<'a>,
    private: &'a RangeSnapshot,
    masks: &'a [u64],
    mask: u64,
    held: &'a RangeView,
    i: usize,
    j: usize,
}

impl<'a> RangeWalk<'a> for SeatWalk<'a> {
    fn next_range(&mut self) -> Option<TargetRange<'a>> {
        if let Some(range) = self.public.next_range() {
            return Some(range);
        }
        loop {
            let index = self.i;
            let key = self.private.key(index)?;
            self.i += 1;
            if !visible(self.masks, index, self.mask) {
                continue;
            }
            match self.held.entry(self.j).filter(|(held_key, _)| *held_key == key) {
                None => return self.private.at(index),
                Some((_, held)) => {
                    self.j += 1;
                    if held.is_some() {
                        return held;
                    }
                }
            }
        }
    }
}

/// A walk with no range: the base of a full snapshot.
struct EmptyWalk;

impl<'a> RangeWalk<'a> for EmptyWalk {
    fn next_range(&mut self) -> Option<TargetRange<'a>> {
        None
    }
}

/// One seat: its view mask, this send's deferrals and its reusable encode state.
#[derive(Debug)]
struct Seat {
    peer: PeerId,
    mask: u64,
    deferred: Vec<RangeKey>,
    /// Public ranges this seat alone defers, over the send's shared target.
    view: RangeView,
    carried: Vec<RangeKey>,
    encoder: RangeDeltaEncoder,
    out: Vec<u8>,
    /// The last send's result; `None` before the seat's first send.
    result: Option<Result<RangeDeltaStats, RangeDeltaError>>,
    on_base: bool,
    deferred_last: usize,
    sends: u64,
    full_sends: u64,
}

impl Seat {
    fn new(peer: PeerId, mask: u64, delta: RangeDeltaConfig) -> Self {
        Self {
            peer,
            mask,
            deferred: Vec::new(),
            view: RangeView::new(),
            carried: Vec::new(),
            encoder: RangeDeltaEncoder::new(delta),
            out: Vec::new(),
            result: None,
            on_base: false,
            deferred_last: 0,
            sends: 0,
            full_sends: 0,
        }
    }
}

/// A begun send.
#[derive(Debug, Clone, Copy)]
struct Pending {
    tick: NetTick,
    /// Whether the oldest frame is the anchor (otherwise there is none).
    anchored: bool,
}

/// Buffers a send reuses.
#[derive(Debug, Default)]
struct Scratch {
    /// The true public state with the ranges deferred for every seat at their predicted value.
    public: RangeSnapshot,
    view: RangeView,
    /// Public keys some seat on the anchor defers and another may not.
    split: Vec<RangeKey>,
    keys: Vec<RangeKey>,
    unsettled: Vec<(RangeKey, NetTick)>,
}

/// The server half: frames, acknowledgements, visibility and deferrals of every seat, and the deltas of
/// each send. The module docs give the call order. It never steps a world.
#[derive(Debug)]
pub struct SharedBase {
    config: SharedBaseConfig,
    workers: usize,
    /// In peer order.
    seats: Vec<Seat>,
    /// Oldest first.
    frames: VecDeque<Frame>,
    /// Retired frames, for their buffers.
    spare: Vec<Frame>,
    defer_all: Vec<RangeKey>,
    pending: Option<Pending>,
    /// Public keys whose shared value is not the true one, and since which send, in key order.
    unsettled: Vec<(RangeKey, NetTick)>,
    scratch: Scratch,
    counters: stats::Counters,
}

impl SharedBase {
    /// A shared base with no seat and no frame, encoding on every compute pool thread.
    pub fn new(config: SharedBaseConfig) -> Self {
        Self {
            config,
            workers: 0,
            seats: Vec::new(),
            frames: VecDeque::new(),
            spare: Vec::new(),
            defer_all: Vec::new(),
            pending: None,
            unsettled: Vec::new(),
            scratch: Scratch::default(),
            counters: stats::Counters::default(),
        }
    }

    /// The configuration.
    pub fn config(&self) -> &SharedBaseConfig {
        &self.config
    }

    /// Sets how many workers a send spreads the seats over: 0 uses every compute pool thread, 1 runs on
    /// the calling thread. The bytes are the same for any count.
    pub fn set_workers(&mut self, workers: usize) {
        self.workers = workers;
    }

    /// Adds a seat with a view mask. Its first packet is a full snapshot. Returns `false` (and changes
    /// nothing) when the seat exists.
    pub fn add_seat(&mut self, peer: PeerId, mask: u64) -> bool {
        match self.seats.binary_search_by_key(&peer, |s| s.peer) {
            Ok(_) => false,
            Err(index) => {
                self.seats.insert(index, Seat::new(peer, mask, self.config.delta));
                true
            }
        }
    }

    /// Removes a seat and everything recorded for it, so a later seat with the same id starts from
    /// nothing. Returns `false` when there is no such seat.
    pub fn remove_seat(&mut self, peer: PeerId) -> bool {
        let Ok(index) = self.seats.binary_search_by_key(&peer, |s| s.peer) else {
            return false;
        };
        self.seats.remove(index);
        for frame in &mut self.frames {
            if let Some(seat) = frame.seat_mut(peer) {
                seat.sent = false;
                seat.acked = false;
            }
        }
        true
    }

    /// Changes what a seat sees from the next send on (a team switch, a reveal). Nothing is stepped again:
    /// the seat's next delta inserts what became visible and drops what became hidden. Returns `false`
    /// when there is no such seat.
    pub fn set_seat_mask(&mut self, peer: PeerId, mask: u64) -> bool {
        self.seat_mut(peer).map(|seat| seat.mask = mask).is_some()
    }

    /// The seats and their view masks, in peer order.
    pub fn seats(&self) -> impl Iterator<Item = (PeerId, u64)> + '_ {
        self.seats.iter().map(|s| (s.peer, s.mask))
    }

    /// Leaves the range keyed `key` out of the next send for every seat: a public range stays at its
    /// predicted value, a private one at the value each seat holds. A range that is gone from the target,
    /// or hidden from a seat, is dropped all the same.
    pub fn defer_all(&mut self, key: RangeKey) {
        self.defer_all.push(key);
    }

    /// Leaves the range keyed `key` out of the next send for one seat (see [`Self::defer_all`]). A public
    /// range that one seat defers is corrected again for the others at every send until a send corrects it
    /// for all of them, so decide public deferrals for every seat where possible. A seat on a full
    /// snapshot gets public ranges regardless. Returns `false` when there is no such seat.
    pub fn defer(&mut self, peer: PeerId, key: RangeKey) -> bool {
        self.seat_mut(peer).map(|seat| seat.deferred.push(key)).is_some()
    }

    /// Public ranges whose shared value is still a prediction because a send deferred them, each with the
    /// tick of the first send since which that holds, in key order. Send the oldest first.
    pub fn unsettled_keys(&self) -> &[(RangeKey, NetTick)] {
        &self.unsettled
    }

    /// Records that a seat holds the frame sent at `tick`. On a reliable ordered stream this may be called
    /// as soon as the packet is queued. Returns `false` when the seat was not sent that frame, or the
    /// frame is no longer kept.
    pub fn ack(&mut self, peer: PeerId, tick: NetTick) -> bool {
        let Ok(index) = self.frames.binary_search_by_key(&tick.0, |f| f.tick.0) else {
            return false;
        };
        match self.frames.get_mut(index).and_then(|f| f.seat_mut(peer)) {
            Some(seat) if seat.sent => {
                seat.acked = true;
                true
            }
            _ => false,
        }
    }

    /// Starts the send at `tick`: picks the anchor, drops the frames no later send can use, and returns
    /// what the game must step. `None` means no seat holds a recent enough frame, so every seat gets a
    /// full snapshot and nothing is stepped.
    pub fn begin(&mut self, tick: NetTick) -> Result<Option<SharedStep<'_>>, SharedBaseError> {
        if let Some(newest) = self.counters.last_tick
            && tick.0 <= newest.0
        {
            return Err(SharedBaseError::TickOrder {
                tick: tick.0,
                newest: newest.0,
            });
        }
        let oldest_allowed = tick.0.saturating_sub(self.config.max_lag_ticks);
        let mut best: Option<(usize, NetTick)> = None;
        for frame in self.frames.iter().filter(|f| f.tick.0 >= oldest_allowed) {
            let acks = frame.acks();
            if acks > 0 && best.is_none_or(|(most, _)| acks >= most) {
                best = Some((acks, frame.tick));
            }
        }
        let keep_from = best.map_or(oldest_allowed, |(_, t)| t.0);
        while self.frames.front().is_some_and(|f| f.tick.0 < keep_from) {
            self.spare.extend(self.frames.pop_front());
        }
        self.pending = Some(Pending {
            tick,
            anchored: best.is_some(),
        });
        Ok(self
            .frames
            .front()
            .filter(|_| best.is_some())
            .map(|anchor| SharedStep {
                base_tick: anchor.tick,
                ticks: tick.0 - anchor.tick.0,
                public: &anchor.public,
            }))
    }

    /// Encodes every seat's packet for the begun send. `prediction` is the game's step of what
    /// [`Self::begin`] returned, and `None` exactly when that was `None`. The deferrals are used up. A
    /// seat whose own view is over the snapshot cap has a [`Self::seat_error`] and no packet; the others
    /// are unaffected.
    pub fn send(
        &mut self,
        prediction: Option<SharedPrediction<'_>>,
        target: &SharedTarget,
    ) -> Result<(), SharedBaseError> {
        let pending = self.pending.ok_or(SharedBaseError::NotBegun)?;
        let anchor = self.frames.front().filter(|_| pending.anchored);
        let base = match (anchor, prediction) {
            (Some(anchor), Some(prediction)) => Some((anchor, prediction)),
            (None, None) => None,
            (Some(anchor), None) => {
                return Err(SharedBaseError::PredictionMissing {
                    base_tick: anchor.tick.0,
                });
            }
            (None, Some(_)) => return Err(SharedBaseError::PredictionWithoutBase),
        };
        self.check(prediction, target)?;
        let workers = if self.workers > 0 {
            self.workers
        } else {
            regia_core::tasks::ComputePool::get().thread_num().max(1)
        };
        let _span =
            tracing::trace_span!("regia_net::shared_base_send", seats = self.seats.len(), workers).entered();
        let start = std::time::Instant::now();

        self.defer_all.sort_unstable();
        self.defer_all.dedup();
        for seat in &mut self.seats {
            seat.deferred.sort_unstable();
            seat.deferred.dedup();
            seat.on_base = base.is_some_and(|(anchor, _)| anchor.seat(seat.peer).is_some_and(|s| s.acked));
        }
        let mut frame = self.spare.pop().unwrap_or_default();
        frame.tick = pending.tick;
        frame.public.set_max_bytes(usize::MAX);
        frame.private.set_max_bytes(usize::MAX);
        frame
            .private
            .assign_target(&target.private, DeltaTarget::Shared)?;
        frame.masks.clear();
        frame.masks.extend_from_slice(&target.masks);
        let settle = Settle {
            config: &self.config,
            defer_all: &self.defer_all,
            unsettled: &self.unsettled,
            tick: pending.tick,
            predicted: base.map(|(_, p)| p.public),
            target: &target.public,
        };
        self.scratch.settle(settle, &mut self.seats, &mut frame.public)?;
        frame.seats.resize_with(self.seats.len(), SeatFrame::default);
        for (seat, slot) in self.seats.iter().zip(&mut frame.seats) {
            slot.peer = seat.peer;
            slot.mask = seat.mask;
            slot.sent = false;
            slot.acked = false;
            slot.held.clear();
            let keys = &mut self.scratch.keys;
            keys.clear();
            keys.extend(seat.deferred.iter().filter(|k| self.config.is_private(**k)));
            keys.extend(self.defer_all.iter().filter(|k| self.config.is_private(**k)));
            keys.sort_unstable();
            keys.dedup();
            let old = base
                .filter(|_| seat.on_base)
                .and_then(|(anchor, _)| Some((anchor, anchor.seat(seat.peer)?)));
            for &key in keys.iter() {
                let Some(index) = target.private.index_of(key) else {
                    continue;
                };
                if !visible(&target.masks, index, seat.mask) {
                    continue;
                }
                match old.and_then(|(anchor, held)| anchor.held_range(held, key)) {
                    None => slot.held.hide(key)?,
                    Some(range) => {
                        if target
                            .private
                            .at(index)
                            .is_some_and(|now| !now.same_bytes(&range))
                        {
                            slot.held.set(key, range.bytes)?;
                        }
                    }
                }
            }
        }

        let sent = &frame;
        let shared_target = &self.scratch.public;
        let job = |seat: &mut Seat| {
            let result = match (sent.seat(seat.peer), base) {
                (None, _) => return,
                (Some(now), Some((anchor, prediction))) if seat.on_base => {
                    let Some(then) = anchor.seat(seat.peer) else {
                        return;
                    };
                    let predicted = TargetCursor::new(prediction.public, DeltaTarget::Shared);
                    let public = TargetCursor::new(shared_target, DeltaTarget::View(&seat.view));
                    seat.encoder.encode_walks(
                        &mut anchor.walk(predicted, then),
                        None,
                        &mut sent.walk(public, now),
                        &mut seat.out,
                    )
                }
                (Some(now), _) => {
                    let public = TargetCursor::new(&sent.public, DeltaTarget::Shared);
                    seat.encoder.encode_walks(
                        &mut EmptyWalk,
                        None,
                        &mut sent.walk(public, now),
                        &mut seat.out,
                    )
                }
            };
            seat.result = Some(result);
        };
        if workers <= 1 || self.seats.len() <= 1 {
            self.seats.iter_mut().for_each(&job);
        } else {
            let chunk = self.seats.len().div_ceil(workers);
            regia_core::tasks::par_chunks_mut(&mut self.seats, chunk, |_, part| {
                part.iter_mut().for_each(&job);
            });
        }

        let base_tick = base.map(|(anchor, _)| anchor.tick);
        let steps = prediction.map_or(0, |p| p.steps);
        for (seat, slot) in self.seats.iter_mut().zip(&mut frame.seats) {
            slot.sent = matches!(seat.result, Some(Ok(_)));
            seat.sends += 1;
            seat.full_sends += u64::from(!seat.on_base);
            seat.deferred_last = seat.deferred.len();
            seat.deferred.clear();
        }
        self.defer_all.clear();
        std::mem::swap(&mut self.unsettled, &mut self.scratch.unsettled);
        self.frames.push_back(frame);
        while self.frames.len() > self.config.history.max(1) {
            self.spare.extend(self.frames.pop_front());
        }
        self.pending = None;
        self.counters
            .record(pending.tick, base_tick, steps, start.elapsed());
        Ok(())
    }

    /// The seat's packet of the last send. `None` when the seat joined since, or its encode was refused.
    pub fn delta(&self, peer: PeerId) -> Option<SeatDelta<'_>> {
        let seat = self.seat(peer)?;
        let stats = *seat.result.as_ref()?.as_ref().ok()?;
        Some(SeatDelta {
            packet: SharedPacket {
                tick: self.counters.last_tick?,
                base_tick: self.counters.base_tick.filter(|_| seat.on_base),
                delta: &seat.out,
                carried: &seat.carried,
            },
            stats,
        })
    }

    /// Why the seat has no packet from the last send.
    pub fn seat_error(&self, peer: PeerId) -> Option<&RangeDeltaError> {
        self.seat(peer)?.result.as_ref()?.as_ref().err()
    }

    fn seat(&self, peer: PeerId) -> Option<&Seat> {
        let index = self.seats.binary_search_by_key(&peer, |s| s.peer).ok()?;
        self.seats.get(index)
    }

    fn seat_mut(&mut self, peer: PeerId) -> Option<&mut Seat> {
        let index = self.seats.binary_search_by_key(&peer, |s| s.peer).ok()?;
        self.seats.get_mut(index)
    }

    fn check(
        &self,
        prediction: Option<SharedPrediction<'_>>,
        target: &SharedTarget,
    ) -> Result<(), SharedBaseError> {
        if target.private_from_kind != self.config.private_from_kind {
            return Err(SharedBaseError::SplitMismatch {
                got: target.private_from_kind,
                expected: self.config.private_from_kind,
            });
        }
        match prediction {
            Some(p) => check_public(&self.config, p.public),
            None => Ok(()),
        }
    }
}

/// Refuses a prediction holding a private range (keys increase, so the last one decides).
fn check_public(config: &SharedBaseConfig, predicted: &RangeSnapshot) -> Result<(), SharedBaseError> {
    match predicted
        .len()
        .checked_sub(1)
        .and_then(|last| predicted.key(last))
    {
        Some(key) if config.is_private(key) => Err(SharedBaseError::PrivateKey { key }),
        _ => Ok(()),
    }
}

/// Makes `view` show `key` at its predicted value: the value, or its absence.
fn keep_predicted(
    view: &mut RangeView,
    predicted: &RangeSnapshot,
    key: RangeKey,
) -> Result<(), RangeDeltaError> {
    match predicted.get(key) {
        Some(bytes) => view.set(key, bytes),
        None => view.hide(key),
    }
}

/// Whether deferring public range `key` changes anything: the target has it, at another value than the
/// prediction.
fn mispredicted(target: &RangeSnapshot, predicted: &RangeSnapshot, key: RangeKey) -> bool {
    match (target.find(key), predicted.find(key)) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(now), Some(then)) => !now.same_bytes(&then),
    }
}

/// One send's inputs to [`Scratch::settle`].
#[derive(Clone, Copy)]
struct Settle<'a> {
    config: &'a SharedBaseConfig,
    /// Sorted, without repeats.
    defer_all: &'a [RangeKey],
    /// The previous send's unsettled keys.
    unsettled: &'a [(RangeKey, NetTick)],
    tick: NetTick,
    predicted: Option<&'a RangeSnapshot>,
    target: &'a RangeSnapshot,
}

impl Scratch {
    /// Resolves the public deferrals: fills the shared target (`self.public`), each seat's view over it
    /// and carried keys, the unsettled keys, and `shared` (the public state later sends step from).
    fn settle(
        &mut self,
        send: Settle<'_>,
        seats: &mut [Seat],
        shared: &mut RangeSnapshot,
    ) -> Result<(), SharedBaseError> {
        let Settle {
            config,
            defer_all,
            unsettled,
            tick,
            predicted,
            target,
        } = send;
        self.view.clear();
        self.split.clear();
        self.unsettled.clear();
        self.public.set_max_bytes(usize::MAX);
        for seat in seats.iter_mut() {
            seat.view.clear();
            seat.carried.clear();
        }
        let Some(predicted) = predicted else {
            shared.assign_target(target, DeltaTarget::Shared)?;
            self.public.clear();
            return Ok(());
        };
        self.keys.clear();
        for &key in defer_all.iter().filter(|k| !config.is_private(**k)) {
            if mispredicted(target, predicted, key) {
                keep_predicted(&mut self.view, predicted, key)?;
                self.keys.push(key);
            }
        }
        self.public.assign_target(target, DeltaTarget::View(&self.view))?;
        for seat in seats.iter().filter(|s| s.on_base) {
            for &key in seat.deferred.iter().filter(|k| !config.is_private(**k)) {
                if mispredicted(target, predicted, key) && self.keys.binary_search(&key).is_err() {
                    self.split.push(key);
                }
            }
        }
        self.split.sort_unstable();
        self.split.dedup();
        self.view.clear();
        for &key in &self.split {
            keep_predicted(&mut self.view, predicted, key)?;
        }
        shared.assign_target(&self.public, DeltaTarget::View(&self.view))?;
        for seat in seats.iter_mut().filter(|s| s.on_base) {
            for &key in &self.split {
                if seat.deferred.binary_search(&key).is_ok() {
                    keep_predicted(&mut seat.view, predicted, key)?;
                } else {
                    seat.carried.push(key);
                }
            }
        }
        self.keys.extend_from_slice(&self.split);
        self.keys.sort_unstable();
        for &key in &self.keys {
            let since = unsettled
                .binary_search_by_key(&key, |(k, _)| *k)
                .ok()
                .and_then(|index| unsettled.get(index))
                .map_or(tick, |(_, since)| *since);
            self.unsettled.push((key, since));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
