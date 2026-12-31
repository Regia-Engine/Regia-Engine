// SPDX-License-Identifier: MPL-2.0
//! One shared predicted base for every seat, with each seat's differences kept as data (ADR-16965).
//!
//! A predictive state delta is encoded against what its receiver will have computed: the last state it
//! holds, stepped to now. A server that keeps one such state per seat steps one world per seat. Here
//! the game steps one public state per anchor. The single-anchor API starts at the acknowledged
//! tick. [`SharedBase::begin_steps`] can advance several cached anchors for seats with different
//! acknowledgements (ADR-17260, ADR-17312).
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
    RangeDeltaPrefix, RangeDeltaStats, RangeKey, RangeSnapshot, RangeView, RangeWalk, TargetCursor,
    TargetRange,
};
use crate::session::PeerId;

mod mirror;
mod stats;

pub use mirror::SharedBaseMirror;
pub use stats::{
    NetSharedBaseStats, SharedBaseCounters, SharedBaseStats, SharedBaseStatsEntry, SharedSeatStats,
};

/// Default number of sent frames kept for acknowledgement.
pub const DEFAULT_HISTORY: usize = 32;

/// Default age limit of the anchor, in ticks.
pub const DEFAULT_MAX_LAG_TICKS: u32 = 30;

/// Default upper bound on distinct predicted bases stepped in one send (ADR-17260). Bounds
/// prediction work to O(1) in seat count even when seats hold different acknowledged frames.
pub const DEFAULT_MAX_BASES: usize = 4;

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

/// One distinct base to advance for a multi-base send (ADR-17260).
#[derive(Debug, Clone, Copy)]
pub struct SharedBaseStep<'a> {
    /// The anchor frame's tick (matches [`SharedPacket::base_tick`]).
    pub base_tick: NetTick,
    /// The tick of the state in `public` (`base_tick` on a cold frame, or the prior send's tick
    /// when continuing a cached prediction chain).
    pub from_tick: NetTick,
    /// Ticks to advance `public` by to reach the send tick (`send_tick - from_tick`).
    pub ticks: u32,
    /// The public state at `from_tick`. Holds only public ranges.
    pub public: &'a RangeSnapshot,
    /// Number of seats assigned to this base (0 when pre-warming a rollover base).
    pub seat_count: usize,
}

/// The bounded set of distinct bases to advance for one send, returned by
/// [`SharedBase::begin_steps`] (ADR-17260). Its length never exceeds [`SharedBase::max_bases`],
/// independent of the seat count.
#[derive(Debug, Clone, Copy)]
pub struct SharedBasePlan<'a> {
    base: &'a SharedBase,
}

impl<'a> SharedBasePlan<'a> {
    /// Number of distinct bases to step for this send (`0..=max_bases`).
    pub fn len(&self) -> usize {
        self.base.pending_anchors.len()
    }

    /// Whether no base needs stepping (every seat gets a full snapshot).
    pub fn is_empty(&self) -> bool {
        self.base.pending_anchors.is_empty()
    }

    /// The `index`-th base step, if in bounds.
    pub fn get(&self, index: usize) -> Option<SharedBaseStep<'a>> {
        let anchor = self.base.pending_anchors.get(index)?;
        let frame = self.base.frames.get(anchor.frame_index)?;
        let (_, public) = frame.chain_state();
        Some(SharedBaseStep {
            base_tick: anchor.frame_tick,
            from_tick: anchor.from_tick,
            ticks: anchor.ticks,
            public,
            seat_count: anchor.seat_count,
        })
    }

    /// Iterates every planned base step in priority order (primary anchor first).
    pub fn iter(&self) -> impl ExactSizeIterator<Item = SharedBaseStep<'a>> + 'a {
        let base = self.base;
        (0..base.pending_anchors.len()).map(move |i| {
            let anchor = base.pending_anchors[i];
            let public = base
                .frames
                .get(anchor.frame_index)
                .map_or(&base.scratch.empty_snapshot, |f| f.chain_state().1);
            SharedBaseStep {
                base_tick: anchor.frame_tick,
                from_tick: anchor.from_tick,
                ticks: anchor.ticks,
                public,
                seat_count: anchor.seat_count,
            }
        })
    }
}

/// The game's stepped public state for one [`SharedBaseStep`] in [`SharedBase::send_steps`].
#[derive(Debug, Clone, Copy)]
pub struct SharedBasePrediction<'a> {
    /// The anchor frame's tick (`SharedBaseStep::base_tick`).
    pub base_tick: NetTick,
    /// The public ranges after advancing to the send tick.
    pub public: &'a RangeSnapshot,
    /// World steps the game ran for this base.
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
    /// Cached stepped public state: `chain_public` holds `public` stepped to `chain_tick`.
    /// When `chain_tick == tick`, `chain_public` is unused and `public` is read directly.
    chain_tick: NetTick,
    chain_public: RangeSnapshot,
    private: RangeSnapshot,
    masks: Vec<u64>,
    /// In peer order.
    seats: Vec<SeatFrame>,
}

impl Frame {
    fn chain_state(&self) -> (NetTick, &RangeSnapshot) {
        if self.chain_tick > self.tick {
            (self.chain_tick, &self.chain_public)
        } else {
            (self.tick, &self.public)
        }
    }

    fn seat(&self, peer: PeerId) -> Option<&SeatFrame> {
        let index = self.seats.binary_search_by_key(&peer, |s| s.peer).ok()?;
        self.seats.get(index)
    }

    fn seat_mut(&mut self, peer: PeerId) -> Option<&mut SeatFrame> {
        let index = self.seats.binary_search_by_key(&peer, |s| s.peer).ok()?;
        self.seats.get_mut(index)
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
            private: self.private_walk(seat),
        }
    }

    /// Private ranges `seat` holds at this frame, in strictly increasing key order.
    fn private_walk<'a>(&'a self, seat: &'a SeatFrame) -> PrivateWalk<'a> {
        PrivateWalk {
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

/// Private ranges one seat sees at a frame, with held overrides applied. A hidden range is skipped
/// before anything about it is read.
struct PrivateWalk<'a> {
    private: &'a RangeSnapshot,
    masks: &'a [u64],
    mask: u64,
    held: &'a RangeView,
    i: usize,
    j: usize,
}

impl<'a> RangeWalk<'a> for PrivateWalk<'a> {
    fn next_range(&mut self) -> Option<TargetRange<'a>> {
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

/// One seat's view as a walk: the public ranges, then the private ranges its mask shows it, with the
/// ranges it holds at another value replaced. Every private kind is above every public one, so the keys
/// strictly increase. A hidden range is skipped before anything about it is read.
struct SeatWalk<'a> {
    public: TargetCursor<'a>,
    private: PrivateWalk<'a>,
}

impl<'a> RangeWalk<'a> for SeatWalk<'a> {
    fn next_range(&mut self) -> Option<TargetRange<'a>> {
        if let Some(range) = self.public.next_range() {
            return Some(range);
        }
        self.private.next_range()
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
    /// Public ranges this seat overrides over its send target.
    view: RangeView,
    carried: Vec<RangeKey>,
    encoder: RangeDeltaEncoder,
    out: Vec<u8>,
    /// The last send's result; `None` before the seat's first send.
    result: Option<Result<RangeDeltaStats, RangeDeltaError>>,
    /// Index into `pending_anchors` for the current send, or `None` for a full snapshot.
    anchor_slot: Option<usize>,
    /// The base tick encoded for the last send, or `None` for a full snapshot.
    base_tick: Option<NetTick>,
    /// Highest base tick ever encoded for this seat so we never regress past what
    /// `SharedBaseMirror` may already have pruned.
    floor_base: NetTick,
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
            anchor_slot: None,
            base_tick: None,
            floor_base: NetTick(0),
            on_base: false,
            deferred_last: 0,
            sends: 0,
            full_sends: 0,
        }
    }
}

/// One anchor selected during `begin` / `begin_steps`.
#[derive(Debug, Clone, Copy)]
struct PendingAnchor {
    frame_index: usize,
    frame_tick: NetTick,
    from_tick: NetTick,
    ticks: u32,
    seat_count: usize,
    chain_reuse: bool,
    prewarm: bool,
}

/// Build outcome for one shared public delta prefix.
#[derive(Debug, Clone, Default)]
enum PrefixState {
    #[default]
    Unused,
    Ready,
    Err(RangeDeltaError),
}

/// Buffers a send reuses.
#[derive(Debug, Default)]
struct Scratch {
    /// The true public state with the ranges deferred for every seat at their predicted value.
    public: RangeSnapshot,
    /// Empty fallback snapshot for invariant-preserving plan iteration.
    empty_snapshot: RangeSnapshot,
    view: RangeView,
    /// Public keys some seat on the primary anchor defers and another may not.
    split: Vec<RangeKey>,
    keys: Vec<RangeKey>,
    unsettled: Vec<(RangeKey, NetTick)>,
    covered: Vec<bool>,
    picked_ticks: Vec<NetTick>,
    keep_from: u32,
    prewarm_ticks: Vec<NetTick>,
    anchor_prefixes: Vec<RangeDeltaPrefix>,
    anchor_prefix_state: Vec<PrefixState>,
    full_prefix: RangeDeltaPrefix,
}

/// The server half: frames, acknowledgements, visibility and deferrals of every seat, and the deltas of
/// each send. The module docs give the call order. It never steps a world.
#[derive(Debug)]
pub struct SharedBase {
    config: SharedBaseConfig,
    workers: usize,
    max_bases: usize,
    /// In peer order.
    seats: Vec<Seat>,
    /// Oldest first.
    frames: VecDeque<Frame>,
    /// Retired frames, for their buffers.
    spare: Vec<Frame>,
    defer_all: Vec<RangeKey>,
    pending_tick: Option<NetTick>,
    pending_anchors: Vec<PendingAnchor>,
    step_outputs: Vec<RangeSnapshot>,
    step_counts: Vec<u32>,
    /// Public keys whose shared value is not the true one, and since which send, in key order.
    unsettled: Vec<(RangeKey, NetTick)>,
    prefix_encoder: RangeDeltaEncoder,
    scratch: Scratch,
    counters: stats::Counters,
}

impl SharedBase {
    /// A shared base with no seat and no frame, encoding on every compute pool thread.
    pub fn new(config: SharedBaseConfig) -> Self {
        Self {
            config,
            workers: 0,
            max_bases: DEFAULT_MAX_BASES,
            seats: Vec::new(),
            frames: VecDeque::new(),
            spare: Vec::new(),
            defer_all: Vec::new(),
            pending_tick: None,
            pending_anchors: Vec::new(),
            step_outputs: Vec::new(),
            step_counts: Vec::new(),
            unsettled: Vec::new(),
            prefix_encoder: RangeDeltaEncoder::new(config.delta),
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

    /// Sets the maximum number of distinct bases [`Self::begin_steps`] and [`Self::step_and_send`]
    /// may advance per send (at least 1; default [`DEFAULT_MAX_BASES`]). Bounds world steps to
    /// O(1) in seat count.
    pub fn set_max_bases(&mut self, max_bases: usize) {
        self.max_bases = max_bases.max(1);
    }

    /// Configured cap on distinct bases stepped per send.
    pub fn max_bases(&self) -> usize {
        self.max_bases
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

    /// Cumulative acknowledgement for a reliable ordered stream: marks every kept frame up to and
    /// including `tick` that was sent to `peer` as acknowledged. Returns how many frames became
    /// newly acknowledged.
    pub fn ack_through(&mut self, peer: PeerId, tick: NetTick) -> usize {
        let mut newly_acked = 0usize;
        for frame in &mut self.frames {
            if frame.tick > tick {
                break;
            }
            if let Some(seat) = frame.seat_mut(peer)
                && seat.sent
                && !seat.acked
            {
                seat.acked = true;
                newly_acked += 1;
            }
        }
        newly_acked
    }

    /// Picks the newest of the most widely acknowledged frames and steps from its original tick.
    /// A [`SharedStep`] has only one tick, so it must identify both the anchor and the input state.
    /// `None` means no seat holds a recent enough frame and every seat gets a full snapshot.
    ///
    /// When seats acknowledge distinct base ticks without a common frame, prefer
    /// [`Self::begin_steps`] + [`Self::send_steps`] or [`Self::step_and_send`] so distinct-base
    /// seats share bounded chained bases instead of falling back to full snapshots (ADR-17260).
    pub fn begin(&mut self, tick: NetTick) -> Result<Option<SharedStep<'_>>, SharedBaseError> {
        self.select_pending(tick, 1, false)?;
        let Some(anchor) = self.pending_anchors.first().copied() else {
            return Ok(None);
        };
        let Some(frame) = self.frames.get(anchor.frame_index) else {
            return Ok(None);
        };
        Ok(Some(SharedStep {
            base_tick: anchor.frame_tick,
            ticks: anchor.ticks,
            public: &frame.public,
        }))
    }

    /// Starts a multi-base send at `tick` (ADR-17260): selects up to [`Self::max_bases`] distinct
    /// anchors covering live seats (greedy set cover, favoring warm prediction chains and newest
    /// ticks on ties, plus up to three rollover bases within `max_bases`). Stalled seats
    /// past `max_lag_ticks` fall back to full snapshots, never per-seat forks.
    pub fn begin_steps(&mut self, tick: NetTick) -> Result<SharedBasePlan<'_>, SharedBaseError> {
        self.select_pending(tick, self.max_bases, true)?;
        Ok(SharedBasePlan { base: self })
    }

    /// Begins a multi-base send at `tick`, invokes `step_fn` once per planned base (at most
    /// [`Self::max_bases`], O(1) in seat count) writing each stepped public state into a reused
    /// buffer, and encodes every seat's packet (ADR-17260).
    ///
    /// If `step_fn` returns an error, the pending send is aborted and frames/counters remain
    /// unchanged.
    pub fn step_and_send<F, E>(
        &mut self,
        tick: NetTick,
        target: &SharedTarget,
        mut step_fn: F,
    ) -> Result<(), E>
    where
        F: FnMut(SharedBaseStep<'_>, &mut RangeSnapshot) -> Result<u32, E>,
        E: From<SharedBaseError>,
    {
        self.select_pending(tick, self.max_bases, true).map_err(E::from)?;
        let count = self.pending_anchors.len();
        let mut outputs = std::mem::take(&mut self.step_outputs);
        let mut counts = std::mem::take(&mut self.step_counts);
        outputs.resize_with(count, RangeSnapshot::new);
        counts.clear();
        counts.reserve(count);

        let step_result: Result<(), E> = {
            let _span = tracing::trace_span!(
                "regia_net::shared_base_step",
                tick = tick.0,
                distinct_bases = count,
            )
            .entered();
            let frames = &self.frames;
            let anchors = &self.pending_anchors;
            let mut res = Ok(());
            for (anchor, out) in anchors.iter().zip(outputs.iter_mut()) {
                let Some(frame) = frames.get(anchor.frame_index) else {
                    res = Err(E::from(SharedBaseError::UnknownBase {
                        base_tick: anchor.frame_tick.0,
                    }));
                    break;
                };
                let (_, public) = frame.chain_state();
                out.clear();
                out.set_max_bytes(usize::MAX);
                let step = SharedBaseStep {
                    base_tick: anchor.frame_tick,
                    from_tick: anchor.from_tick,
                    ticks: anchor.ticks,
                    public,
                    seat_count: anchor.seat_count,
                };
                match step_fn(step, out) {
                    Ok(steps) => counts.push(steps),
                    Err(err) => {
                        res = Err(err);
                        break;
                    }
                }
            }
            res
        };

        if let Err(err) = step_result {
            self.step_outputs = outputs;
            self.step_counts = counts;
            self.pending_tick = None;
            self.pending_anchors.clear();
            return Err(err);
        }

        let preds: Vec<SharedBasePrediction<'_>> = self
            .pending_anchors
            .iter()
            .zip(outputs.iter())
            .zip(counts.iter())
            .map(|((anchor, public), &steps)| SharedBasePrediction {
                base_tick: anchor.frame_tick,
                public,
                steps,
            })
            .collect();
        let send_res = self.finish_send(&preds, target);
        drop(preds);
        self.step_outputs = outputs;
        self.step_counts = counts;
        send_res.map_err(E::from)
    }

    /// Parallel counterpart to [`Self::step_and_send`]: advances planned distinct bases
    /// concurrently on the compute pool when more than one base is planned and worker count allows
    /// (ADR-17260).
    ///
    /// Each base writes into its own reused [`RangeSnapshot`] buffer and produces byte-identical
    /// packets to [`Self::step_and_send`] regardless of worker count.
    pub fn step_and_send_par<F, E>(
        &mut self,
        tick: NetTick,
        target: &SharedTarget,
        step_fn: F,
    ) -> Result<(), E>
    where
        F: Fn(SharedBaseStep<'_>, &mut RangeSnapshot) -> Result<u32, E> + Sync,
        E: From<SharedBaseError> + Send,
    {
        self.select_pending(tick, self.max_bases, true).map_err(E::from)?;
        let count = self.pending_anchors.len();
        let workers = if self.workers > 0 {
            self.workers
        } else {
            regia_core::tasks::ComputePool::get().thread_num().max(1)
        };
        let mut outputs = std::mem::take(&mut self.step_outputs);
        let mut counts = std::mem::take(&mut self.step_counts);
        outputs.resize_with(count, RangeSnapshot::new);
        counts.clear();
        counts.reserve(count);

        let mut jobs: Vec<(RangeSnapshot, Option<Result<u32, E>>)> =
            outputs.drain(..).map(|snap| (snap, None)).collect();
        let step_result: Result<(), E> = {
            let _span = tracing::trace_span!(
                "regia_net::shared_base_step",
                tick = tick.0,
                distinct_bases = count,
                workers,
            )
            .entered();
            let frames = &self.frames;
            let anchors = &self.pending_anchors;
            let run_one = |idx: usize, slot: &mut (RangeSnapshot, Option<Result<u32, E>>)| {
                let Some(anchor) = anchors.get(idx) else {
                    return;
                };
                let Some(frame) = frames.get(anchor.frame_index) else {
                    slot.1 = Some(Err(E::from(SharedBaseError::UnknownBase {
                        base_tick: anchor.frame_tick.0,
                    })));
                    return;
                };
                let (_, public) = frame.chain_state();
                slot.0.clear();
                slot.0.set_max_bytes(usize::MAX);
                let step = SharedBaseStep {
                    base_tick: anchor.frame_tick,
                    from_tick: anchor.from_tick,
                    ticks: anchor.ticks,
                    public,
                    seat_count: anchor.seat_count,
                };
                slot.1 = Some(step_fn(step, &mut slot.0));
            };
            if count <= 1 || workers <= 1 {
                for (idx, slot) in jobs.iter_mut().enumerate().take(count) {
                    run_one(idx, slot);
                }
            } else {
                let chunk = count.div_ceil(workers);
                regia_core::tasks::par_chunks_mut(&mut jobs[..count], chunk, |chunk_index, part| {
                    for (offset, slot) in part.iter_mut().enumerate() {
                        run_one(chunk_index * chunk + offset, slot);
                    }
                });
            }
            let mut first_err: Option<E> = None;
            for (idx, (snap, res)) in jobs.into_iter().enumerate() {
                outputs.push(snap);
                if idx < count && first_err.is_none() {
                    match res {
                        Some(Ok(steps)) => counts.push(steps),
                        Some(Err(err)) => first_err = Some(err),
                        None => {
                            first_err = Some(E::from(SharedBaseError::UnknownBase { base_tick: tick.0 }));
                        }
                    }
                }
            }
            match first_err {
                Some(err) => Err(err),
                None => Ok(()),
            }
        };

        if let Err(err) = step_result {
            self.step_outputs = outputs;
            self.step_counts = counts;
            self.pending_tick = None;
            self.pending_anchors.clear();
            return Err(err);
        }

        let preds: Vec<SharedBasePrediction<'_>> = self
            .pending_anchors
            .iter()
            .zip(outputs.iter())
            .zip(counts.iter())
            .map(|((anchor, public), &steps)| SharedBasePrediction {
                base_tick: anchor.frame_tick,
                public,
                steps,
            })
            .collect();
        let send_res = self.finish_send(&preds, target);
        drop(preds);
        self.step_outputs = outputs;
        self.step_counts = counts;
        send_res.map_err(E::from)
    }

    /// Encodes every seat's packet for a single-anchor [`Self::begin`]. `prediction` is the game's
    /// step of what [`Self::begin`] returned, and `None` exactly when that was `None`.
    pub fn send(
        &mut self,
        prediction: Option<SharedPrediction<'_>>,
        target: &SharedTarget,
    ) -> Result<(), SharedBaseError> {
        let _ = self.pending_tick.ok_or(SharedBaseError::NotBegun)?;
        match (self.pending_anchors.as_slice(), prediction) {
            ([], None) => self.finish_send(&[], target),
            ([], Some(_)) => Err(SharedBaseError::PredictionWithoutBase),
            ([anchor], Some(pred)) => {
                let one = [SharedBasePrediction {
                    base_tick: anchor.frame_tick,
                    public: pred.public,
                    steps: pred.steps,
                }];
                self.finish_send(&one, target)
            }
            ([anchor, ..], None) => Err(SharedBaseError::PredictionMissing {
                base_tick: anchor.frame_tick.0,
            }),
            ([_, second, ..], Some(_)) => Err(SharedBaseError::PredictionMissing {
                base_tick: second.frame_tick.0,
            }),
        }
    }

    /// Encodes every seat's packet for a multi-base [`Self::begin_steps`] (ADR-17260).
    /// `predictions` must supply one entry for every planned base tick in [`SharedBasePlan`].
    pub fn send_steps(
        &mut self,
        predictions: &[SharedBasePrediction<'_>],
        target: &SharedTarget,
    ) -> Result<(), SharedBaseError> {
        let _ = self.pending_tick.ok_or(SharedBaseError::NotBegun)?;
        self.finish_send(predictions, target)
    }

    fn select_pending(
        &mut self,
        tick: NetTick,
        max_bases: usize,
        chained: bool,
    ) -> Result<(), SharedBaseError> {
        if let Some(newest) = self.counters.last_tick
            && tick.0 <= newest.0
        {
            return Err(SharedBaseError::TickOrder {
                tick: tick.0,
                newest: newest.0,
            });
        }
        let _span = tracing::trace_span!(
            "regia_net::shared_base_select",
            tick = tick.0,
            seats = self.seats.len(),
            frames = self.frames.len(),
            max_bases,
        )
        .entered();

        let oldest_allowed = tick.0.saturating_sub(self.config.max_lag_ticks);
        let limit = max_bases.max(1);
        self.scratch.covered.clear();
        self.scratch.covered.resize(self.seats.len(), false);
        self.scratch.picked_ticks.clear();

        // Greedy set cover: pick up to `limit` distinct frames covering the most uncovered live
        // seats, preferring warm chains (fewest steps needed) and newest ticks on ties.
        for _ in 0..limit {
            let mut best: Option<(usize, u32, NetTick)> = None;
            for frame in self.frames.iter().filter(|f| f.tick.0 >= oldest_allowed) {
                if self.scratch.picked_ticks.contains(&frame.tick) {
                    continue;
                }
                let mut newly_covered = 0usize;
                for (seat_idx, seat) in self.seats.iter().enumerate() {
                    if self.scratch.covered[seat_idx] {
                        continue;
                    }
                    if frame.tick >= seat.floor_base && frame.seat(seat.peer).is_some_and(|sf| sf.acked) {
                        newly_covered += 1;
                    }
                }
                if newly_covered == 0 {
                    continue;
                }
                let from_tick = if chained { frame.chain_tick } else { frame.tick };
                let steps_needed = tick.0.saturating_sub(from_tick.0);
                let better = match best {
                    None => true,
                    Some((best_cov, best_steps, best_tick)) => {
                        newly_covered > best_cov
                            || (newly_covered == best_cov
                                && (steps_needed < best_steps
                                    || (steps_needed == best_steps && frame.tick > best_tick)))
                    }
                };
                if better {
                    best = Some((newly_covered, steps_needed, frame.tick));
                }
            }
            let Some((_, _, chosen_tick)) = best else {
                break;
            };
            self.scratch.picked_ticks.push(chosen_tick);
            if let Ok(idx) = self.frames.binary_search_by_key(&chosen_tick.0, |f| f.tick.0)
                && let Some(frame) = self.frames.get(idx)
            {
                for (seat_idx, seat) in self.seats.iter().enumerate() {
                    if !self.scratch.covered[seat_idx]
                        && frame.tick >= seat.floor_base
                        && frame.seat(seat.peer).is_some_and(|sf| sf.acked)
                    {
                        self.scratch.covered[seat_idx] = true;
                    }
                }
            }
            if self.scratch.covered.iter().all(|&c| c) {
                break;
            }
        }

        // Pre-warm rollover frames strictly newer than active anchors once the oldest active
        // anchor passes half of `max_lag_ticks`, keeping up to two warm chains (and a third if a
        // covered seat provably skipped the existing ones) within `limit` so packet loss does not
        // trigger a cold multi-step catch-up spike on rollover.
        self.scratch.prewarm_ticks.clear();
        if chained
            && limit >= 2
            && self.scratch.picked_ticks.len() < limit
            && let Some(&oldest_picked) = self.scratch.picked_ticks.iter().min()
            && let Some(&newest_picked) = self.scratch.picked_ticks.iter().max()
        {
            let oldest_age = tick.0.saturating_sub(oldest_picked.0);
            let available = limit - self.scratch.picked_ticks.len();
            if oldest_age >= self.config.max_lag_ticks / 2 {
                let mut warm_candidates: Vec<(u32, NetTick)> = self
                    .frames
                    .iter()
                    .filter(|f| {
                        f.tick > newest_picked
                            && f.chain_tick > f.tick
                            && !self.scratch.picked_ticks.contains(&f.tick)
                    })
                    .map(|f| (tick.0.saturating_sub(f.chain_tick.0), f.tick))
                    .collect();
                warm_candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));

                let max_prewarm = available.min(3);
                for &(_, wt) in warm_candidates.iter().take(max_prewarm) {
                    self.scratch.prewarm_ticks.push(wt);
                }

                let all_covered_by_prewarm = !self.scratch.prewarm_ticks.is_empty()
                    && self.seats.iter().enumerate().all(|(seat_idx, seat)| {
                        !self.scratch.covered[seat_idx]
                            || self.scratch.prewarm_ticks.iter().any(|&pt| {
                                self.frames
                                    .binary_search_by_key(&pt.0, |f| f.tick.0)
                                    .ok()
                                    .and_then(|i| self.frames.get(i))
                                    .is_some_and(|f| {
                                        f.tick >= seat.floor_base
                                            && f.seat(seat.peer).is_some_and(|sf| sf.acked)
                                    })
                            })
                    });

                let newest_prewarm = self.scratch.prewarm_ticks.iter().copied().max();
                let any_missed_all_prewarms = newest_prewarm.is_some_and(|np| {
                    self.seats.iter().enumerate().any(|(seat_idx, seat)| {
                        if !self.scratch.covered[seat_idx] {
                            return false;
                        }
                        let has_any_pw = self.scratch.prewarm_ticks.iter().any(|&pt| {
                            self.frames
                                .binary_search_by_key(&pt.0, |f| f.tick.0)
                                .ok()
                                .and_then(|i| self.frames.get(i))
                                .is_some_and(|f| f.seat(seat.peer).is_some_and(|sf| sf.acked))
                        });
                        if has_any_pw {
                            return false;
                        }
                        self.frames
                            .iter()
                            .rev()
                            .take_while(|f| f.tick > np)
                            .any(|f| f.seat(seat.peer).is_some_and(|sf| sf.acked))
                    })
                });

                let want_fresh = !all_covered_by_prewarm
                    && self.scratch.prewarm_ticks.len() < max_prewarm
                    && (self.scratch.prewarm_ticks.len() < 2 || any_missed_all_prewarms);
                if want_fresh
                    && let Some(newest_frame) = self.frames.back()
                    && newest_frame.tick > newest_picked
                    && !self.scratch.picked_ticks.contains(&newest_frame.tick)
                    && !self.scratch.prewarm_ticks.contains(&newest_frame.tick)
                {
                    self.scratch.prewarm_ticks.push(newest_frame.tick);
                }
            }
        }

        let any_uncovered_live = chained
            && self.seats.iter().enumerate().any(|(i, seat)| {
                !self.scratch.covered[i]
                    && self.frames.iter().any(|f| {
                        f.tick.0 >= oldest_allowed
                            && f.tick >= seat.floor_base
                            && f.seat(seat.peer).is_some_and(|sf| sf.acked)
                    })
            });
        self.scratch.keep_from = if self.scratch.picked_ticks.is_empty() || any_uncovered_live {
            oldest_allowed
        } else {
            self.scratch
                .picked_ticks
                .iter()
                .map(|t| t.0)
                .min()
                .unwrap_or(oldest_allowed)
        };
        // Single-anchor begin retires old frames immediately. A multi-base callback
        // can fail, so keep its history intact until the send succeeds.
        if !chained {
            self.retire_frames();
        }

        self.pending_anchors.clear();
        self.scratch.covered.fill(false);
        for &anchor_tick in &self.scratch.picked_ticks {
            let Ok(frame_index) = self.frames.binary_search_by_key(&anchor_tick.0, |f| f.tick.0) else {
                continue;
            };
            let Some(frame) = self.frames.get(frame_index) else {
                continue;
            };
            let mut seat_count = 0usize;
            for (seat_idx, seat) in self.seats.iter().enumerate() {
                if !self.scratch.covered[seat_idx]
                    && frame.tick >= seat.floor_base
                    && frame.seat(seat.peer).is_some_and(|sf| sf.acked)
                {
                    self.scratch.covered[seat_idx] = true;
                    seat_count += 1;
                }
            }
            let from_tick = if chained { frame.chain_tick } else { frame.tick };
            self.pending_anchors.push(PendingAnchor {
                frame_index,
                frame_tick: anchor_tick,
                from_tick,
                ticks: tick.0.saturating_sub(from_tick.0),
                seat_count,
                chain_reuse: from_tick > anchor_tick,
                prewarm: false,
            });
        }
        for &pw_tick in &self.scratch.prewarm_ticks {
            if let Ok(frame_index) = self.frames.binary_search_by_key(&pw_tick.0, |f| f.tick.0)
                && let Some(frame) = self.frames.get(frame_index)
            {
                let (from_tick, _) = frame.chain_state();
                self.pending_anchors.push(PendingAnchor {
                    frame_index,
                    frame_tick: pw_tick,
                    from_tick,
                    ticks: tick.0.saturating_sub(from_tick.0),
                    seat_count: 0,
                    chain_reuse: from_tick > pw_tick,
                    prewarm: true,
                });
            }
        }

        self.pending_tick = Some(tick);
        Ok(())
    }

    fn retire_frames(&mut self) {
        while self.frames.len() > self.config.history.max(1)
            || self
                .frames
                .front()
                .is_some_and(|f| f.tick.0 < self.scratch.keep_from)
        {
            self.spare.extend(self.frames.pop_front());
        }
    }

    fn finish_send(
        &mut self,
        predictions: &[SharedBasePrediction<'_>],
        target: &SharedTarget,
    ) -> Result<(), SharedBaseError> {
        let pending_tick = self.pending_tick.ok_or(SharedBaseError::NotBegun)?;
        if target.private_from_kind != self.config.private_from_kind {
            return Err(SharedBaseError::SplitMismatch {
                got: target.private_from_kind,
                expected: self.config.private_from_kind,
            });
        }
        if self.pending_anchors.is_empty() {
            if !predictions.is_empty() {
                return Err(SharedBaseError::PredictionWithoutBase);
            }
        } else {
            if predictions.len() > self.pending_anchors.len() {
                return Err(SharedBaseError::PredictionWithoutBase);
            }
            for anchor in &self.pending_anchors {
                if !predictions.iter().any(|p| p.base_tick == anchor.frame_tick) {
                    return Err(SharedBaseError::PredictionMissing {
                        base_tick: anchor.frame_tick.0,
                    });
                }
            }
            for pred in predictions {
                if !self
                    .pending_anchors
                    .iter()
                    .any(|a| a.frame_tick == pred.base_tick)
                {
                    return Err(SharedBaseError::UnknownBase {
                        base_tick: pred.base_tick.0,
                    });
                }
                check_public(&self.config, pred.public)?;
            }
        }

        // Order predictions to match `self.pending_anchors`.
        let mut ordered_preds: Vec<&RangeSnapshot> = Vec::with_capacity(self.pending_anchors.len());
        let mut total_steps = 0u32;
        for anchor in &self.pending_anchors {
            let Some(pred) = predictions.iter().find(|p| p.base_tick == anchor.frame_tick) else {
                return Err(SharedBaseError::PredictionMissing {
                    base_tick: anchor.frame_tick.0,
                });
            };
            ordered_preds.push(pred.public);
            total_steps = total_steps.saturating_add(pred.steps);
        }

        let active_count = self.pending_anchors.iter().take_while(|a| !a.prewarm).count();
        let workers = if self.workers > 0 {
            self.workers
        } else {
            regia_core::tasks::ComputePool::get().thread_num().max(1)
        };
        let _span = tracing::trace_span!(
            "regia_net::shared_base_send",
            seats = self.seats.len(),
            distinct_bases = self.pending_anchors.len(),
            workers,
        )
        .entered();
        let start = std::time::Instant::now();

        self.defer_all.sort_unstable();
        self.defer_all.dedup();
        for seat in &mut self.seats {
            seat.deferred.sort_unstable();
            seat.deferred.dedup();
            seat.anchor_slot = None;
            seat.base_tick = None;
            for (slot, anchor) in self.pending_anchors.iter().take(active_count).enumerate() {
                if let Some(anchor_frame) = self.frames.get(anchor.frame_index)
                    && anchor_frame.tick == anchor.frame_tick
                    && anchor_frame.tick >= seat.floor_base
                    && anchor_frame.seat(seat.peer).is_some_and(|s| s.acked)
                {
                    seat.anchor_slot = Some(slot);
                    seat.base_tick = Some(anchor.frame_tick);
                    break;
                }
            }
            seat.on_base = seat.anchor_slot.is_some();
        }

        let mut frame = self.spare.pop().unwrap_or_default();
        frame.tick = pending_tick;
        frame.chain_tick = pending_tick;
        frame.chain_public.clear();
        frame.public.set_max_bytes(usize::MAX);
        frame.private.set_max_bytes(usize::MAX);
        frame
            .private
            .assign_target(&target.private, DeltaTarget::Shared)?;
        frame.masks.clear();
        frame.masks.extend_from_slice(&target.masks);

        let primary_pred = (active_count > 0).then(|| ordered_preds[0]);
        let settle = Settle {
            config: &self.config,
            defer_all: &self.defer_all,
            unsettled: &self.unsettled,
            tick: pending_tick,
            predicted: primary_pred,
            target: &target.public,
        };
        self.scratch
            .settle(settle, &mut self.seats, &ordered_preds, &mut frame.public)?;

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
            let old = seat.anchor_slot.and_then(|idx| {
                let anchor = self.pending_anchors.get(idx)?;
                let anchor_frame = self.frames.get(anchor.frame_index)?;
                Some((anchor_frame, anchor_frame.seat(seat.peer)?))
            });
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

        // Encode the public range delta prefix once per active anchor (and once for full-snapshot
        // seats) so seats sharing a base and standard public view reuse the public op buffer and
        // only diff their visible private ranges (ADR-17260).
        self.scratch
            .anchor_prefixes
            .resize_with(active_count, RangeDeltaPrefix::default);
        self.scratch.anchor_prefix_state.clear();
        self.scratch
            .anchor_prefix_state
            .resize(active_count, PrefixState::Unused);
        for slot in 0..active_count {
            let used = self
                .seats
                .iter()
                .any(|s| s.anchor_slot == Some(slot) && s.view.is_empty());
            if !used {
                continue;
            }
            let Some(&pred_public) = ordered_preds.get(slot) else {
                continue;
            };
            let target_snap = if slot == 0 {
                &self.scratch.public
            } else {
                &frame.public
            };
            self.scratch.anchor_prefix_state[slot] = match self.prefix_encoder.encode_prefix(
                &mut TargetCursor::new(pred_public, DeltaTarget::Shared),
                &mut TargetCursor::new(target_snap, DeltaTarget::Shared),
                &mut self.scratch.anchor_prefixes[slot],
            ) {
                Ok(()) => PrefixState::Ready,
                Err(err) => PrefixState::Err(err),
            };
        }
        let any_full = self.seats.iter().any(|s| s.anchor_slot.is_none());
        let full_prefix_state = if any_full {
            match self.prefix_encoder.encode_prefix(
                &mut EmptyWalk,
                &mut TargetCursor::new(&frame.public, DeltaTarget::Shared),
                &mut self.scratch.full_prefix,
            ) {
                Ok(()) => PrefixState::Ready,
                Err(err) => PrefixState::Err(err),
            }
        } else {
            PrefixState::Unused
        };

        let sent = &frame;
        let frames = &self.frames;
        let anchors = &self.pending_anchors;
        let preds = &ordered_preds;
        let primary_target = &self.scratch.public;
        let anchor_prefixes = &self.scratch.anchor_prefixes;
        let anchor_prefix_state = &self.scratch.anchor_prefix_state;
        let full_prefix = &self.scratch.full_prefix;
        let any_custom_view = self.seats.iter().any(|s| !s.view.is_empty());
        {
            let _enc_span =
                tracing::trace_span!("regia_net::shared_base_encode", seats = self.seats.len(), workers,)
                    .entered();
            let job = |seat: &mut Seat| {
                let Some(now) = sent.seat(seat.peer) else {
                    return;
                };
                let result = match seat.anchor_slot {
                    Some(slot) => {
                        let Some(anchor) = anchors.get(slot) else {
                            return;
                        };
                        let Some(anchor_frame) = frames.get(anchor.frame_index) else {
                            return;
                        };
                        let Some(then) = anchor_frame.seat(seat.peer) else {
                            return;
                        };
                        if seat.view.is_empty() {
                            match anchor_prefix_state.get(slot) {
                                Some(PrefixState::Ready) => {
                                    let Some(prefix) = anchor_prefixes.get(slot) else {
                                        return;
                                    };
                                    seat.encoder.finish_from_prefix(
                                        prefix,
                                        &mut anchor_frame.private_walk(then),
                                        &mut sent.private_walk(now),
                                        &mut seat.out,
                                    )
                                }
                                Some(PrefixState::Err(err)) => {
                                    seat.out.clear();
                                    Err(err.clone())
                                }
                                _ => {
                                    let Some(&pred_public) = preds.get(slot) else {
                                        return;
                                    };
                                    let predicted = TargetCursor::new(pred_public, DeltaTarget::Shared);
                                    let target_snap = if slot == 0 { primary_target } else { &sent.public };
                                    let public =
                                        TargetCursor::new(target_snap, DeltaTarget::View(&seat.view));
                                    seat.encoder.encode_walks(
                                        &mut anchor_frame.walk(predicted, then),
                                        None,
                                        &mut sent.walk(public, now),
                                        &mut seat.out,
                                    )
                                }
                            }
                        } else {
                            let Some(&pred_public) = preds.get(slot) else {
                                return;
                            };
                            let predicted = TargetCursor::new(pred_public, DeltaTarget::Shared);
                            let target_snap = if slot == 0 { primary_target } else { &sent.public };
                            let public = TargetCursor::new(target_snap, DeltaTarget::View(&seat.view));
                            seat.encoder.encode_walks(
                                &mut anchor_frame.walk(predicted, then),
                                None,
                                &mut sent.walk(public, now),
                                &mut seat.out,
                            )
                        }
                    }
                    None => match &full_prefix_state {
                        PrefixState::Ready => seat.encoder.finish_from_prefix(
                            full_prefix,
                            &mut EmptyWalk,
                            &mut sent.private_walk(now),
                            &mut seat.out,
                        ),
                        PrefixState::Err(err) => {
                            seat.out.clear();
                            Err(err.clone())
                        }
                        PrefixState::Unused => {
                            let public = TargetCursor::new(&sent.public, DeltaTarget::Shared);
                            seat.encoder.encode_walks(
                                &mut EmptyWalk,
                                None,
                                &mut sent.walk(public, now),
                                &mut seat.out,
                            )
                        }
                    },
                };
                seat.result = Some(result);
            };
            // With shared public prefixes, each seat only walks its private ranges, so serial
            // execution avoids worker-pool wakeup jitter below the parallel fan-out threshold.
            let use_parallel_encode = workers > 1
                && self.seats.len() > 1
                && (self.seats.len() >= 64 || any_custom_view || sent.private.len() >= 512);
            if !use_parallel_encode {
                self.seats.iter_mut().for_each(&job);
            } else {
                let chunk = self.seats.len().div_ceil(workers);
                regia_core::tasks::par_chunks_mut(&mut self.seats, chunk, |_, part| {
                    part.iter_mut().for_each(&job);
                });
            }
        }

        let base_tick = (active_count > 0).then(|| self.pending_anchors[0].frame_tick);
        let distinct_bases = self.pending_anchors.len();
        let chain_reuses = self.pending_anchors.iter().filter(|a| a.chain_reuse).count();
        let mut fallbacks = 0usize;
        let mut encode_bytes = 0usize;
        for (seat, slot) in self.seats.iter_mut().zip(&mut frame.seats) {
            if let Some(Ok(stats)) = seat.result {
                slot.sent = true;
                encode_bytes = encode_bytes.saturating_add(stats.bytes);
                if let Some(bt) = seat.base_tick {
                    seat.floor_base = seat.floor_base.max(bt);
                }
            }
            if !seat.on_base {
                fallbacks += 1;
            }
            seat.sends += 1;
            seat.full_sends += u64::from(!seat.on_base);
            seat.deferred_last = seat.deferred.len();
            seat.deferred.clear();
        }
        for (anchor, pred) in self.pending_anchors.iter().zip(ordered_preds.iter()) {
            if let Some(anchor_frame) = self.frames.get_mut(anchor.frame_index)
                && anchor_frame.tick == anchor.frame_tick
            {
                anchor_frame.chain_tick = pending_tick;
                anchor_frame.chain_public.set_max_bytes(usize::MAX);
                anchor_frame.chain_public.copy_from_snapshot(pred);
            }
        }
        self.defer_all.clear();
        std::mem::swap(&mut self.unsettled, &mut self.scratch.unsettled);
        self.frames.push_back(frame);
        self.retire_frames();
        self.pending_tick = None;
        self.pending_anchors.clear();
        self.counters.record(stats::SendSample {
            tick: pending_tick,
            base_tick,
            steps: total_steps,
            distinct_bases,
            fallbacks,
            encode_bytes,
            chain_reuses,
            elapsed: start.elapsed(),
        });
        Ok(())
    }

    /// The seat's packet of the last send. `None` when the seat joined since, or its encode was refused.
    pub fn delta(&self, peer: PeerId) -> Option<SeatDelta<'_>> {
        let seat = self.seat(peer)?;
        let stats = *seat.result.as_ref()?.as_ref().ok()?;
        Some(SeatDelta {
            packet: SharedPacket {
                tick: self.counters.last_tick?,
                base_tick: seat.base_tick,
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
}

/// Whether two optional range lookups hold the same bytes (or are both absent).
fn same_opt(a: Option<TargetRange<'_>>, b: Option<TargetRange<'_>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.same_bytes(&y),
        _ => false,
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
    /// Resolves the public deferrals: fills the primary shared target (`self.public`), each seat's
    /// view and carried keys across primary and secondary bases, the unsettled keys, and `shared`
    /// (the canonical public state later sends step from).
    fn settle(
        &mut self,
        send: Settle<'_>,
        seats: &mut [Seat],
        preds: &[&RangeSnapshot],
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
        for seat in seats.iter().filter(|s| s.anchor_slot == Some(0)) {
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
        for seat in seats.iter_mut() {
            match seat.anchor_slot {
                Some(0) => {
                    for &key in &self.split {
                        if seat.deferred.binary_search(&key).is_ok() {
                            keep_predicted(&mut seat.view, predicted, key)?;
                        } else {
                            seat.carried.push(key);
                        }
                    }
                }
                Some(slot) => {
                    if let Some(&pred_slot) = preds.get(slot) {
                        for &key in &self.split {
                            if seat.deferred.binary_search(&key).is_err()
                                && same_opt(pred_slot.find(key), shared.find(key))
                            {
                                keep_predicted(&mut seat.view, target, key)?;
                                seat.carried.push(key);
                            }
                        }
                    }
                }
                None => {}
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
